//! The volume commands of the retire family (R3, #618; ADR-0012 items 329
//! and 331): `volume retire` and `volume unretire`, each as a `plan` that
//! reads the facts and writes nothing, and an `apply` that commits them. The
//! CLI (`cli::volume::retire`) keeps every print, the `--json` and the prompt.

use rusqlite::{params, Connection, OptionalExtension};

use super::cartridge::free_cartridge_if_last_live;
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

/// `volume retire`'s plan: the volume, its lock (none on a dry run), and the
/// impact analysis the dry run, the floor, the prompt and the commit all
/// read.
pub(crate) struct Retire {
    pub(crate) vol_id: i64,
    label: String,
    /// The volume's status before the retirement, and its condition.
    pub(crate) status: String,
    pub(crate) condition: String,
    /// [`retire_impacts`] of the volume.
    pub(crate) impacts: Vec<RetireImpact>,
    /// The units the impact analysis reads as left with no copy.
    pub(crate) at_risk: Vec<String>,
    /// The volume's open marks ([`conflicts_given_up`]): each one's Tier 2
    /// fact, and its `--json` object.
    pub(crate) conflicts: (Vec<String>, Vec<serde_json::Value>),
    /// What the floor and the prompt call the act.
    pub(crate) action: String,
    /// Held to the end of the command, through its prints.
    _volume_lock: Option<VolumeLock>,
}

/// Read `volume retire`'s facts: the volume by label, its lock, and the
/// impact analysis. Writes nothing.
pub(crate) fn plan_retire(conn: &Connection, label: &str, dry_run: bool) -> Result<Retire> {
    let (vol_id, status, condition): (i64, String, String) = conn
        .query_row(
            "SELECT id, status, observed_condition FROM volumes WHERE label = ?1",
            params![label],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || TapectlError::VolumeNotFound(label.to_string()))
        })?;

    // Issue #461: a live session on this volume (a write, a resume, a
    // verify, a re-confirm) records the volume's status when it finishes, so
    // retiring it underneath is refused, without waiting, before anything is
    // read, asked or changed — a fact, ahead of consent. Held through the
    // impact analysis, the floor, the prompt and the write, so they all see
    // one volume. A dry run changes nothing and takes no lock.
    let _volume_lock = if dry_run {
        None
    } else {
        Some(crate::staging::lock::acquire_volume_to_change(
            conn,
            vol_id,
            label,
            &format!("retire volume \"{label}\""),
        )?)
    };

    let impacts = retire_impacts(conn, vol_id)?;

    let at_risk: Vec<String> = impacts
        .iter()
        .filter(|impact| impact.other_copies == 0)
        .map(|impact| impact.unit_name.clone())
        .collect();

    Ok(Retire {
        vol_id,
        label: label.to_string(),
        status,
        condition,
        impacts,
        at_risk,
        conflicts: conflicts_given_up(conn, [vol_id])?,
        action: format!("retire volume \"{label}\""),
        _volume_lock,
    })
}

impl Retire {
    /// ADR-0008 Tier 3, the absolute floor ([`refuse_last_eligible_copy`]):
    /// its refusal is the `Err`. It takes no `force`.
    pub(crate) fn refuse_tier_three(&self, conn: &Connection) -> Result<()> {
        refuse_last_eligible_copy(conn, &self.action, &self.label, &self.impacts)
    }

    /// ADR-0008 Tier 2 or Tier 1, once the floor has passed: consent is
    /// asked when a unit is read as left with no copy, or a live version is
    /// left below its resolved policy ([`below_policy_facts`]).
    pub(crate) fn tier(&self, conn: &Connection, config: &Config) -> Result<Tier> {
        let mut below_policy = below_policy_facts(conn, config, &self.impacts)?;
        below_policy.extend(self.conflicts.0.iter().cloned());
        Ok(if !self.at_risk.is_empty() || !below_policy.is_empty() {
            Tier::Two { below_policy }
        } else {
            Tier::One
        })
    }
}

