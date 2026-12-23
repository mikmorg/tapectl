//! `volume compact-finish` (R3, #618; ADR-0012 items 329 and 331): a `plan`
//! that reads the facts and writes nothing, and an `apply` that commits
//! them. `volume::recovery::compact_finish` keeps the prompt and the report.

use rusqlite::{params, Connection};

use super::cartridge::free_cartridge_if_last_live;
use super::commit::{
    before_the_commit, refuse_if_the_floor_moved, restate_status, IfTheRowChanged, StatusTable,
    Tier,
};
use super::impacts::{below_policy_facts, refuse_last_eligible_copy, retire_impacts, RetireImpact};
use crate::config::Config;
use crate::db::events;
use crate::error::{Result, TapectlError};
use crate::policy::coverage;
use crate::staging::lock::VolumeLock;

/// `volume compact-finish`'s plan: the source volume, its lock, and the
/// impact analysis the floor, the prompt and the report read.
pub(crate) struct CompactFinish {
    vol_id: i64,
    label: String,
    status: String,
    /// [`retire_impacts`] of the source volume.
    pub(crate) impacts: Vec<RetireImpact>,
    /// What the floor and the prompt call the act.
    pub(crate) action: String,
    /// Held to the end of the command, through the prompt.
    _volume_lock: VolumeLock,
}

/// Read `volume compact-finish`'s facts: the volume by label, its lock, the
/// first Tier-3 gate (every live slice it holds is held by another eligible
/// volume; its refusal is the `Err`), and the impact analysis. Writes
/// nothing.
pub(crate) fn plan_finish(conn: &Connection, label: &str) -> Result<CompactFinish> {
    let (vol_id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM volumes WHERE label = ?1",
            params![label],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || TapectlError::VolumeNotFound(label.to_string()))
        })?;

    // Issue #461: as `volume retire` — a live session on the source volume
    // refuses this retirement, without waiting and before anything is
    // checked or asked. Held to the end, through the consent prompt.
    let _volume_lock = crate::staging::lock::acquire_volume_to_change(
        conn,
        vol_id,
        label,
        &format!("retire volume \"{label}\" (compact-finish)"),
    )?;

    // Guard: every live slice the volume holds, a range's included, is held
    // by another eligible volume (T5.3; ADR-0012 item 288 over item 133).
    // `sole_slices` is the one reading of that, shared with `volume rewrite`:
    // a `completed` write or a `range` elsewhere counts, a volume that is
    // retired, erased or quarantined does not.
    let sole = coverage::sole_slices(conn, vol_id)?;
    let mut unprotected: Vec<(String, i64)> = Vec::new();
    for s in &sole {
        let number: i64 = conn.query_row(
            "SELECT slice_number FROM stage_slices WHERE id = ?1",
            params![s.stage_slice_id],
            |r| r.get(0),
        )?;
        unprotected.push((s.unit_name.clone(), number));
    }

    if !unprotected.is_empty() {
        let examples: Vec<String> = unprotected
            .iter()
            .take(5)
            .map(|(name, num)| format!("{name} slice {num}"))
            .collect();
        return Err(TapectlError::Other(format!(
            "cannot retire \"{label}\": {} live slice(s) have no copy on another volume ({})",
            unprotected.len(),
            examples.join(", "),
        )));
    }

    // The population whose coverage this retirement consumes (ADR-0004,
    // issue #99), through `retire_impacts` — the ONE derivation `volume
    // retire`, `unit mark-tape-only` and ADR-0010's binding already share.
    // This used to be a near-copy of that query, missing only
    // `other_copies`; two coverage queries that can disagree is how this
    // codebase has been bitten before, so the copy is gone rather than
    // extended.
    let impacts = retire_impacts(conn, vol_id)?;
    let action = format!("retire volume \"{label}\" (compact-finish)");

    Ok(CompactFinish {
        vol_id,
        label: label.to_string(),
        status,
        impacts,
        action,
        _volume_lock,
    })
}

impl CompactFinish {
    /// ADR-0008 Tier 3, gate 2, the absolute floor
    /// ([`refuse_last_eligible_copy`]): its refusal is the `Err`. It takes
    /// no `force`.
    pub(crate) fn refuse_tier_three(&self, conn: &Connection) -> Result<()> {
        refuse_last_eligible_copy(conn, &self.action, &self.label, &self.impacts)
    }

    /// ADR-0008 Tier 2 or Tier 1, once the floor has passed: consent is
    /// asked when a unit is read as left with no copy, or a live version is
    /// left below its resolved policy ([`below_policy_facts`]).
    pub(crate) fn tier(&self, conn: &Connection, config: &Config) -> Result<Tier> {
        // r33: what the source holds that no row counts is not what the
        // compaction copied, and goes with the source.
        let mut below_policy = below_policy_facts(conn, config, &self.impacts)?;
        below_policy.extend(super::conflicts_given_up(conn, [self.vol_id])?.0);
        let at_risk = self.impacts.iter().any(|impact| impact.other_copies == 0);
        Ok(if at_risk || !below_policy.is_empty() {
            Tier::Two { below_policy }
        } else {
            Tier::One
        })
    }
}

/// Commit `volume compact-finish`: both Tier-3 gates read again inside the
/// IMMEDIATE transaction, then the volume's status, its cartridge
/// ([`free_cartridge_if_last_live`]) and its audit row.
pub(crate) fn apply_finish(conn: &Connection, finish: &CompactFinish) -> Result<()> {
    let (vol_id, label, status, action) = (
        finish.vol_id,
        finish.label.as_str(),
        &finish.status,
        &finish.action,
    );
    // Retire volume + update cartridge atomically.
    //
    // A-2 (#613; ADR-0012 item 323): IMMEDIATE, and both plan guards read
    // again inside it before anything is written -- the slices held
    // elsewhere, then the floor -- since the prompt can wait while another
    // command gives up the copy they counted.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let sole_now = coverage::sole_slices(&tx, vol_id)?;
    if !sole_now.is_empty() {
        return Err(TapectlError::Other(format!(
            "cannot {action}: the catalog changed since the question was answered. A copy \
             that counted then no longer counts (another command retired, erased or \
             quarantined it in the meantime): {} live slice(s) on \"{label}\" have no copy on \
             another volume now. Nothing was changed.",
            sole_now.len()
        )));
    }
    refuse_if_the_floor_moved(&tx, action, &[(vol_id, label)])?;
    // Item 331: the status written only over the status the plan read.
    restate_status(
        &tx,
        action,
        (StatusTable::Volumes, vol_id, &format!("volume \"{label}\"")),
        status,
        "retired",
        IfTheRowChanged::Refuse,
    )?;

    // Free the cartridge through the ONE guarded writer (ADR-0011). This was
    // a second, bare UPDATE that fired on any status: it would walk a
    // `retired_permanent` cartridge -- a medium the operator has declared
    // unfit and which `cartridge retire` gated behind a Tier-2 consent
    // prompt -- back to `pending_erase`, silently and without an event, and
    // `cartridge mark-erased` would then accept it. The shared helper keeps
    // the `in_use` precondition, the other-live-volume check and the audit
    // trail identical on both paths.
    free_cartridge_if_last_live(&tx, vol_id)?;

    events::log_field_change(
        &tx,
        "volume",
        vol_id,
        label,
        "compact_finish",
        "status",
        Some(status),
        "retired",
        None,
    )?;
    tx.commit()?;
    Ok(())
}
