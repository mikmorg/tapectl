//! The cartridge's half of giving a volume up: freed when its last live
//! volume is retired, and recorded erased when its bytes are gone. And the
//! cartridge commands of the retire family (R3, #618): `cartridge retire`,
//! `cartridge mark-erased` and `cartridge unretire`, each as a `plan` that
//! reads the facts and writes nothing and an `apply` that commits them; the
//! CLI (`cli::cartridge`) keeps every print, the `--json` and the prompt.

use rusqlite::{params, Connection, OptionalExtension};

use super::commit::{
    before_the_commit, refuse_if_the_floor_moved, restate_status, Commit, IfTheRowChanged,
    StatusTable, Tier,
};
use super::impacts::{
    below_policy_facts, conflicts_given_up, refuse_last_eligible_copy, retire_impacts, RetireImpact,
};
use crate::config::Config;
use crate::db::events;
use crate::error::{Result, TapectlError};
use crate::staging::lock::VolumeLock;

/// Move the cartridge this volume was on to `pending_erase`, if this was the
/// last live volume on it. Returns the barcode when the cartridge changed.
///
/// ADR-0011's lifecycle diagram names `volume retire` as a writer of
/// `pending_erase`, and until ADR-0010's binding no volume knew which
/// cartridge it was on, so only `compact-finish` ever wrote that state. This
/// is what makes it reachable by the ordinary path.
///
/// Three refusals, each for its own reason:
///
/// - **Other live volumes remain.** The cartridge still holds data someone
///   could restore from; nothing about it has changed. "Live" is
///   `policy::coverage::in_service`, the named predicate, never an inlined
///   status list (an `initialized` volume is deliberately NOT live here: it
///   is provisioned and holds no bytes, and `volume init` binds a
///   `pending_erase` cartridge without consent anyway, so this costs nothing
///   and reopening the tape for reuse is the point).
/// - **The cartridge is `retired_permanent`.** `cartridge unretire` is its
///   only exit (ADR-0011, corrected 2026-09-14) — "the operator saying they
///   were wrong about the medium". Retiring a volume is not that statement,
///   and must not quietly undo a condemnation.
/// - **The cartridge is already `available` or `pending_erase`.** Nothing to
///   do; both already mean "not holding live data".
///
/// The mount is deliberately left OPEN (`cartridge_volumes.unmounted_at`
/// untouched): the bytes are still physically there until someone erases
/// them, and `cartridge mark-erased` is the step that says otherwise.
pub(crate) fn free_cartridge_if_last_live(
    conn: &Connection,
    vol_id: i64,
) -> Result<Option<String>> {
    let mounted: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT c.id, c.barcode, c.status FROM cartridge_volumes cv
             JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
            params![vol_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((cartridge_id, barcode, status)) = mounted else {
        return Ok(None);
    };

    if status != "in_use" {
        return Ok(None);
    }

    let sql = format!(
        "SELECT COUNT(*) FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
           AND cv.volume_id != ?2 AND {}",
        crate::policy::coverage::in_service("v")
    );
    let others: i64 = conn.query_row(&sql, params![cartridge_id, vol_id], |row| row.get(0))?;
    if others > 0 {
        return Ok(None);
    }

    // `AND status = 'in_use'` again in the UPDATE, not only in the check
    // above: belt and braces against a future caller reaching this with a
    // cartridge it has not read.
    let changed = conn.execute(
        "UPDATE cartridges SET status = 'pending_erase' WHERE id = ?1 AND status = 'in_use'",
        params![cartridge_id],
    )?;
    if changed != 1 {
        return Ok(None);
    }
    events::log_field_change(
        conn,
        "cartridge",
        cartridge_id,
        &barcode,
        "updated",
        "status",
        Some(&status),
        "pending_erase",
        None,
    )?;
    Ok(Some(barcode))
}

/// Who records an erase ([`record_cartridge_erased`]), and so what a row
/// changed since it was read means there (ADR-0012 item 331).
#[derive(Clone, Copy, Debug)]
pub(crate) enum ErasedBy<'a> {
    /// `cartridge mark-erased`, the operator's statement: a row changed
    /// since the question was answered refuses (exit 2), nothing written.
    /// `act` is what the refusal calls the act.
    TheOperator { act: &'a str },
    /// `cartridge erase`'s record step, after the physical erase, which
    /// cannot be undone: a row changed since it was read is an `Err` the
    /// erase reports as a warning that the catalog was not updated
    /// ([`IfTheRowChanged::WarnAfterTheErase`]), never a reversal of the
    /// erase and never exit 2 for it.
    TheErase,
}

/// The catalog half of "the bytes on this cartridge are gone", shared by
/// `cartridge mark-erased` (the operator's statement) and `cartridge erase`
/// (tapectl's own, after it erased the tape and read it back blank; ADR-0012
/// 2026-10-12 item 51). The caller holds the transaction and has already
/// passed every refusal; this only writes:
///
/// - the cartridge, `(id, barcode, the status read)`, to `new_status` —
///   `available`, or, for `cartridge erase` on a `retired_permanent`
///   cartridge (erased before it leaves the operator's hands), its own
///   status unchanged: erasing a medium declared unfit does not make it fit
///   (ADR-0011);
/// - every open mount on it closed;
/// - each of `erased_volumes`, `(id, the status read)`, to `erased`, with
///   an `erased` event on the volume naming its label and the status it had
///   (#606 R-2), as `cartridge retire` and `cartridge erase`'s
///   unknown-cartridge branch record theirs; a volume already `erased` is
///   not logged again;
/// - one `erased` event on the cartridge, `details` carrying what the
///   caller knows about the act (`cartridge erase`: the mode, the contact,
///   what File 0 said). Each volume's row carries the same `details`, or,
///   with none (`cartridge mark-erased`), a line naming the cartridge.
///
/// Each status is written only over the status the caller read
/// ([`restate_status`], ADR-0012 item 331); a row changed since is the
/// `Err`, worded for `by`, before the caller commits anything.
pub(crate) fn record_cartridge_erased(
    tx: &Connection,
    by: ErasedBy<'_>,
    (cartridge_id, barcode, prior_status): (i64, &str, &str),
    erased_volumes: &[(i64, &str)],
    new_status: &str,
    details: Option<&str>,
) -> Result<()> {
    let (act, if_changed) = match by {
        ErasedBy::TheOperator { act } => (act.to_string(), IfTheRowChanged::Refuse),
        ErasedBy::TheErase => (
            format!("record cartridge \"{barcode}\" erased"),
            IfTheRowChanged::WarnAfterTheErase,
        ),
    };
    restate_status(
        tx,
        &act,
        (
            StatusTable::Cartridges,
            cartridge_id,
            &format!("cartridge \"{barcode}\""),
        ),
        prior_status,
        new_status,
        if_changed,
    )?;
    tx.execute(
        "UPDATE cartridge_volumes SET unmounted_at = datetime('now')
         WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
        params![cartridge_id],
    )?;
    let volume_details = details.map(str::to_string).unwrap_or_else(|| {
        format!(
            "cartridge \"{barcode}\" was marked erased (`cartridge mark-erased`); this \
             volume's bytes are no longer on it"
        )
    });
    for (vol_id, prior) in erased_volumes {
        let label: String = tx.query_row(
            "SELECT label FROM volumes WHERE id = ?1",
            params![vol_id],
            |r| r.get(0),
        )?;
        restate_status(
            tx,
            &act,
            (
                StatusTable::Volumes,
                *vol_id,
                &format!("volume \"{label}\""),
            ),
            prior,
            "erased",
            if_changed,
        )?;
        if *prior != "erased" {
            events::log_event(
                tx,
                "volume",
                *vol_id,
                Some(&label),
                "erased",
                Some("status"),
                Some(prior),
                Some("erased"),
                Some(&volume_details),
                None,
            )?;
        }
    }
    events::log_event(
        tx,
        "cartridge",
        cartridge_id,
        Some(barcode),
        "erased",
        Some("status"),
        Some(prior_status),
        Some(new_status),
        details,
        None,
    )?;
    Ok(())
}

/// `cartridge retire`'s plan ([`plan_retire`]).
pub(crate) enum CartridgeRetirePlan {
    /// The cartridge is already `retired_permanent`: nothing to do.
    AlreadyRetired { status: String },
    /// The cartridge and the volumes retired with it (boxed: the plan is
    /// far larger than the other variant).
    Retire(Box<CartridgeRetire>),
}

/// `cartridge retire`'s facts: the cartridge, the volumes mounted on it and
/// their locks (none on a dry run), and the impact analysis, per volume for
/// the floor and merged by unit for the display and the `--json`.
pub(crate) struct CartridgeRetire {
    id: i64,
    barcode: String,
    /// The cartridge's status before the retirement.
    pub(crate) status: String,
    /// `(id, label, status)` of each volume mounted on it.
    mounted: Vec<(i64, String, String)>,
    pub(crate) volume_labels: Vec<String>,
    /// One impact per unit across every volume, the worst reading kept.
    pub(crate) merged: Vec<RetireImpact>,
    per_volume: Vec<(String, Vec<RetireImpact>)>,
    /// The units the merged impact analysis reads as left with no copy.
    pub(crate) at_risk: Vec<String>,
    /// The volume's open marks ([`conflicts_given_up`]): each one's Tier 2
    /// fact, and its `--json` object.
    pub(crate) conflicts: (Vec<String>, Vec<serde_json::Value>),
    /// What the floor and the prompt call the act.
    pub(crate) action: String,
    /// Held to the end of the command, through its prints.
    _volume_locks: Vec<VolumeLock>,
}

/// Read `cartridge retire`'s facts. Writes nothing.
pub(crate) fn plan_retire(
    conn: &Connection,
    barcode: &str,
    dry_run: bool,
) -> Result<CartridgeRetirePlan> {
    let (id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
            })
        })?;

    if status == "retired_permanent" {
        return Ok(CartridgeRetirePlan::AlreadyRetired { status });
    }

    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.status FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
         ORDER BY v.label",
    )?;
    let mounted: Vec<(i64, String, String)> = stmt
        .query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let volume_labels: Vec<String> = mounted.iter().map(|(_, l, _)| l.clone()).collect();

    // Issue #461: the volumes this retires with the cartridge, as `volume
    // retire` guards one. A live session on any of them refuses, before
    // anything is read or asked, and nothing is changed. A dry run takes none.
    let _volume_locks = if dry_run {
        Vec::new()
    } else {
        mounted
            .iter()
            .map(|(vol_id, vol_label, _)| {
                crate::staging::lock::acquire_volume_to_change(
                    conn,
                    *vol_id,
                    vol_label,
                    &format!("retire cartridge \"{barcode}\" permanently"),
                )
            })
            .collect::<Result<Vec<_>>>()?
    };

    // One merged impact per unit across every volume on the cartridge.
    //
    // `bind_cartridge` closes every other open mount when it binds, so in
    // practice a cartridge has AT MOST ONE open mount and this loop runs
    // once. The merge is defensive, and it keeps the WORST reading of each
    // unit (the lowest remaining copy count) so it can never under-report
    // risk at the moment consent is asked.
    let mut merged: Vec<RetireImpact> = Vec::new();
    // Kept per-VOLUME as well as merged: the Tier-3 refusal's recovery
    // commands name a volume (`volume read-slices --from <LABEL>`), so the
    // merge — which deliberately keeps only the worst reading per unit —
    // is the wrong shape to refuse from.
    let mut per_volume: Vec<(String, Vec<RetireImpact>)> = Vec::new();
    for (vol_id, vol_label, _) in &mounted {
        let impacts = retire_impacts(conn, *vol_id)?;
        per_volume.push((vol_label.clone(), impacts.clone()));
        for impact in impacts {
            match merged.iter_mut().find(|m| m.unit_name == impact.unit_name) {
                Some(existing) if impact.other_copies < existing.other_copies => {
                    *existing = impact;
                }
                Some(_) => {}
                None => merged.push(impact),
            }
        }
    }
    merged.sort_by(|a, b| a.unit_name.cmp(&b.unit_name));

    let at_risk: Vec<String> = merged
        .iter()
        .filter(|impact| impact.other_copies == 0)
        .map(|impact| impact.unit_name.clone())
        .collect();

    Ok(CartridgeRetirePlan::Retire(Box::new(CartridgeRetire {
        id,
        barcode: barcode.to_string(),
        status,
        conflicts: conflicts_given_up(conn, mounted.iter().map(|m| m.0))?,
        mounted,
        volume_labels,
        merged,
        per_volume,
        at_risk,
        action: format!("retire cartridge \"{barcode}\" permanently"),
        _volume_locks,
    })))
}