/// Commit `volume retire`: the floor read again inside the IMMEDIATE
/// transaction ([`refuse_if_the_floor_moved`]), then the volume's status,
/// its audit row and its cartridge ([`free_cartridge_if_last_live`]).
/// Returns the barcode of a cartridge it freed.
pub(crate) fn apply_retire(conn: &Connection, retire: &Retire) -> Result<Commit<Option<String>>> {
    let (vol_id, label, status, action) = (
        retire.vol_id,
        retire.label.as_str(),
        &retire.status,
        &retire.action,
    );
    // Actually retire. ONE transaction: the volume's status and the
    // cartridge's are the two halves of the same fact (ADR-0011, "Retiring a
    // volume frees its cartridge"), and a crash between them would leave a
    // cartridge marked in_use with nothing live on it — a tape the operator
    // is told not to reuse and has no reason not to.
    //
    // A-2 (#613): IMMEDIATE, and the floor read again inside it before
    // anything is written, since the prompt above can wait while another
    // command gives up the unit's other copy.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    if let Err(e) = refuse_if_the_floor_moved(&tx, action, &[(vol_id, label)]) {
        drop(tx);
        return Ok(Commit::FloorMoved(e));
    }
    // Item 331: the status written only over the status the plan read.
    restate_status(
        &tx,
        action,
        (StatusTable::Volumes, vol_id, &format!("volume \"{label}\"")),
        status,
        "retired",
        IfTheRowChanged::Refuse,
    )?;
    events::log_field_change(
        &tx,
        "volume",
        vol_id,
        label,
        "retired",
        "status",
        Some(status),
        "retired",
        None,
    )?;
    let freed = free_cartridge_if_last_live(&tx, vol_id)?;
    tx.commit()?;

    Ok(Commit::Done(freed))
}

/// `volume unretire`'s plan: the volume, its lock (none on a dry run), and
/// what [`plan_volume_return`] read of its retirement before the
/// transaction. [`apply_unretire`] reads that again inside it.
pub(crate) struct Unretire {
    vol_id: i64,
    label: String,
    /// What the dry run reports.
    pub(crate) plan: VolumeReturn,
    /// Held to the end of the command, through its prints.
    _volume_lock: Option<VolumeLock>,
}

/// Read `volume unretire`'s facts: the volume by label, its lock (the
/// retire family's, [`crate::staging::lock::acquire_volume_to_change`],
/// taken before anything is read; a dry run takes none), and
/// [`plan_volume_return`]. Writes nothing; a refusal is an `Err`.
pub(crate) fn plan_unretire(conn: &Connection, label: &str, dry_run: bool) -> Result<Unretire> {
    let vol_id: i64 = crate::db::queries::volume_id(conn, label)?
        .ok_or_else(|| TapectlError::VolumeNotFound(label.to_string()))?;
    let _volume_lock = if dry_run {
        None
    } else {
        Some(crate::staging::lock::acquire_volume_to_change(
            conn,
            vol_id,
            label,
            &format!("unretire volume \"{label}\""),
        )?)
    };

    let plan = plan_volume_return(conn, vol_id, label)?;
    Ok(Unretire {
        vol_id,
        label: label.to_string(),
        plan,
        _volume_lock,
    })
}

/// Commit `volume unretire`: one IMMEDIATE transaction that reads the plan
/// again inside it ([`plan_volume_return`]) and whose UPDATEs restate the
/// statuses they change from ([`restate_status`], ADR-0012 item 331), each
/// with its own audit row. Returns the plan
/// read inside the transaction, which is what the CLI reports.
pub(crate) fn apply_unretire(conn: &Connection, unretire: &Unretire) -> Result<VolumeReturn> {
    let (vol_id, label) = (unretire.vol_id, unretire.label.as_str());
    let act = format!("unretire volume \"{label}\"");
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let plan = plan_volume_return(&tx, vol_id, label)?;
    // Item 331: each status written only over the status read, the shared
    // refusal when it matches nothing.
    restate_status(
        &tx,
        &act,
        (StatusTable::Volumes, vol_id, &format!("volume \"{label}\"")),
        "retired",
        &plan.status_before,
        IfTheRowChanged::Refuse,
    )?;
    events::log_field_change(
        &tx,
        "volume",
        vol_id,
        label,
        "unretired",
        "status",
        Some("retired"),
        &plan.status_before,
        None,
    )?;
    if let Some((cartridge_id, barcode)) = &plan.cartridge_back {
        restate_status(
            &tx,
            &act,
            (
                StatusTable::Cartridges,
                *cartridge_id,
                &format!("cartridge \"{barcode}\""),
            ),
            "pending_erase",
            "in_use",
            IfTheRowChanged::Refuse,
        )?;
        events::log_field_change(
            &tx,
            "cartridge",
            *cartridge_id,
            barcode,
            "updated",
            "status",
            Some("pending_erase"),
            "in_use",
            None,
        )?;
    }
    tx.commit()?;
    Ok(plan)
}