impl CartridgeRetire {
    /// ADR-0008 Tier 3, the absolute floor ([`refuse_last_eligible_copy`]),
    /// per volume, so the refusal names the one whose slices have to be
    /// copied off: the first refusal is the `Err`. It takes no `force`.
    pub(crate) fn refuse_tier_three(&self, conn: &Connection) -> Result<()> {
        for (vol_label, impacts) in &self.per_volume {
            refuse_last_eligible_copy(conn, &self.action, vol_label, impacts)?;
        }
        Ok(())
    }

    /// ADR-0008 Tier 2, every time: retiring a medium permanently is a
    /// declaration worth confirming even when no unit loses coverage by it.
    pub(crate) fn tier(&self, conn: &Connection, config: &Config) -> Result<Tier> {
        let mut below_policy = below_policy_facts(conn, config, &self.merged)?;
        below_policy.extend(self.conflicts.0.iter().cloned());
        Ok(Tier::Two { below_policy })
    }
}

/// Commit `cartridge retire`: the floor read again, per volume, inside the
/// IMMEDIATE transaction ([`refuse_if_the_floor_moved`]), then the
/// cartridge's status, its note, and each mounted volume, each with its
/// audit row.
pub(crate) fn apply_retire(
    conn: &Connection,
    retire: &CartridgeRetire,
    reason: Option<&str>,
) -> Result<Commit<()>> {
    let (id, barcode, status, mounted, action) = (
        retire.id,
        retire.barcode.as_str(),
        &retire.status,
        &retire.mounted,
        &retire.action,
    );
    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that writes the change, as `volume retire` does.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let giving_up: Vec<(i64, &str)> = mounted
        .iter()
        .map(|(vol_id, label, _)| (*vol_id, label.as_str()))
        .collect();
    if let Err(e) = refuse_if_the_floor_moved(&tx, action, &giving_up) {
        drop(tx);
        return Ok(Commit::FloorMoved(e));
    }
    // Item 331: each status written only over the status the plan read.
    restate_status(
        &tx,
        action,
        (
            StatusTable::Cartridges,
            id,
            &format!("cartridge \"{barcode}\""),
        ),
        status,
        "retired_permanent",
        IfTheRowChanged::Refuse,
    )?;
    if let Some(reason) = reason {
        // Append, never overwrite: the note is a maintenance log, and the
        // reason a cartridge was retired is exactly the sort of thing that
        // must not silently replace what someone wrote before it.
        let line = format!(
            "[{}] retired_permanent: {reason}",
            chrono::Utc::now().format("%Y-%m-%d")
        );
        tx.execute(
            "UPDATE cartridges
             SET notes = CASE WHEN notes IS NULL OR notes = '' THEN ?1
                              ELSE notes || char(10) || ?1 END
             WHERE id = ?2",
            params![line, id],
        )?;
    }
    // `log_event` rather than `log_field_change`, for the `details` column:
    // the reason a cartridge was declared unfit is the single most useful
    // thing in its audit trail, and the field-change helper has no room for
    // it (its last parameter is a tenant id).
    events::log_event(
        &tx,
        "cartridge",
        id,
        Some(barcode),
        "retired",
        Some("status"),
        Some(status),
        Some("retired_permanent"),
        reason,
        None,
    )?;
    for (vol_id, label, prior) in mounted {
        restate_status(
            &tx,
            action,
            (
                StatusTable::Volumes,
                *vol_id,
                &format!("volume \"{label}\""),
            ),
            prior,
            "retired",
            IfTheRowChanged::Refuse,
        )?;
        events::log_event(
            &tx,
            "volume",
            *vol_id,
            Some(label),
            "retired",
            Some("status"),
            Some(prior),
            Some("retired"),
            Some(&format!(
                "cartridge \"{barcode}\" was retired permanently (ADR-0011); \
                 this volume's medium must never be written again"
            )),
            None,
        )?;
    }
    tx.commit()?;
    Ok(Commit::Done(()))
}

/// `cartridge mark-erased`'s facts: the cartridge, the volumes mounted on
/// it and their locks (none on a dry run), and the impact analysis, per
/// volume for the floor and merged by unit for the display and the
/// `--json`.
pub(crate) struct MarkErased {
    id: i64,
    barcode: String,
    /// The cartridge's status before the erase is recorded.
    pub(crate) status: String,
    /// `(id, label, status)` of each volume mounted on it.
    mounted_volumes: Vec<(i64, String, String)>,
    pub(crate) volume_labels: Vec<String>,
    /// One impact per unit across every volume, the worst reading kept.
    pub(crate) merged: Vec<RetireImpact>,
    per_volume: Vec<(String, Vec<RetireImpact>)>,
    /// The units the merged impact analysis reads as left with no copy.
    pub(crate) at_risk: Vec<String>,
    /// The volume's open marks ([`conflicts_given_up`]): each one's Tier 2
    /// fact, and its `--json` object.
    pub(crate) conflicts: (Vec<String>, Vec<serde_json::Value>),
    /// What the floor and the prompt call the act.
    pub(crate) action: String,
    /// Held to the end of the command, through its prints.
    _volume_locks: Vec<VolumeLock>,
}

/// Read `cartridge mark-erased`'s facts. Writes nothing. A
/// `retired_permanent` cartridge is refused here, before anything else is
/// read: the refusal is the `Err`.
pub(crate) fn plan_mark_erased(
    conn: &Connection,
    barcode: &str,
    dry_run: bool,
) -> Result<MarkErased> {
    let (id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
            })
        })?;

    // ADR-0011 (corrected 2026-09-14): `cartridge unretire` REPLACED
    // mark-erased as the way back from `retired_permanent` -- the
    // lifecycle diagram draws no edge from that state through this
    // command. This is a fact about the medium, not a risk to accept, so
    // -- structurally like `binding::refuse_retired` on the write path --
    // it takes no `force`/`--yes` parameter at all and is checked before
    // the consent branch below (issue #207).
    if status == "retired_permanent" {
        return Err(TapectlError::Other(format!(
            "cartridge \"{barcode}\" is retired_permanent and cannot be marked erased: \
             that would also return it to available, and no amount of consent makes a \
             medium declared permanently unfit fit again (ADR-0011) -- there is no \
             --force/--yes for this. If the cartridge is in fact usable, say so with \
             `tapectl cartridge unretire {barcode}`, \
             which is the way back."
        )));
    }

    // Currently-mounted volume(s), if any -- these physically lose their
    // data the instant the cartridge is erased, so they move to
    // 'erased' regardless of which path (pending_erase, or an override)
    // got us here.
    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.status FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL",
    )?;
    let mounted_volumes: Vec<(i64, String, String)> = stmt
        .query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let volume_labels: Vec<String> = mounted_volumes.iter().map(|(_, l, _)| l.clone()).collect();

    // Issue #461: as `cartridge retire` — the volumes this records erased are
    // guarded against a live session, which would seal one of them after.
    let _volume_locks = if dry_run {
        Vec::new()
    } else {
        mounted_volumes
            .iter()
            .map(|(vol_id, vol_label, _)| {
                crate::staging::lock::acquire_volume_to_change(
                    conn,
                    *vol_id,
                    vol_label,
                    &format!("mark cartridge \"{barcode}\" erased"),
                )
            })
            .collect::<Result<Vec<_>>>()?
    };

    // ADR-0008 Tier-3 impact analysis (issue #289), computed unconditionally
    // and BEFORE the dry-run return -- same shape `cartridge_retire` builds.
    // Kept per-VOLUME (`per_volume`) because the floor's recovery commands
    // name a volume (`volume read-slices --from <LABEL>`), and separately
    // MERGED by unit (`merged`, worst reading kept) for display and `--json`,
    // exactly as `cartridge_retire` does.
    let mut per_volume: Vec<(String, Vec<RetireImpact>)> = Vec::new();
    let mut merged: Vec<RetireImpact> = Vec::new();
    for (vol_id, vol_label, _) in &mounted_volumes {
        let impacts = retire_impacts(conn, *vol_id)?;
        per_volume.push((vol_label.clone(), impacts.clone()));
        for impact in impacts {
            match merged.iter_mut().find(|m| m.unit_name == impact.unit_name) {
                Some(existing) if impact.other_copies < existing.other_copies => {
                    *existing = impact;
                }
                Some(_) => {}
                None => merged.push(impact),
            }
        }
    }
    merged.sort_by(|a, b| a.unit_name.cmp(&b.unit_name));

    let at_risk: Vec<String> = merged
        .iter()
        .filter(|impact| impact.other_copies == 0)
        .map(|impact| impact.unit_name.clone())
        .collect();

    Ok(MarkErased {
        id,
        barcode: barcode.to_string(),
        status,
        conflicts: conflicts_given_up(conn, mounted_volumes.iter().map(|m| m.0))?,
        mounted_volumes,
        volume_labels,
        merged,
        per_volume,
        at_risk,
        action: format!("mark cartridge \"{barcode}\" erased"),
        _volume_locks,
    })
}