/// How `volume retire` gave a volume up, read back from what it recorded,
/// and what [`crate::cli::volume::volume_unretire`] puts back
/// ([`plan_volume_return`]).
pub(crate) struct VolumeReturn {
    /// The status the volume had before the retirement, to write back.
    pub(crate) status_before: String,
    /// The cartridge the retirement moved `in_use` -> `pending_erase`
    /// (`free_cartridge_if_last_live`), to move back: its id and barcode.
    pub(crate) cartridge_back: Option<(i64, String)>,
}

/// The event that moved a volume into `retired`: its id, action, old value,
/// details and timestamp ([`plan_volume_return`]).
type Retirement = (i64, String, Option<String>, Option<String>, String);

/// Read what `volume retire` recorded of `vol_id`'s retirement and decide
/// whether [`crate::cli::volume::volume_unretire`] may undo it, or refuse, naming why. Read
/// again inside the transaction that writes the change.
fn plan_volume_return(conn: &Connection, vol_id: i64, label: &str) -> Result<VolumeReturn> {
    let status: String = conn.query_row(
        "SELECT status FROM volumes WHERE id = ?1",
        params![vol_id],
        |r| r.get(0),
    )?;
    match status.as_str() {
        "retired" => {}
        "erased" => {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is erased: its cartridge was erased or marked erased, and \
                 the bytes are gone. Nothing returns it to service. Nothing was changed."
            )))
        }
        other => {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is not retired (status: {other}): there is no retirement \
                 to take back. Nothing was changed."
            )))
        }
    }

    // The event that moved it INTO retired: the newest status change to
    // `retired` from anything else. A `retired -> retired` row is a later
    // retirement of a volume already retired (`volume retire` accepts any
    // status; `cartridge retire` logs every volume on its cartridge), which
    // records no status to return to.
    let retirement: Option<Retirement> = conn
        .query_row(
            "SELECT id, action, old_value, details, timestamp FROM events
             WHERE entity_type = 'volume' AND entity_id = ?1
               AND field = 'status' AND new_value = 'retired'
               AND (old_value IS NULL OR old_value <> 'retired')
             ORDER BY id DESC LIMIT 1",
            params![vol_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((event_id, action, before, details, retired_at)) = retirement else {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\" is retired, but the catalog has no record of how: no event \
             moved it to retired (a catalog rebuilt from tape keeps no history). `volume \
             unretire` takes back only a `volume retire`, from what that recorded. Nothing \
             was changed."
        )));
    };
    // DELTA-4 (#631): retired with its cartridge, then by `volume retire`
    // too. That one is this command's to take back once `cartridge unretire`
    // has taken back the cartridge's, which leaves the volume retired; a
    // cartridge still `retired_permanent` is refused below.
    let retired_again: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events
                        WHERE entity_type = 'volume' AND entity_id = ?1
                          AND action = 'retired' AND field = 'status'
                          AND old_value = 'retired' AND details IS NULL AND id > ?2)",
        params![vol_id, event_id],
        |r| r.get(0),
    )?;
    let by = match (action.as_str(), details.as_deref()) {
        ("retired", None) => None,
        // Until 2.4.0, and in the history a later build reads. Its source was
        // retired before the write, so where that never finished the slices
        // are staged or on this tape alone: say what finishes it.
        ("retired", Some(d)) if d.contains("\"by\":\"volume rewrite\"") => Some(format!(
            "`volume rewrite`, a command of tapectl 2.4.0 and earlier, to write its slices \
             back onto the same cartridge. If that never finished, `tapectl volume compact-read \
             {label}` stages them again while this tape is not erased, and `tapectl volume write \
             <NEW-LABEL> --init --full-confirm` writes what is staged onto another cartridge"
        )),
        ("retired", Some(d)) if d.contains("was retired permanently") && retired_again => None,
        ("retired", Some(d)) if d.contains("was retired permanently") => Some(
            "`cartridge retire`, with its cartridge; `tapectl cartridge unretire <barcode>` is \
             that one's way back"
                .to_string(),
        ),
        ("compact_finish", _) => Some(
            "`volume compact-finish`, which retired it once its slices were written to \
             another volume"
                .to_string(),
        ),
        (other, _) => Some(format!("a `{other}` event, not `volume retire`")),
    };
    if let Some(by) = by {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\" was retired by {by}. `volume unretire` takes back only a \
             `volume retire`. Nothing was changed."
        )));
    }
    let status_before = match before.as_deref() {
        Some(s @ ("initialized" | "active" | "sealed")) => s.to_string(),
        other => {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" was {} when `volume retire` gave it up, which is no \
                 status to return to. Nothing was changed.",
                other.unwrap_or("(no status recorded)")
            )))
        }
    };

    // Its cartridge: not erased or marked erased since, and not retired
    // permanently. An erase or a mark-erased closes the mount and records an
    // `erased` event on the cartridge.
    let mounts: Vec<(i64, String, String, bool)> = {
        let mut stmt = conn.prepare(
            "SELECT c.id, c.barcode, c.status, cv.unmounted_at IS NULL
             FROM cartridge_volumes cv JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 ORDER BY cv.id",
        )?;
        let rows = stmt
            .query_map(params![vol_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    let open = mounts.iter().find(|m| m.3);
    if open.is_none() {
        if let Some((_, barcode, _, _)) = mounts.last() {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is no longer on cartridge {barcode}: its mount was closed \
                 (the cartridge was erased or marked erased, or bound to another volume), so \
                 the bytes are not there to return to service. Nothing was changed."
            )));
        }
    }
    let mut cartridge_back = None;
    if let Some((cartridge_id, barcode, cartridge_status, _)) = open {
        let erased_since: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events
                            WHERE entity_type = 'cartridge' AND entity_id = ?1
                              AND action = 'erased' AND id > ?2)",
            params![cartridge_id, event_id],
            |r| r.get(0),
        )?;
        if erased_since || cartridge_status == "available" {
            return Err(TapectlError::Other(format!(
                "cartridge {barcode}, which volume \"{label}\" is on, was erased or marked \
                 erased since the retirement, so the bytes are not there to return to \
                 service. Nothing was changed."
            )));
        }
        if cartridge_status == "retired_permanent" {
            return Err(TapectlError::Other(format!(
                "cartridge {barcode}, which volume \"{label}\" is on, is retired_permanent: \
                 its medium is declared unfit, and a volume on it does not return to service \
                 while it is. `tapectl cartridge unretire {barcode}` is the cartridge's way \
                 back; the volume stays retired then, and `tapectl volume unretire {label}` \
                 again returns it. Nothing was changed."
            )));
        }
        // ADR-0012 item 339 (RV-3): an erase tapectl began after the
        // retirement and never recorded.
        refuse_an_unrecorded_erase(conn, (vol_id, label), (*cartridge_id, barcode), &retired_at)?;
        // The retirement freed the cartridge (it was the last live volume on
        // it): the cartridge's own status change, at or after the
        // retirement's, is undone with it. A volume in service is never on a
        // `pending_erase` cartridge the retirement made so.
        if cartridge_status == "pending_erase" {
            let freed: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM events
                                WHERE entity_type = 'cartridge' AND entity_id = ?1
                                  AND field = 'status' AND old_value = 'in_use'
                                  AND new_value = 'pending_erase' AND id > ?2)",
                params![cartridge_id, event_id],
                |r| r.get(0),
            )?;
            if freed {
                cartridge_back = Some((*cartridge_id, barcode.clone()));
            }
        }
    }
    Ok(VolumeReturn {
        status_before,
        cartridge_back,
    })
}