impl MarkErased {
    /// ADR-0008 Tier 3, the absolute floor ([`refuse_last_eligible_copy`]),
    /// per mounted volume, on every path: the first refusal is the `Err`.
    /// It takes no `force`.
    pub(crate) fn refuse_tier_three(&self, conn: &Connection) -> Result<()> {
        for (vol_label, impacts) in &self.per_volume {
            refuse_last_eligible_copy(conn, &self.action, vol_label, impacts)?;
        }
        Ok(())
    }

    /// ADR-0008 Tier 2 for a cartridge that is not `pending_erase` (the
    /// lifecycle's checkpoint skipped), with the below-policy facts `cartridge
    /// retire` shows (ADR-0012 item 365, Q21, review 15 G1-3); none for one
    /// that is, the expected end of retire -> erase -> mark-erased.
    pub(crate) fn tier(&self, conn: &Connection, config: &Config) -> Result<Tier> {
        if self.status != "pending_erase" {
            let mut below_policy = below_policy_facts(conn, config, &self.merged)?;
            below_policy.extend(self.conflicts.0.iter().cloned());
            Ok(Tier::Two { below_policy })
        } else {
            Ok(Tier::One)
        }
    }
}

/// Commit `cartridge mark-erased`: the floor read again, per volume, inside
/// the IMMEDIATE transaction ([`refuse_if_the_floor_moved`]), then the
/// erase recorded ([`record_cartridge_erased`]).
pub(crate) fn apply_mark_erased(conn: &Connection, erase: &MarkErased) -> Result<Commit<()>> {
    let (id, barcode, status, mounted_volumes, action) = (
        erase.id,
        erase.barcode.as_str(),
        &erase.status,
        &erase.mounted_volumes,
        &erase.action,
    );
    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that records the erase, as `volume retire` does. Here and
    // not in `record_cartridge_erased`, which `cartridge erase` and `volume
    // rewrite` share and which writes only.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let giving_up: Vec<(i64, &str)> = mounted_volumes
        .iter()
        .map(|(vol_id, label, _)| (*vol_id, label.as_str()))
        .collect();
    if let Err(e) = refuse_if_the_floor_moved(&tx, action, &giving_up) {
        drop(tx);
        return Ok(Commit::FloorMoved(e));
    }
    // Item 331: each status written only over the status the plan read.
    let erased: Vec<(i64, &str)> = mounted_volumes
        .iter()
        .map(|(vol_id, _, status)| (*vol_id, status.as_str()))
        .collect();
    record_cartridge_erased(
        &tx,
        ErasedBy::TheOperator { act: action },
        (id, barcode, status),
        &erased,
        "available",
        None,
    )?;
    tx.commit()?;
    Ok(Commit::Done(()))
}

/// `cartridge unretire`'s facts ([`plan_unretire`]): the cartridge, the
/// status it goes back to, what each `retired` volume mounted on it goes
/// back to, read from the `events` audit trail, and each mounted volume's
/// session lock (ADR-0012 item 339, DELTA-2; none on a dry run). No tier:
/// it asks nothing (ADR-0008 Tier 1).
pub(crate) struct CartridgeUnretire {
    id: i64,
    barcode: String,
    /// The cartridge's status now (`retired_permanent`).
    pub(crate) status: String,
    /// The status it goes back to: its retirement event's, or `available`.
    pub(crate) restored_cartridge_status: String,
    /// Whether the cartridge's own retirement event was found.
    pub(crate) cartridge_event_found: bool,
    restorable: Vec<(i64, String, VolumeUnretirePlan)>,
    /// `(label, status)` of each volume a status is recovered for.
    pub(crate) volumes_restored: Vec<(String, String)>,
    /// The volumes left `retired`: no status recovered.
    pub(crate) volumes_not_restored: Vec<String>,
    /// The volumes whose quarantine is recovered as `observed_condition`.
    pub(crate) volumes_quarantine_recovered: Vec<String>,
    /// Held to the end of the command, through its prints.
    _volume_locks: Vec<VolumeLock>,
}