/// SQL: contact `cc` is a `cartridge erase` that began to write the tape, or
/// may have: it never closed (its process died), or it journalled the chip
/// re-read the erase takes immediately before it writes.
pub(crate) fn erase_began_sql(cc: &str) -> String {
    format!(
        "({cc}.operation = '{operation}'
          AND ({cc}.closed_at IS NULL
               OR EXISTS (SELECT 1 FROM mam_journal mj
                           WHERE mj.contact_id = {cc}.id AND mj.hook = '{recheck}')))",
        operation = crate::tape::contact::Operation::CartridgeErase.as_str(),
        recheck = crate::tape::mam_journal::Hook::CartridgeEraseRecheck.as_str(),
    )
}

/// **An erase tapectl began and did not record keeps a volume out of
/// service** (ADR-0012 item 339, RV-3, amending item 327's reading). Both
/// unretires call it for each volume they would return: `volume unretire`
/// ([`plan_volume_return`]) and `cartridge unretire`
/// (`super::cartridge::plan_unretire`).
///
/// A `cartridge erase` can begin and not be recorded: it stops part-way, its
/// read-back is inconclusive, its record fails, or its process dies. Its
/// contact journal still holds it: a `cartridge_contacts` row of operation
/// `cartridge erase` on the cartridge (the chip serial names it at the
/// contact's open, `tape::contact`) or on this volume (the erase names the
/// volume File 0's uuid resolved before it writes, so a cartridge the
/// catalog holds by barcode alone, with no serial to name it by, is found
/// too: ADR-0012 item 341, RV3-1). The erase writes nothing unless that row
/// and its recheck row below are recorded (RX-5). One opened at or after the volume's
/// retirement (`retired_at`, its event's timestamp) refuses the return
/// unless something answers it:
/// - an `erased` event on the cartridge at or after the contact's open (the
///   erase, or `cartridge mark-erased`, recorded it; `volume unretire`'s
///   older rule refuses that state first, in its own words);
/// - a full verify of this volume that passed, started at or after the
///   contact closed (or opened, for one that never closed): the tape read
///   whole after the erase. `started_at` and not `completed_at`, because a
///   continued readback is dated from its oldest checkpoint (`db::stats`),
///   so one that leaned on reads from before the erase does not count.
///
/// A contact that **closed without reaching the erase** is no such erase
/// and does not refuse. The erase journals a chip re-read
/// (`mam_journal.hook` `cartridge_erase_recheck`) after the label is typed
/// and File 0 is read again, and immediately before it writes
/// (`volume::erase::erase_in_contact`, step 4); every refusal before that
/// point (a dry run, a tape with nothing to erase, the catalog's
/// cross-check, a wrong label) wrote nothing. A contact left open (its
/// process died) proves nothing either way and refuses.
///
/// Event, contact and verify times are three tables' `datetime('now')`, to
/// the second, on one clock: there is no shared sequence to order them by.
/// They are compared by `julianday`, and a tie counts as "after", so a
/// same-second ambiguity refuses rather than returns.
///
/// A readback interrupted before the erase is not continued by the verify
/// this names (`volume::session::interrupted_readback`, RV3-2), so the first
/// one that passes answers it.
pub(super) fn refuse_an_unrecorded_erase(
    conn: &Connection,
    (vol_id, label): (i64, &str),
    (cartridge_id, barcode): (i64, &str),
    retired_at: &str,
) -> Result<()> {
    let began: Option<(i64, String)> = conn
        .query_row(
            &format!(
                "SELECT cc.id, cc.opened_at FROM cartridge_contacts cc
             WHERE (cc.cartridge_id = ?1 OR cc.volume_id = ?3) AND {began}
               AND julianday(cc.opened_at) >= julianday(?2)
               AND NOT EXISTS (SELECT 1 FROM events e
                                WHERE e.entity_type = 'cartridge'
                                  AND e.entity_id = cc.cartridge_id
                                  AND e.action = 'erased'
                                  AND julianday(e.timestamp) >= julianday(cc.opened_at))
               AND NOT EXISTS (SELECT 1 FROM verification_sessions vs
                                WHERE vs.volume_id = ?3 AND vs.verify_type = 'full'
                                  AND vs.outcome = 'passed'
                                  AND julianday(vs.started_at)
                                      >= julianday(COALESCE(cc.closed_at, cc.opened_at)))
             ORDER BY cc.id DESC LIMIT 1",
                began = erase_began_sql("cc")
            ),
            params![cartridge_id, retired_at, vol_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match began {
        None => Ok(()),
        Some((contact, opened_at)) => Err(TapectlError::Other(format!(
            "volume \"{label}\" does not return to service: a `cartridge erase` of cartridge \
             {barcode} began after the retirement and was not recorded (contact {contact}, \
             opened {opened_at} UTC). It stopped part-way, its read-back was inconclusive, its \
             record failed, or its process ended, so the tape may be partly or wholly erased. \
             To finish the erase, load cartridge {barcode} and run `tapectl cartridge erase`. \
             To prove the tape whole first, run `tapectl volume verify {label}`: a full verify \
             that passes, started after the erase, lets the volume return. Nothing was changed."
        ))),
    }
}