/// Read `cartridge unretire`'s facts. Writes nothing; a cartridge that is
/// not `retired_permanent` is refused, the refusal the `Err`.
pub(crate) fn plan_unretire(
    conn: &Connection,
    barcode: &str,
    dry_run: bool,
) -> Result<CartridgeUnretire> {
    let (id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
            })
        })?;

    if status != "retired_permanent" {
        return Err(TapectlError::Other(format!(
            "cartridge \"{barcode}\" is not retired_permanent (status: \"{status}\"); \
             nothing to unretire"
        )));
    }

    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.status FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
         ORDER BY v.label",
    )?;
    let mounted: Vec<(i64, String, String)> = stmt
        .query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    // ADR-0012 item 339 (DELTA-2): the volumes this returns to service, as
    // `cartridge retire` and `cartridge mark-erased` guard the volumes they
    // change. A live session on any of them (a write, a verify, or a
    // `cartridge erase` waiting at its typed label) refuses, without
    // waiting, before the retirement is read, and nothing is changed. Held
    // through the commit. A dry run takes none.
    let _volume_locks = if dry_run {
        Vec::new()
    } else {
        mounted
            .iter()
            .map(|(vol_id, vol_label, _)| {
                crate::staging::lock::acquire_volume_to_change(
                    conn,
                    *vol_id,
                    vol_label,
                    &format!("unretire cartridge \"{barcode}\""),
                )
            })
            .collect::<Result<Vec<_>>>()?
    };

    let prior_cartridge_status: Option<String> = conn
        .query_row(
            "SELECT old_value FROM events
             WHERE entity_type = 'cartridge' AND entity_id = ?1
               AND action = 'retired' AND field = 'status'
             ORDER BY id DESC LIMIT 1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let cartridge_event_found = prior_cartridge_status.is_some();
    let restored_cartridge_status =
        prior_cartridge_status.unwrap_or_else(|| "available".to_string());

    // Only volumes still `retired` are this command's business: anything
    // else (already erased, or moved on some other route since) is not
    // this retirement's doing to undo.
    let mut restorable: Vec<(i64, String, VolumeUnretirePlan)> = Vec::new();
    for (vol_id, label, vol_status) in &mounted {
        if vol_status != "retired" {
            continue;
        }
        let plan = plan_volume_unretire(conn, *vol_id)?;
        // ADR-0012 item 339 (RV-3): a volume this returns to service (a
        // status recovered, other than `retired` itself) is refused when an
        // erase tapectl began on the cartridge after its retirement was not
        // recorded. Its retirement is the event the status is recovered
        // from.
        if let (Some(restore), Some(retired_at)) = (&plan.restore_status, &plan.retired_at) {
            if restore != "retired" {
                super::volume::refuse_an_unrecorded_erase(
                    conn,
                    (*vol_id, label),
                    (id, barcode),
                    retired_at,
                )?;
            }
        }
        restorable.push((*vol_id, label.clone(), plan));
    }
    let volumes_restored: Vec<(String, String)> = restorable
        .iter()
        .filter_map(|(_, label, plan)| {
            plan.restore_status
                .as_ref()
                .map(|s| (label.clone(), s.clone()))
        })
        .collect();
    let volumes_not_restored: Vec<String> = restorable
        .iter()
        .filter(|(_, _, plan)| plan.restore_status.is_none())
        .map(|(_, label, _)| label.clone())
        .collect();
    let volumes_quarantine_recovered: Vec<String> = restorable
        .iter()
        .filter(|(_, _, plan)| plan.recovered_quarantine)
        .map(|(_, label, _)| label.clone())
        .collect();

    Ok(CartridgeUnretire {
        id,
        barcode: barcode.to_string(),
        status,
        restored_cartridge_status,
        cartridge_event_found,
        restorable,
        volumes_restored,
        volumes_not_restored,
        volumes_quarantine_recovered,
        _volume_locks,
    })
}

/// Commit `cartridge unretire`: the cartridge and each restorable volume
/// put back, each with its audit row, in one transaction, as before.
pub(crate) fn apply_unretire(conn: &Connection, unretire: &CartridgeUnretire) -> Result<()> {
    let (id, barcode, status, restored_cartridge_status, restorable) = (
        unretire.id,
        unretire.barcode.as_str(),
        &unretire.status,
        &unretire.restored_cartridge_status,
        &unretire.restorable,
    );
    let act = format!("unretire cartridge \"{barcode}\"");
    before_the_commit();
    let tx = conn.unchecked_transaction()?;
    // Item 331: each status written only over the status the plan read.
    restate_status(
        &tx,
        &act,
        (
            StatusTable::Cartridges,
            id,
            &format!("cartridge \"{barcode}\""),
        ),
        status,
        restored_cartridge_status,
        IfTheRowChanged::Refuse,
    )?;
    events::log_field_change(
        &tx,
        "cartridge",
        id,
        barcode,
        "unretired",
        "status",
        Some(status),
        restored_cartridge_status,
        None,
    )?;
    for (vol_id, label, plan) in restorable {
        if let Some(prior_status) = &plan.restore_status {
            // The plan takes only volumes it read as `retired`.
            restate_status(
                &tx,
                &act,
                (
                    StatusTable::Volumes,
                    *vol_id,
                    &format!("volume \"{label}\""),
                ),
                "retired",
                prior_status,
                IfTheRowChanged::Refuse,
            )?;
            events::log_field_change(
                &tx,
                "volume",
                *vol_id,
                label,
                "unretired",
                "status",
                Some("retired"),
                prior_status,
                None,
            )?;
        }
        if plan.recovered_quarantine {
            // Read the CURRENT condition inside the transaction rather than
            // assuming 'ok' -- issue #250's documented scenario always has
            // it, but nothing enforces that, and the logged `old_value`
            // must be the true one.
            let previous_condition: String = tx.query_row(
                "SELECT observed_condition FROM volumes WHERE id = ?1",
                params![vol_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                params![vol_id],
            )?;
            events::log_field_change(
                &tx,
                "volume",
                *vol_id,
                label,
                "unretired",
                "observed_condition",
                Some(&previous_condition),
                "quarantined",
                None,
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// `volumes.status` values the live CHECK admits -- migration 032's
/// (`032_drop_volume_status_full.sql`, ADR-0012 amendment 2026-10-07 item
/// 16), which dropped `'full'` after 026 had dropped `'blank'` and
/// `'missing'` (issue #362) and 017 `'quarantined'`. A status recovered
/// from `events.old_value` is checked against this SAME set before ever
/// being written back to `status`, for the identical reason 017's own
/// migrating subquery does (see its header): an unfiltered read of older
/// history can legally carry a value the CHECK no longer admits, and
/// writing that straight back trips it (issue #250).
const LEGAL_VOLUME_STATUSES: [&str; 5] = ["initialized", "active", "retired", "erased", "sealed"];

/// What [`crate::cli::cartridge::cartridge_unretire`] should do with one volume's pre-retirement
/// status, recovered from the `events` audit trail (issue #250).
struct VolumeUnretirePlan {
    /// `Some(status)` when a legal status was recovered and should be
    /// written back to `volumes.status`; `None` when nothing usable was
    /// found and the volume is left exactly as it is (`'retired'`).
    restore_status: Option<String>,
    /// True when the most recent retirement event's `old_value` was itself
    /// `'quarantined'`. Migration 017 only rewrote rows whose `status` WAS
    /// `'quarantined'` at migration time; this volume's was already
    /// `'retired'` by then, so 017 never touched it and the fact survives
    /// only here. It must be recovered into `observed_condition` -- the
    /// column that now owns it -- never dropped: `policy::coverage`'s
    /// `eligible` predicate consults `observed_condition`, so silently
    /// losing this would return a volume the operator once proved bad to
    /// full service.
    recovered_quarantine: bool,
    /// The timestamp of the retirement event the status is recovered from,
    /// when there is one: what an erase contact is "after" (ADR-0012 item
    /// 339, [`super::volume::refuse_an_unrecorded_erase`]).
    retired_at: Option<String>,
}

/// Reads the most recent `action = 'retired', field = 'status'` event for
/// `vol_id` and decides what [`crate::cli::cartridge::cartridge_unretire`] should restore.
///
/// Three shapes, all reachable purely from history already on disk (no new
/// column, no migration):
///
/// - The common case: `old_value` is already a legal status (including a
///   `'retired' -> 'retired'` self-loop for a volume that was independently
///   retired before its cartridge was) -- restore to it verbatim, same as
///   before this fix.
/// - `old_value` is specifically `'quarantined'` -- the legacy shape this
///   issue exists for. The pre-quarantine status is a SEPARATE, earlier
///   `events` row: the verify path (`quarantine_on_medium_evidence`,
///   pre-017) always logged `field = 'status', new_value = 'quarantined'`
///   when it fired, so walking back to that row (filtered to the same
///   legal set, for the same reason 017 filters it -- a verify-while
///   -already-quarantined self-loop can legally read `'quarantined' ->
///   'quarantined'` too) recovers the true prior status whenever that
///   event exists. When it does not, the quarantine can only have come
///   from one of `session.rs`'s three write-path writers, which quarantine
///   a session that never reached `seal` and (pre-017, like post-017) log
///   no event at all -- migration 017's header gives exactly this shape
///   its documented fallback, `'initialized'`, and the same reasoning
///   applies here: `observed_condition`, not `status`, is what blocks the
///   write path, so `'initialized'` does not silently become writable
///   again. Both branches are therefore fully recoverable -- there is no
///   "give up" case for a genuine `'quarantined'` old_value.
/// - `old_value` is NULL (no event at all) or an unrecognized, hand-edited
///   value that is neither a legal status nor `'quarantined'` -- honestly
///   left alone (`restore_status: None`), exactly as a missing event
///   always has been. A garbage value is not assumed to mean quarantine.
fn plan_volume_unretire(conn: &Connection, vol_id: i64) -> Result<VolumeUnretirePlan> {
    let retirement: Option<(String, String)> = conn
        .query_row(
            "SELECT old_value, timestamp FROM events
             WHERE entity_type = 'volume' AND entity_id = ?1
               AND action = 'retired' AND field = 'status'
             ORDER BY id DESC LIMIT 1",
            params![vol_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (raw_prior, retired_at) = match retirement {
        Some((prior, at)) => (Some(prior), Some(at)),
        None => (None, None),
    };

    match raw_prior.as_deref() {
        Some(v) if LEGAL_VOLUME_STATUSES.contains(&v) => Ok(VolumeUnretirePlan {
            restore_status: raw_prior,
            recovered_quarantine: false,
            retired_at,
        }),
        Some("quarantined") => {
            // Built from `LEGAL_VOLUME_STATUSES` rather than a second
            // hardcoded literal, so the two can never drift apart: every
            // member is one of our own fixed lowercase-ASCII literals, not
            // external input, so string-building the `IN (...)` list is
            // safe.
            let legal_list = LEGAL_VOLUME_STATUSES
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT old_value FROM events
                 WHERE entity_type = 'volume' AND entity_id = ?1
                   AND field = 'status' AND new_value = 'quarantined'
                   AND old_value IN ({legal_list})
                 ORDER BY id DESC LIMIT 1"
            );
            let pre_quarantine: Option<String> = conn
                .query_row(&sql, params![vol_id], |row| row.get(0))
                .optional()?;
            let restore_status = Some(pre_quarantine.unwrap_or_else(|| "initialized".to_string()));
            Ok(VolumeUnretirePlan {
                restore_status,
                recovered_quarantine: true,
                retired_at,
            })
        }
        _ => Ok(VolumeUnretirePlan {
            restore_status: None,
            recovered_quarantine: false,
            retired_at,
        }),
    }
}

/// Issue #287: [`LEGAL_VOLUME_STATUSES`] hand-copies the set the `volumes`
/// table's own CHECK constraint permits, and nothing pinned the two
/// together. Migrations are forward-only and this archive is about to take
/// production data, so the drift window is every future migration, forever.
///
/// **This is deliberately NOT routed through `policy::coverage`** — that
/// module owns coverage PREDICATES ("does this count as a copy"), and this
/// is a LEGALITY filter ("may this string be written to the column"). The
/// third review's completeness critic made that call and it is preserved
/// here rather than re-argued.
///
/// The test reads the live CHECK out of `sqlite_master` instead of
/// restating the list, so it follows the schema rather than duplicating it
/// a third time. Both drift directions fail:
///   * a status the schema permits but the constant omits — which produces
///     a WRONG REFUSAL, the direction an insert-probe test cannot catch;
///   * a status in the constant the schema has dropped — accepted by the
///     CLI, then rejected by SQLite as a raw constraint violation.
#[cfg(test)]
mod legal_volume_statuses_match_the_schema {
    use super::LEGAL_VOLUME_STATUSES;
    use std::collections::BTreeSet;

    /// Pull `CHECK(status IN ('a','b',...))` out of a `CREATE TABLE`
    /// statement and return the quoted values.
    ///
    /// Scans for the `status` column's own CHECK specifically: `volumes`
    /// also carries one for `observed_condition` (migration 017), and a
    /// looser search would happily compare against the wrong one and pass.
    fn check_set(create_sql: &str) -> BTreeSet<String> {
        let flat = create_sql.replace('\n', " ");
        let needle = "CHECK(status IN (";
        let start = flat
            .find(needle)
            .or_else(|| flat.find("CHECK (status IN ("))
            .unwrap_or_else(|| {
                panic!("no `CHECK(status IN (...))` found on volumes; schema was: {flat}")
            });
        let rest = &flat[start..];
        let open = rest.find("IN (").expect("IN (") + 4;
        let close = rest[open..].find(')').expect("closing paren") + open;
        rest[open..close]
            .split(',')
            .map(|tok| tok.trim().trim_matches('\'').to_string())
            .filter(|t| !t.is_empty())
            .collect()
    }

    #[test]
    fn the_constant_equals_the_volumes_status_check() {
        let conn = crate::db::open_memory().unwrap();
        let create_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'volumes'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        let schema: BTreeSet<String> = check_set(&create_sql);
        let constant: BTreeSet<String> = LEGAL_VOLUME_STATUSES
            .iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(
            constant,
            schema,
            "\n`LEGAL_VOLUME_STATUSES` and the `volumes.status` CHECK have drifted.\n\
             THE SCHEMA IS AUTHORITATIVE: a migration changed the CHECK and the constant \
             was not updated (or vice versa).\n\
             Only in the constant (the CLI would accept these, then SQLite would reject \
             the write): {:?}\n\
             Only in the schema (the CLI would refuse these though the database permits \
             them): {:?}\n",
            constant.difference(&schema).collect::<Vec<_>>(),
            schema.difference(&constant).collect::<Vec<_>>()
        );
    }

    /// The parser is the part of the test above that can silently stop
    /// working — a CHECK it fails to locate, or one it locates loosely
    /// enough to match `observed_condition`'s, would make the comparison
    /// meaningless rather than red. Pin it against both shapes.
    #[test]
    fn the_check_parser_finds_the_status_clause_and_not_its_neighbour() {
        let sql = "CREATE TABLE volumes (\n  status TEXT NOT NULL DEFAULT 'blank'\n    \
                   CHECK(status IN ('blank','sealed')),\n  observed_condition TEXT \
                   NOT NULL DEFAULT 'ok'\n    CHECK(observed_condition IN \
                   ('ok','quarantined'))\n)";
        let got = check_set(sql);
        assert_eq!(
            got,
            ["blank", "sealed"]
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>(),
            "must read the status CHECK, not observed_condition's"
        );
    }
}
