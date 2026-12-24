//! Binding a volume to the physical cartridge it is being written to
//! (ADR-0010, "Init binds the cartridge").
//!
//! The `cartridge_volumes` join and the whole `cartridges` lifecycle existed
//! only in tests until now: no production path ever wrote the join, because
//! nothing knew WHICH cartridge it was writing. The MAM medium serial is
//! that knowledge, and `volume init` is where it is read.
//!
//! **This module adds no consent gate, deliberately.** The tempting rule —
//! refuse when the cartridge is still bound to a live volume, and make
//! `--force` or the retire lifecycle the way past — was considered and
//! rejected by ADR-0010 ("Binding adds no second consent gate"). `volume
//! init` has already asked the tape itself: a File 0 naming a sealed volume
//! is refused absolutely and one naming another unsealed volume is refused
//! unless `--force` (ADR-0003, issue #27), and that decision is
//! made against the medium's own evidence rather than the catalog's weaker
//! claim about it. An operator who reached binding either loaded a blank or
//! erased tape — the data is already physically gone — or gave `--force`,
//! which is the consent. Demanding a second override for the same act is the
//! ceremony ADR-0008 warns about, and it would turn `mt erase` + `volume
//! init` — the most ordinary reuse there is — into a two-command catalog
//! dance that teaches operators to reach for `--force` by reflex.
//!
//! **That rule holds only on a serial MATCH** (ADR-0010's "Correction
//! 2026-09-14", ADR-0012, issue #155). It rests on two facts, not one: File 0
//! decided consent, AND the MAM serial proves the blank tape in the drive is
//! the cartridge being displaced. A match needs a serial on both sides, so the
//! second fact is missing whenever the DRIVE reports none or the named ROW has
//! none recorded. Then the case is refused rather than gated — see
//! [`refuse_unwitnessed_displacement`], which is a FACT refusal like the rest
//! below, not the consent gate ADR-0010 rejected.
//!
//! So binding RECORDS the displacement instead of relitigating it: the open
//! mount is closed, the displaced volume moves to `erased`, an events row
//! says why, and the caller warns — naming the volume and any unit that just
//! lost its last copy. Nothing is blocked (ADR-0004); the catalog simply
//! stops crediting a copy that no longer physically exists, which is the
//! over-crediting the lifecycle suite's own comment predicted.
//!
//! The refusals binding DOES introduce are all fact errors rather than
//! consent gates — tapectl refuses because it cannot tell what is true, not
//! because it wants the operator to insist:
//!
//! - [`crate::tape::media_detect::resolve_media`] (not in this module): a
//!   registered row whose `media_type` disagrees with the DETECTED generation
//!   means either the row is wrong or the wrong tape is loaded.
//! - [`refuse_retired`]: no amount of consent makes a medium declared
//!   permanently unfit fit again (ADR-0011).
//! - [`require_named_cartridge`]: no serial and no `--cartridge` leaves
//!   nothing to bind to at all (ADR-0012, issue #192).
//! - [`refuse_unwitnessed_displacement`]: no serial MATCH and a `--cartridge`
//!   naming a row still bound to a LIVE volume is undecidable — that
//!   cartridge erased, or a different tape wearing its sticker (ADR-0012,
//!   issue #155).
//! - [`refuse_rebind`]: `cartridge_volumes` carries `UNIQUE(volume_id)`, so a
//!   binding is permanent once its mount is closed (ADR-0012's closing
//!   ruling) — a contact whose medium resolves to a DIFFERENT,
//!   already-registered cartridge than the one a volume is already bound to
//!   is refused, naming both. Called from [`mount_and_record`] ITSELF,
//!   immediately before its `INSERT`, so it guards every writer of
//!   `cartridge_volumes` — `volume init`, `volume write`'s late binding,
//!   `catalog rebuild` — from one place rather than one call site (issue
//!   #162).
//! - [`corroborate_contact`]: at every LATER contact, two KNOWN identities
//!   that disagree — the medium's, the bound row's, File 0's, the volume
//!   named on the command line — mean the wrong tape is loaded (ADR-0012,
//!   issue #193). This is the only one of the six that also WRITES: a bound
//!   row with no serial learns one, once.
//!
//! None of the six takes a `force`, structurally.
//!
//! The last one is where this module stops being only about `volume init`.
//! Everything above `corroborate_contact` ESTABLISHES a binding; everything
//! from it down CHECKS one, at `volume write`, `volume resume`, `volume
//! verify`, `volume read-slices`, `volume compact-read`, `restore`, `catalog
//! rebuild` and `volume identify` alike — one implementation, because six
//! copies of a four-branch rule is how they drift.

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::events;
use crate::destructive::{retire_impacts, RetireImpact};
use crate::error::{Result, TapectlError};
use crate::media::Generation;
use crate::tape::contact::Operation;
use crate::tape::mam::MamInfo;

/// The `cartridges` columns `volume init` needs, for the row it matched.
#[derive(Debug, Clone)]
pub(crate) struct CartridgeRow {
    pub id: i64,
    pub barcode: String,
    pub media_type: String,
    pub nominal_capacity: i64,
    pub status: String,
    pub serial_number: Option<String>,
    /// The operator's typed claim (ADR-0012 amendment, 2026-09-16; issue
    /// #197) — never the chip's own report. Consulted by [`lookup_cartridge`]
    /// only while `serial_number` is `None`; once the chip has spoken this
    /// field is never read again.
    pub operator_serial: Option<String>,
}

/// The outcome of [`lookup_cartridge`]: which row (if any) this write will
/// bind to, and whether an explicit `--cartridge` was overtaken by a
/// serial match.
#[derive(Debug, Clone, Default)]
pub(crate) struct CartridgeLookup {
    pub row: Option<CartridgeRow>,
    /// `--cartridge B` was given, but the loaded medium's MAM serial matched
    /// a DIFFERENT registered cartridge, which wins — the serial is read off
    /// the medium, the barcode is typed by a human. Carries `B` so the
    /// caller can say the request was superseded.
    pub superseded_request: Option<String>,
}

/// One volume displaced from a cartridge by this binding.
pub(crate) struct Displaced {
    pub label: String,
    /// Units with a completed write on the displaced volume, and how many
    /// ADR-0004-eligible copies each still has ELSEWHERE. Computed with
    /// `destructive::retire_impacts` — the one coverage derivation
    /// `volume retire`, `unit mark-tape-only` and `compact-finish` already
    /// share, never re-derived here.
    pub impacts: Vec<RetireImpact>,
}

/// **The** rendering of a displacement warning — ADR-0004 Tier 1 at the
/// irreversible moment, for every caller of [`mount_and_record`].
///
/// It lives here, beside [`Displaced`], because the alternative is what
/// issue #235 was: `volume init` rendered this block inline and `catalog
/// rebuild` — receiving the identical `Displaced` from the identical
/// function — rendered only the label and threw the impacts away in the
/// same statement that received them. A unit could reach ZERO copies during
/// an irreversible step on the disaster-recovery path with nothing saying
/// so. Two callers rendering one result independently IS the defect; one
/// renderer they both call is the fix.
///
/// Returns lines rather than printing them, so the caller chooses the
/// stream (`volume init` uses stderr, to keep `--json` stdout parseable)
/// and its own indent, and so the text is directly testable.
///
/// This warns; it never gates. ADR-0012: "Binding records a displacement,
/// it never gates one" — the File 0 check is the consent point (ADR-0003)
/// and a second gate was deliberately rejected.
pub(crate) fn render_displacement(
    barcode: &str,
    d: &Displaced,
    now: chrono::NaiveDateTime,
) -> Vec<String> {
    let mut lines = vec![format!(
        "warning: cartridge {} previously held volume \"{}\"; it is now marked erased \
         because these bytes are being overwritten (ADR-0010).",
        barcode, d.label,
    )];
    for impact in &d.impacts {
        if impact.other_copies == 0 {
            lines.push(format!(
                "         *** unit \"{}\" [{}] now has ZERO copies ***",
                impact.unit_name, impact.unit_status
            ));
        } else {
            let evidence =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now);
            lines.push(format!(
                "         unit \"{}\" [{}]: {} other copy/copies remain{}",
                impact.unit_name,
                impact.unit_status,
                impact.other_copies,
                evidence.map(|e| format!(" ({e})")).unwrap_or_default(),
            ));
        }
    }
    lines
}

/// What [`bind_cartridge`] did, in enough detail for the caller to say it.
#[derive(Default)]
pub(crate) struct BindOutcome {
    /// `None` when nothing could be bound. Since ADR-0012 (issue #192)
    /// `volume init` refuses before reaching that state
    /// ([`require_named_cartridge`]), so at init this is always `Some`; the
    /// `None` case survives for [`bind_late`], whose no-op on a serial-less
    /// drive is what keeps `volume write` working on volumes initialised
    /// before that rule existed.
    ///
    /// [`bind_late`]: crate::volume::write
    pub cartridge_id: Option<i64>,
    pub barcode: Option<String>,
    /// The cartridge row did not exist and was created from MAM, with its
    /// barcode set to the medium serial.
    pub auto_registered: bool,
    /// The medium serial was recorded onto an existing row that lacked one.
    pub serial_recorded: bool,
    pub displaced: Vec<Displaced>,
}

/// Find the cartridge this write is for, WITHOUT mutating anything.
///
/// Run before the tape is opened, so `--cartridge` naming a cartridge that
/// was never registered fails free — before File 0 is read and long before a
/// `volumes` row exists.
///
/// The MAM serial wins over `--cartridge`: it was read off the medium, while
/// the barcode was typed by a human who may have picked up the wrong tape. A
/// superseded `--cartridge` is not among the refusals binding introduces, so
/// it is reported, not refused.
///
/// ADR-0010's original text called the row-vs-medium *generation* disagreement
/// "the only new refusal"; its 2026-09-14 correction retracts that, and the
/// 2026-09-16 amendment (issue #197) adds two more. This function alone now
/// refuses four ways: a `--cartridge` naming an unregistered barcode, a row
/// carrying a DIFFERENT chip-confirmed serial, a row whose OPERATOR claim
/// disagrees with the loaded medium, and — with no `--cartridge` at all — an
/// `operator_serial` fallback that matches more than one pre-registered row.
///
/// **Matching order (ADR-0012 amendment, 2026-09-16; issue #197):**
/// `serial_number` (chip-confirmed) outranks an explicit `--cartridge`
/// (human-typed), which in turn outranks `operator_serial` (also
/// human-typed, but not even named on this command line). That ordering is
/// deliberate, not incidental — an unconfirmed claim must never outrank an
/// operator's EXPLICIT instruction on THIS invocation, only stand in for a
/// missing one. So the `operator_serial` fallback runs LAST, and only when
/// no `--cartridge` was given at all.
pub(crate) fn lookup_cartridge(
    conn: &Connection,
    serial: Option<&str>,
    requested_barcode: Option<&str>,
) -> Result<CartridgeLookup> {
    let by_serial = match serial {
        Some(s) => select_cartridge(conn, "serial_number", s)?,
        None => None,
    };
    if let Some(row) = by_serial {
        // `--cartridge` names a cartridge by its barcode or its chip serial
        // (ADR-0012 item 208): either names this row.
        let superseded = requested_barcode
            .map(str::trim)
            .filter(|b| *b != row.barcode && Some(*b) != row.serial_number.as_deref())
            .map(str::to_string);
        return Ok(CartridgeLookup {
            row: Some(row),
            superseded_request: superseded,
        });
    }

    if let Some(barcode) = requested_barcode.map(str::trim) {
        // A barcode or the chip serial (ADR-0012 item 208), through the one
        // lookup every `<CARTRIDGE>` argument takes.
        let found = match crate::db::queries::find_cartridge(conn, barcode)? {
            Some(found) => cartridge_row_by_id(conn, found.id)?,
            None => None,
        };
        let row = found.ok_or_else(|| {
            TapectlError::Other(format!(
                "cartridge \"{barcode}\" is not registered. Register it first \
                 (`tapectl cartridge register --barcode {barcode} --generation <GEN>`), \
                 or omit --cartridge and let `volume init` auto-register this medium \
                 from its MAM serial."
            ))
        })?;
        // Reaching here means the loaded medium's serial matched no row. If
        // this one already carries a DIFFERENT serial it is a different
        // physical cartridge, and binding anyway would strand the volume:
        // the first `volume write` re-reads the serial and refuses. Silently
        // re-pointing the row at this medium instead would be worse — it
        // would rewrite one cartridge's identity and history as another's.
        if let (Some(recorded), Some(loaded)) = (&row.serial_number, serial) {
            if recorded != loaded {
                return Err(TapectlError::Other(format!(
                    "cartridge \"{b}\" is registered with medium serial {recorded}, \
                     but the drive holds {loaded}. That is a different physical cartridge. \
                     Load {b}, or omit --cartridge and let this medium register \
                     itself.",
                    b = row.barcode
                )));
            }
        }
        // The sibling case for the OPERATOR's claim rather than a
        // chip-confirmed serial (ADR-0012 amendment, 2026-09-16; issue
        // #197). Only reachable while `serial_number` is still `None` —
        // once the chip has spoken `operator_serial` is never consulted
        // again, mirroring `resolve_media`'s contradicted-generation shape
        // (`src/tape/media_detect.rs`): tapectl cannot tell whether the
        // assertion is wrong or the wrong cartridge is loaded, so it refuses
        // and names the correction rather than silently confirming a claim
        // that disagrees with what is in the drive.
        if row.serial_number.is_none() {
            if let (Some(claimed), Some(loaded)) = (&row.operator_serial, serial) {
                if claimed != loaded {
                    return Err(contradicted_operator_claim(&row.barcode, claimed, loaded));
                }
            }
        }
        return Ok(CartridgeLookup {
            row: Some(row),
            superseded_request: None,
        });
    }

    // Fallback: no `--cartridge` was given and no row's chip-confirmed
    // `serial_number` matched, so try the operator's claim (ADR-0012
    // amendment, 2026-09-16; issue #197) — restricted, by
    // `select_cartridges_by_operator_serial`, to rows the chip has not yet
    // confirmed. Without this a cartridge pre-registered with `cartridge
    // register --serial` would never match when it is first loaded: its
    // claim lives in `operator_serial`, not `serial_number`, and nothing
    // else on this path looks there.
    if let Some(s) = serial {
        let candidates = select_cartridges_by_operator_serial(conn, s)?;
        match candidates.len() {
            0 => {}
            1 => {
                return Ok(CartridgeLookup {
                    row: candidates.into_iter().next(),
                    superseded_request: None,
                });
            }
            _ => {
                let barcodes: Vec<&str> = candidates.iter().map(|r| r.barcode.as_str()).collect();
                return Err(TapectlError::Other(format!(
                    "medium serial {s} matches the operator-claimed serial of {} \
                     pre-registered cartridges ({}), none of them chip-confirmed yet. \
                     tapectl cannot tell which one is in the drive. Name it: \
                     `--cartridge <barcode>`.",
                    candidates.len(),
                    barcodes.join(", ")
                )));
            }
        }
    }

    Ok(CartridgeLookup::default())
}

/// Refuse a `volume init` that can identify no cartridge at all (ADR-0012).
///
/// When the drive reports no medium serial AND no `--cartridge` named a
/// registered row, there is nothing to bind to. ADR-0010 wrote such a volume
/// unbound with a warning; ADR-0012 removed that outcome **at init**, because
/// a volume no cartridge claims is a copy the catalog cannot place: copy
/// counting cannot tell this cartridge from another, `check_loaded_cartridge`
/// has nothing to compare against, and File 0 can attest no identity — the
/// three things the rest of this module exists to provide.
///
/// Like [`refuse_retired`] this takes no `force`: it is a fact tapectl cannot
/// resolve on its own, not a risk to accept. The operator knows which
/// cartridge is in the drive and says so; nothing about `--force` would tell
/// tapectl.
///
/// **This lives here but is called only from `volume_init`, deliberately.**
/// [`bind_cartridge`] must keep accepting `(None, None)` as a clean no-op:
/// `bind_late` also calls it, has no `--cartridge` to offer, and that no-op
/// is what keeps `volume write` working on volumes initialised before this
/// rule existed. A refusal inside `bind_cartridge` would break them. Pure and
/// separate so it can be drilled directly, and so the refusal can run with
/// the other FACT checks — before the tape device is opened and before the
/// transaction, so a refused init leaves nothing behind.
pub(crate) fn require_named_cartridge(
    serial: Option<&str>,
    row: Option<&CartridgeRow>,
) -> Result<()> {
    if serial.is_some() || row.is_some() {
        return Ok(());
    }
    Err(TapectlError::Other(
        "this drive reports no medium serial, so tapectl cannot tell which physical \
         cartridge is loaded. Name it:\n    \
         tapectl volume init <label> --device <dev> --cartridge <barcode>\n\
         \n\
         A volume no cartridge claims is a copy the catalog cannot place: copy counting \
         cannot tell it from another tape, `volume write` cannot check you reloaded the \
         same one, and the tape itself can record no identity. Register the cartridge \
         first if it is new (`tapectl cartridge register --barcode <barcode> \
         --generation <GEN>`). There is no --force for this — it is a fact tapectl \
         cannot resolve on its own, not a risk to accept."
            .to_string(),
    ))
}

/// Refuse a `--cartridge` with NO SERIAL MATCH that would displace a LIVE
/// volume (ADR-0012; ADR-0010's "Correction 2026-09-14"; issue #155).
///
/// ADR-0010's "Binding adds no second consent gate" rests on TWO facts, not
/// one: File 0 has already decided consent, **and** the MAM serial proves the
/// blank tape in the drive is the same cartridge whose volume is being
/// displaced. ADR-0010's correction states the restriction in exactly those
/// terms — the rule "holds only when the cartridge was **matched by MAM
/// serial**" — and a match needs a serial on BOTH sides:
///
/// - The drive reports none. The operator named the row by typed barcode, so
///   the medium that consented via File 0 is a different physical object from
///   the row being erased.
/// - The drive reports one but the named row has none recorded. There is
///   nothing to have matched it against, so the serial proves nothing about
///   *this* row. This case is worse than the first: binding would also write
///   that serial onto the row permanently ([`bind_cartridge`] records a serial
///   onto a row that lacks one), so the real cartridge could never be bound
///   again — data loss with a dead end attached.
///
/// Either way `--cartridge B` over a blank tape is B erased or a different
/// tape wearing B's sticker, and tapectl cannot tell which.
///
/// `lookup_cartridge` has already refused the remaining shape — both serials
/// present and DIFFERENT — so by the time this runs, two `Some`s mean they
/// match. "Witnessed" therefore reduces to `serial.is_some() &&
/// row.serial_number.is_some()`.
///
/// **A non-displacing init is untouched.** ADR-0012's "a bound row that has no
/// serial yet learns it at that contact" governs corroboration, not assertion:
/// where no live volume is displaced this returns `Ok` and the row learns its
/// serial exactly as before.
///
/// So this is refused rather than gated — incoherence, not risk (ADR-0008).
/// Like [`refuse_retired`] and [`require_named_cartridge`] it takes no `force`
/// AT ALL, structurally, so a caller cannot defeat it by mistake. There are two
/// ways past, one per half of the ambiguity (#468). If the tape in the drive
/// is not the one meant (the wrong cartridge is loaded, or another tape wears
/// the sticker), load the right one. If it really is the named cartridge and
/// is to be reused, the operator says the bytes are gone, in the vocabulary
/// that already exists for exactly that statement: `volume retire` or
/// `cartridge mark-erased`. Both of those stop at the absolute zero floor
/// ([`crate::destructive::refuse_last_eligible_copy`]), so the message
/// names the units a live volume holds the last copy of, and the copy that
/// has to be made first. Where the serial DOES match, ADR-0010's original
/// reasoning still governs and the displacement is recorded, not relitigated.
///
/// "Live" is [`crate::policy::coverage::in_service`], the named predicate,
/// never an inlined status list (issue #96). An `initialized` volume is
/// deliberately NOT live: it holds no bytes, and refusing there would block
/// re-initialising a cartridge whose first init was abandoned — an ordinary
/// workflow precisely on the drives this refusal is about.
///
/// **This lives here but is called only from `volume_init`**, for the same
/// reason as [`require_named_cartridge`]: [`bind_cartridge`] must keep
/// accepting a bind with no serial match, because `bind_late` calls it with no
/// `--cartridge` to offer and that no-op is what keeps `volume write` working
/// on volumes initialised before these rules. Pure of the tape and of the
/// transaction, so a refused init leaves nothing behind.
pub(crate) fn refuse_unwitnessed_displacement(
    conn: &Connection,
    serial: Option<&str>,
    row: Option<&CartridgeRow>,
) -> Result<()> {
    let Some(row) = row else { return Ok(()) };
    // Witnessed: the chip named the tape in the drive AND the row has a serial
    // it was named BY. `lookup_cartridge` already refused two Somes that
    // differ, so reaching here with both present means they agree.
    if serial.is_some() && row.serial_number.is_some() {
        return Ok(());
    }

    // No `cv.volume_id != ?` exclusion, unlike `bind_cartridge`'s own
    // displacement query and `free_cartridge_if_last_live`: this runs before
    // the transaction that INSERTs the new `volumes` row, so there is no
    // self-mount to exclude. Every open mount found here belongs to some
    // OTHER volume by construction.
    let sql = format!(
        "SELECT v.id, v.label FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL AND {}
         ORDER BY v.id",
        crate::policy::coverage::in_service("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let live_rows: Vec<(i64, String)> = stmt
        .query_map(params![row.id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    if live_rows.is_empty() {
        return Ok(());
    }
    let live: Vec<String> = live_rows.iter().map(|(_, label)| label.clone()).collect();

    let barcode = &row.barcode;
    let labels = live
        .iter()
        .map(|l| format!("\"{l}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let (is_are, volume_s) = if live.len() == 1 {
        ("is", "volume")
    } else {
        ("are", "volumes")
    };
    let retires = live
        .iter()
        .map(|l| format!("    tapectl volume retire {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    // Why there is no serial MATCH — the two shapes that reach here. Both end
    // in the same place, but an operator staring at a drive that plainly did
    // read a serial needs to be told the gap is in the catalog, not the drive.
    let why = match serial {
        None => "this drive reports no medium serial".to_string(),
        Some(s) => format!(
            "the drive reports medium serial {s}, but \"{barcode}\" has none recorded to \
             compare it against — and binding would write {s} onto \"{barcode}\" \
             permanently, so the real \"{barcode}\" could never be bound again"
        ),
    };
    // The units the way past below would be refused for: `volume retire` and
    // `cartridge mark-erased` both stop at the absolute zero floor
    // (`refuse_last_eligible_copy`), so where a live volume holds the LAST
    // copy of a version the remedy has a step before it.
    let mut only_copies: Vec<String> = Vec::new();
    let mut in_doubt: Vec<String> = Vec::new();
    for (volume_id, label) in &live_rows {
        for impact in retire_impacts(conn, *volume_id)? {
            for version in &impact.at_stake {
                if version.is_last_copy() {
                    only_copies.push(format!(
                        "\"{label}\" holds the only copy of unit \"{}\" v{}",
                        impact.unit_name, version.version
                    ));
                } else if let Some(volumes) = version.in_doubt() {
                    in_doubt.push(format!(
                        "every other copy of unit \"{}\" v{} than \"{label}\"'s is on {}",
                        impact.unit_name,
                        version.version,
                        crate::destructive::named_in_doubt(volumes)
                    ));
                }
            }
        }
    }
    let settle_first = if in_doubt.is_empty() {
        String::new()
    } else {
        format!(
            "Right now {}, which an import that is not settled brought back into service: \
             those two commands refuse (ADR-0008 Tier 3) until `tapectl db settle-import`, \
             and running either one says what to look at first.\n\
             \n",
            in_doubt.join(" and ")
        )
    };
    let copy_first = if only_copies.is_empty() {
        settle_first
    } else {
        format!(
            "Right now {}, so those two commands refuse (ADR-0008 Tier 3: no --force, \
             and --yes does not reach it) until another cartridge holds a copy. \
             Running either one prints the steps that make it.\n\
             \n\
             {settle_first}",
            only_copies.join(" and ")
        )
    };
    // #536: `cartridge mark-erased` asks its own consent from any status
    // but `pending_erase` (`--force`, or the global `--yes`), and an
    // unattended run without it is refused; the remedy carries the flag.
    let (mark_erased_flag, mark_erased_why) = if row.status == "pending_erase" {
        (String::new(), String::new())
    } else {
        (
            " --force".to_string(),
            format!(
                "(its --force is mark-erased's own consent, asked from cartridge status {}; \
                 it does not reach the floor below)\n",
                row.status
            ),
        )
    };
    // Which way the "different tape" half goes depends on whether the drive
    // can name the medium it holds.
    let own_cartridge = match serial {
        Some(_) => "re-run this init without `--cartridge`, so `volume init` registers the \
                    medium in the drive from its serial"
            .to_string(),
        None => "re-run this init with `--cartridge` naming that tape's own barcode \
                 (register it first if it is new: `tapectl cartridge register --barcode \
                 <BARCODE> --generation <GEN>`)"
            .to_string(),
    };
    Err(TapectlError::Other(format!(
        "{why}, so tapectl cannot confirm the tape in the drive is cartridge \
         \"{barcode}\" — and \"{barcode}\" is bound to {volume_s} \
         {labels}, which {is_are} still live.\n\
         \n\
         That makes this undecidable: either \"{barcode}\" has been erased, in which case \
         those bytes are already gone, or a DIFFERENT tape is wearing \"{barcode}\"'s \
         sticker and the real one is still on the shelf, holding whatever copies the \
         catalog credits it with. File 0 consented for the tape in the DRIVE; it says \
         nothing about which cartridge that is. Only a matching medium serial proves \
         that, and there is none here.\n\
         \n\
         Decide which it is.\n\
         \n\
         If the tape in the drive is not the one you meant to initialise (the wrong \
         cartridge is loaded, or another tape wears \"{barcode}\"'s sticker), load the \
         cartridge you meant and {own_cartridge}. Leave \"{barcode}\" alone: it is the \
         one holding {labels}.\n\
         \n\
         If it really is \"{barcode}\" and is to be reused, its bytes are about to be \
         overwritten, so say they are gone first, then re-run this init:\n\
         {retires}\n\
         or, if the whole cartridge is wiped:\n    \
         tapectl cartridge mark-erased {barcode}{mark_erased_flag}\n\
         {mark_erased_why}\
         \n\
         {copy_first}\
         There is no --force for this init — it is a fact tapectl cannot resolve on its \
         own, not a risk to accept."
    )))
}

/// The labels of the live volumes ([`crate::policy::coverage::in_service`])
/// with an open mount on the cartridge whose CHIP serial is `serial` — what
/// the catalog says is recorded on the medium in the drive (issue #400).
/// Empty with no serial: nothing then says which cartridge this is.
///
/// Consulted only when File 0 could not be read and the tape is not
/// provably blank: there, a live volume on this very cartridge turns
/// "unreadable" into "a recorded volume we cannot read", which no `--force`
/// may overwrite. It is not a gate on a displacement File 0 consented to
/// (ADR-0010's rejected second gate): that consent is exactly what an
/// unreadable File 0 never gave.
pub(crate) fn live_volumes_on_serial(
    conn: &Connection,
    serial: Option<&str>,
) -> Result<Vec<String>> {
    let Some(serial) = serial else {
        return Ok(Vec::new());
    };
    let sql = format!(
        "SELECT v.label FROM cartridges c
         JOIN cartridge_volumes cv ON cv.cartridge_id = c.id
         JOIN volumes v ON v.id = cv.volume_id
         WHERE c.serial_number = ?1 AND cv.unmounted_at IS NULL AND {}
         ORDER BY v.id",
        crate::policy::coverage::in_service("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let labels = stmt
        .query_map(params![serial], |r| r.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(labels)
}

/// Evidence, other than File 0 itself, that a tape File 0 could not prove
/// blank IS blank (issue #434; ADR-0012 amendment 2026-10-15, item 57).
///
/// ADR-0003 fails closed: a File 0 that cannot be read, or reads EMPTY, is
/// not consent to write, and `--force` was the way past it. Item 57 narrows
/// that BY EVIDENCE, for exactly two cases, each paired with the one File 0
/// outcome it explains:
///
/// - [`BlankProof::Chip`] explains an UNREADABLE File 0. A cartridge no drive
///   ever wrote has no end-of-data mark at its beginning, so the blank probe
///   cannot prove it blank and st fails the read with the same EIO a
///   damaged recorded tape gives; the chip's lifetime totals reading zero
///   MiB written say nothing was ever recorded.
/// - [`BlankProof::VerifiedErase`] explains an EMPTY File 0. The short
///   `cartridge erase` leaves a filemark at the beginning of the tape, which
///   no read can tell from someone else's filemark; this catalog's own
///   record of having erased THIS cartridge and read it back, with no write
///   to it since, says whose filemark it is.
///
/// Neither reaches a File 0 that READS as something (a mismatch, a sealed
/// volume), and neither is consulted for a cartridge the catalog binds to a
/// live volume. They are consulted only where the probe would otherwise
/// refuse. Every other tape refuses exactly as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BlankProof {
    /// The MAM lifetime totals read zero MiB written, from a read that also
    /// named the cartridge.
    Chip {
        serial: String,
        life_written_mib: i64,
    },
    /// This catalog's `cartridge erase` of the cartridge with this chip
    /// serial, verified by reading the tape back, with no write contact on
    /// it since.
    VerifiedErase {
        barcode: String,
        mode: String,
        erased_at: String,
        erase_contact_id: i64,
        /// The chip's "Total MiB written in medium life" at the erase's
        /// verify read AND now, which agreed (issue #444). `None`: neither
        /// reading carried the attribute (mhvtl), which is no evidence
        /// either way.
        life_written_mib: Option<i64>,
    },
}

impl BlankProof {
    /// The one line the operator sees, and the log carries.
    pub(crate) fn operator_line(&self) -> String {
        match self {
            BlankProof::Chip {
                life_written_mib, ..
            } => format!(
                "blank proven by the chip: {life_written_mib} MiB ever written \
                 (the cartridge's lifetime total) -- no --force needed"
            ),
            BlankProof::VerifiedErase {
                barcode,
                erased_at,
                mode,
                ..
            } => format!(
                "blank proven by this catalog's verified erase on {erased_at} UTC \
                 (cartridge {barcode}, {mode} erase, nothing written to it since) -- \
                 no --force needed"
            ),
        }
    }

    /// The proof as the `created` event's details (`{"blank_proof": ...}`).
    pub(crate) fn details_json(&self) -> String {
        let proof = match self {
            BlankProof::Chip {
                serial,
                life_written_mib,
            } => serde_json::json!({
                "kind": "chip",
                "chip_serial": serial,
                "life_written_mib": life_written_mib,
            }),
            BlankProof::VerifiedErase {
                barcode,
                mode,
                erased_at,
                erase_contact_id,
                life_written_mib,
            } => serde_json::json!({
                "kind": "verified_erase",
                "barcode": barcode,
                "mode": mode,
                "erased_at": erased_at,
                "erase_contact_id": erase_contact_id,
                "life_written_mib": life_written_mib,
            }),
        };
        serde_json::json!({ "blank_proof": proof }).to_string()
    }
}

/// The chip proof: the lifetime total of MiB written reads zero, in a read
/// that also named the cartridge. Pure on the reading `volume init` already
/// holds -- there is no second MAM read. A read that failed, or that lacks
/// the attribute (mhvtl reports none), or that named no serial, proves
/// nothing: fail closed.
pub(crate) fn chip_blank_proof(mam: &MamInfo) -> Option<BlankProof> {
    match (mam.serial.as_deref(), mam.life_written_mib_raw) {
        (Some(serial), Some(0)) => Some(BlankProof::Chip {
            serial: serial.to_string(),
            life_written_mib: 0,
        }),
        _ => None,
    }
}

/// Whether a contact of this kind can write to the medium. Exhaustive, no
/// wildcard: a new tape-touching command is a decision here, never a
/// default -- the catalog proof counts a contact that WROTE as the end of
/// the erase's word.
///
/// `volume write` is also the operation `collection run` records. A later
/// `cartridge erase` is not a write here: a verified one is itself the newest
/// proof, and one that found the tape already EMPTY (or only identified it)
/// wrote nothing. A `drive eject` reads the chip and unloads: it writes nothing
/// either.
fn operation_may_write_the_medium(op: Operation) -> bool {
    match op {
        Operation::VolumeInit | Operation::VolumeWrite | Operation::VolumeResume => true,
        Operation::VolumeVerify
        | Operation::VolumeIdentify
        | Operation::VolumeReadSlices
        | Operation::VolumeCompactRead
        | Operation::RestoreUnit
        | Operation::RestoreVolume
        | Operation::RestoreRawVolume
        | Operation::CatalogRebuild
        | Operation::DrivePoll
        | Operation::CartridgeErase
        | Operation::DriveEject => false,
    }
}

/// The catalog proof, for an EMPTY File 0: this catalog holds a verified
/// SHORT `cartridge erase` of the cartridge whose chip serial is `serial`,
/// and no write contact on that cartridge followed it.
///
/// What counts, precisely (the SQL is quoted in the issue's report):
///
/// 1. The cartridge row is the one whose `serial_number` is `serial` -- the
///    chip's word, never a typed barcode.
/// 2. Its NEWEST `erased` event (`events`, `entity_type = 'cartridge'`)
///    carries `details` naming a `contact_id` and a `mode`. `cartridge
///    mark-erased` writes the same event with NO details: the operator's
///    statement, not a read-back, and it proves nothing. Only `cartridge
///    erase` records the contact, and only after its read-back passed.
///    Newest, so a later `mark-erased` voids an earlier erase.
/// 3. `mode` is `short`. A long erase leaves the tape blank, which proves
///    itself; an EMPTY File 0 after one is a filemark written since.
/// 4. That contact is a `cartridge erase` contact on this cartridge that
///    closed `ok`.
/// 5. No contact on this cartridge with a LATER id (ids, not times: two
///    contacts can share a second) is a write operation
///    ([`operation_may_write_the_medium`]) that did not close `failed`,
///    leaving out `this_contact` -- the contact now asking, which is open
///    and already attached to the cartridge. A `failed` write contact is an
///    init that refused or died before it opened the tape (a wrong
///    generation, a name that matches nothing); counting it would strand
///    the operator on `--force` after any such slip. One that DID write
///    would have left File 0 as an ID thunk, not EMPTY, and this proof would
///    not be asked. Still-open (`outcome IS NULL`) contacts count: unknown.
/// 6. The chip's lifetime-written figure has not moved since the erase
///    (issue #444). Condition 5 sees only THIS catalog's contacts; another
///    tool's `mt weof` plus data after it leaves File 0 EMPTY and leaves no
///    contact here. The chip counts every write by every tool, and the
///    erase journaled its reading at its verify hook
///    ([`life_written_at_erase_verify`]). The figures must be EQUAL: more
///    written since voids the proof, and a counter that went backwards is
///    a different chip or a bad read, not "nothing written". A figure
///    present on one side only is a reading that cannot agree, and also
///    voids it. Only BOTH sides lacking it is "no evidence either way" and
///    leaves the proof as it was: mhvtl reports no lifetime attributes at
///    all, and refusing there would end the proof on the only drive the
///    gate can run.
///
/// A write that left no contact row, or whose cartridge could not be
/// identified, is not seen by 5; 6 closes that for a drive that keeps the
/// counter (the File 0 probe, which just read EMPTY, is the rest of it).
/// The counter is MiB, so a write under a MiB can still read equal where
/// the drive floors; the `initialization_count` tightening waits for a
/// real-drive measurement (issue #444).
pub(crate) fn verified_erase_blank_proof(
    conn: &Connection,
    mam: &MamInfo,
    this_contact: Option<i64>,
) -> Result<Option<BlankProof>> {
    let Some(serial) = mam.serial.as_deref() else {
        return Ok(None);
    };
    let Some(cartridge) = select_cartridge(conn, "serial_number", serial)? else {
        return Ok(None);
    };
    let newest: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT timestamp, details FROM events
             WHERE entity_type = 'cartridge' AND entity_id = ?1 AND action = 'erased'
             ORDER BY id DESC LIMIT 1",
            params![cartridge.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((erased_at, Some(details))) = newest else {
        return Ok(None);
    };
    let Ok(details) = serde_json::from_str::<serde_json::Value>(&details) else {
        return Ok(None);
    };
    let (Some(erase_contact_id), Some(mode)) =
        (details["contact_id"].as_i64(), details["mode"].as_str())
    else {
        return Ok(None);
    };
    if mode != "short" {
        return Ok(None);
    }
    let erase_contact: Option<(String, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT operation, outcome, cartridge_id FROM cartridge_contacts WHERE id = ?1",
            params![erase_contact_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let verified = matches!(
        &erase_contact,
        Some((op, Some(outcome), Some(cid)))
            if op == Operation::CartridgeErase.as_str()
                && outcome == crate::tape::contact::OUTCOME_OK
                && *cid == cartridge.id
    );
    if !verified {
        return Ok(None);
    }
    let writers = Operation::ALL
        .iter()
        .copied()
        .filter(|op| operation_may_write_the_medium(*op))
        .map(|op| format!("'{}'", op.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let wrote_since: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM cartridge_contacts
             WHERE cartridge_id = ?1 AND id > ?2
               AND operation IN ({writers})
               AND (outcome IS NULL OR outcome <> '{failed}')
               AND (?3 IS NULL OR id <> ?3)",
            failed = crate::tape::contact::OUTCOME_FAILED
        ),
        params![cartridge.id, erase_contact_id, this_contact],
        |r| r.get(0),
    )?;
    if wrote_since > 0 {
        return Ok(None);
    }
    let life_written_mib = match (
        life_written_at_erase_verify(conn, erase_contact_id)?,
        mam.life_written_mib_raw,
    ) {
        (None, None) => None,
        (Some(then), Some(now)) if then == now => Some(now),
        _ => return Ok(None),
    };
    Ok(Some(BlankProof::VerifiedErase {
        barcode: cartridge.barcode,
        mode: mode.to_string(),
        erased_at,
        erase_contact_id,
        life_written_mib,
    }))
}

/// The chip's "Total MiB written in medium life" as the erase's verify read
/// journaled it (issue #444): the newest `cartridge_erase_verify` row of
/// that erase contact that read cleanly, its `life_written` attribute.
/// `None` when there is no such row (the journal is best-effort, and a row
/// is written only for the contact that took the read) or the row carries
/// no integer figure there (mhvtl).
fn life_written_at_erase_verify(conn: &Connection, erase_contact_id: i64) -> Result<Option<i64>> {
    let parsed: Option<Option<String>> = conn
        .query_row(
            "SELECT parsed_json FROM mam_journal
             WHERE contact_id = ?1 AND hook = ?2 AND ok = 1
             ORDER BY id DESC LIMIT 1",
            params![
                erase_contact_id,
                crate::tape::mam_journal::Hook::CartridgeEraseVerify.as_str()
            ],
            |r| r.get(0),
        )
        .optional()?;
    let Some(Some(parsed)) = parsed else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<serde_json::Value>(&parsed)
        .ok()
        .and_then(|v| v["life_written"]["value"].as_i64()))
}

/// Refuse to bind a cartridge the operator has declared unfit (ADR-0011).
///
/// This is the ONE status-based refusal binding has, and it is deliberately
/// not the second consent gate ADR-0010 rejected. The difference is the one
/// ADR-0008 draws between risk and incoherence: `volume init` past File 0
/// means the operator either loaded a blank tape or gave `--force`, and
/// ADR-0010 lets that consent stand for the displacement. But no amount of
/// consent makes a medium you have declared permanently unfit fit again —
/// that is a fact about the plastic, not a risk to be accepted.
///
/// So this takes no `force` parameter AT ALL, structurally like
/// `session.rs`'s `check_tape_contact`/`AlreadySealed`: a caller cannot
/// defeat it even by mistake. The escape is `cartridge unretire`, the
/// operator saying they were wrong about the MEDIUM — which is a different
/// statement both from "proceed anyway" and from `cartridge mark-erased`,
/// which says the bytes are gone (ADR-0012, issue #163; ADR-0011's lifecycle
/// diagram carries the dated correction).
///
/// Every other status still binds silently: `in_use`, `pending_erase` and
/// `available` are all ordinary reuse, and refusing them would be exactly
/// the two-command catalog dance ADR-0010 refused to create.
pub(crate) fn refuse_retired(row: &CartridgeRow) -> Result<()> {
    if row.status == "retired_permanent" {
        return Err(TapectlError::Other(format!(
            "cartridge \"{}\" is retired_permanent and must never be written again \
             (ADR-0011). This is a fact about the medium, not a risk judgement — \
             --force does not override it. If the cartridge is in fact usable, say so \
             with `tapectl cartridge unretire {}`, which is the way back.",
            row.barcode, row.barcode
        )));
    }
    Ok(())
}

/// Whether `row` still wears its chip serial as its barcode: the placeholder
/// auto-registration and `cartridge erase` give a cartridge until it has a
/// barcode of its own (ADR-0012 item 219). A row whose chip has not spoken
/// has no placeholder, whatever its barcode says: that barcode was typed.
pub(crate) fn wears_placeholder(row: &CartridgeRow) -> bool {
    row.serial_number.as_deref() == Some(row.barcode.as_str())
}

/// The barcode `volume init` gives the cartridge it binds (ADR-0012 item
/// 219): `--barcode` when given, else the volume's label — the operator's
/// practice, one string on the sticker and on the tape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FirstBarcode {
    pub barcode: String,
    /// `--barcode` named it; otherwise it is the volume's label.
    pub from_flag: bool,
}

impl FirstBarcode {
    /// Where the barcode came from, for the line init prints.
    pub(crate) fn source(&self) -> &'static str {
        if self.from_flag {
            "from --barcode"
        } else {
            "the volume's label"
        }
    }
}

/// What a `volume init` does to the barcode of the cartridge it binds
/// (ADR-0012 item 219; OQ13), decided with the other FACT checks before the
/// drive is opened, so a refusal leaves nothing behind.
///
/// - A cartridge being registered (the chip's serial matched no row), or one
///   still wearing its chip serial as a placeholder ([`wears_placeholder`];
///   1.8.1 registered those), takes `--barcode`, else the volume's label.
///   `Some` is that barcode.
/// - A cartridge with a barcode of its own keeps it: `None`. `--barcode`
///   naming a different one is refused, naming both, with `cartridge
///   relabel` (the command that changes a sticker); `--cartridge` and
///   `--barcode` both given and disagreeing are refused naming both.
/// - With no chip serial (the cartridge named by `--cartridge`), the barcode
///   is the identity File 0 records for this contact, so it is never changed
///   here: `None`, and a disagreeing `--barcode` is refused.
/// - The barcode it would take being ANOTHER cartridge's is refused by name:
///   that may be this very cartridge registered by hand (name it with
///   `--cartridge`), or another one wearing the same sticker.
///
/// The chip serial stays the identity throughout: this only ever chooses the
/// sticker's text.
pub(crate) fn plan_first_barcode(
    conn: &Connection,
    label: &str,
    barcode_flag: Option<&str>,
    cartridge_flag: Option<&str>,
    serial: Option<&str>,
    row: Option<&CartridgeRow>,
) -> Result<Option<FirstBarcode>> {
    let flag =
        match barcode_flag.map(str::trim) {
            Some("") => return Err(TapectlError::Other(
                "--barcode is empty: give the text on the cartridge's sticker, or leave it out \
                 and the cartridge takes the volume's label"
                    .to_string(),
            )),
            other => other,
        };
    // A cartridge with a barcode of its own: `--barcode` must agree with it.
    let keeps = |r: &CartridgeRow| -> Result<Option<FirstBarcode>> {
        match flag {
            Some(b) if b != r.barcode => Err(barcode_disagrees(r, b, cartridge_flag)),
            _ => Ok(None),
        }
    };
    let Some(serial) = serial else {
        // No chip serial: `--cartridge` named the row, and its barcode is the
        // identity this contact records on tape (ADR-0012).
        return match row {
            Some(r) => keeps(r),
            None => Ok(None),
        };
    };
    if let Some(r) = row {
        if !wears_placeholder(r) {
            return keeps(r);
        }
    }
    let first = FirstBarcode {
        barcode: flag.unwrap_or(label).to_string(),
        from_flag: flag.is_some(),
    };
    if row.is_some_and(|r| r.barcode == first.barcode) {
        return Ok(None);
    }
    if let Some(other) = select_cartridge(conn, "barcode", &first.barcode)? {
        return Err(first_barcode_taken(&first, serial, &other));
    }
    Ok(Some(first))
}

/// `--barcode B` against a cartridge that already wears a barcode of its own.
fn barcode_disagrees(row: &CartridgeRow, flag: &str, cartridge_flag: Option<&str>) -> TapectlError {
    let chip = match &row.serial_number {
        Some(s) => format!("chip serial {s}"),
        None => "no chip serial read yet".to_string(),
    };
    let lead = match cartridge_flag {
        Some(c) => format!(
            "--cartridge {c} and --barcode {flag} disagree: --cartridge {c} names cartridge \
             \"{}\" ({chip}), which already wears the barcode \"{}\".",
            row.barcode, row.barcode
        ),
        None => format!(
            "--barcode {flag}: the loaded cartridge is registered as \"{}\" ({chip}) and \
             already wears that barcode.",
            row.barcode
        ),
    };
    TapectlError::Other(format!(
        "{lead} --barcode names the sticker of a cartridge being registered, or of one still \
         wearing its chip serial as a placeholder. Leave --barcode out to write to \"{b}\" as \
         it is, or change its sticker first: `tapectl cartridge relabel {b} {flag}`.",
        b = row.barcode
    ))
}

/// The barcode a cartridge would take is already another cartridge's.
fn first_barcode_taken(first: &FirstBarcode, serial: &str, other: &CartridgeRow) -> TapectlError {
    let b = &first.barcode;
    let lead = if first.from_flag {
        format!("--barcode {b}: cartridge \"{b}\" is already registered")
    } else {
        format!(
            "this cartridge (chip serial {serial}) would take its volume's label \"{b}\" as its \
             barcode (ADR-0012 item 219), but cartridge \"{b}\" is already registered"
        )
    };
    match &other.serial_number {
        // Another chip: certainly another cartridge.
        Some(theirs) => TapectlError::Other(format!(
            "{lead}, and its chip reports serial {theirs}: a different cartridge. Each \
             cartridge wears its own barcode. Give this one its own: `--barcode <sticker>`."
        )),
        // Never loaded: it may be this very cartridge, registered by hand.
        None => TapectlError::Other(format!(
            "{lead}, and no chip serial is recorded for it yet. tapectl cannot tell whether it \
             is this cartridge, registered by hand before it was loaded, or another one. If \
             it is this one, name it: `--cartridge {b}` (its serial is recorded at this \
             init). If not, give this one its own barcode: `--barcode <sticker>`."
        )),
    }
}

/// Give the cartridge `cartridge_id` its first barcode (ADR-0012 item 219),
/// in the binding's transaction, recorded as `cartridge relabel` records a
/// relabel: a `renamed` change of its `barcode`.
pub(crate) fn give_first_barcode(
    conn: &Connection,
    cartridge_id: i64,
    old: &str,
    first: &FirstBarcode,
) -> Result<()> {
    let why = if first.from_flag {
        "volume init --barcode"
    } else {
        "volume init: the volume's label (ADR-0012 item 219)"
    };
    give_first_barcode_because(conn, cartridge_id, old, first, why)
}

/// [`give_first_barcode`] with the reason the event records: `catalog
/// rebuild` gives a cartridge it registers File 0's volume label the same
/// way (ADR-0012 item 226).
pub(crate) fn give_first_barcode_because(
    conn: &Connection,
    cartridge_id: i64,
    old: &str,
    first: &FirstBarcode,
    why: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE cartridges SET barcode = ?1 WHERE id = ?2",
        params![first.barcode, cartridge_id],
    )?;
    events::log_event(
        conn,
        "cartridge",
        cartridge_id,
        Some(&first.barcode),
        "renamed",
        Some("barcode"),
        Some(old),
        Some(&first.barcode),
        Some(why),
        None,
    )?;
    Ok(())
}

/// The `cartridges` row with id `id`, as [`select_cartridge`] reads one.
pub(crate) fn cartridge_row_by_id(conn: &Connection, id: i64) -> Result<Option<CartridgeRow>> {
    Ok(conn
        .query_row(
            "SELECT id, barcode, media_type, nominal_capacity, status, serial_number, operator_serial
             FROM cartridges WHERE id = ?1",
            params![id],
            |r| {
                Ok(CartridgeRow {
                    id: r.get(0)?,
                    barcode: r.get(1)?,
                    media_type: r.get(2)?,
                    nominal_capacity: r.get(3)?,
                    status: r.get(4)?,
                    serial_number: r.get(5)?,
                    operator_serial: r.get(6)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn select_cartridge(
    conn: &Connection,
    column: &str,
    value: &str,
) -> Result<Option<CartridgeRow>> {
    // `column` is never operator input: both call sites pass a literal.
    let sql = format!(
        "SELECT id, barcode, media_type, nominal_capacity, status, serial_number, operator_serial
         FROM cartridges WHERE {column} = ?1"
    );
    // `.optional()?`, never `.ok()`: a locked database or a malformed query
    // must surface as an error, not silently read as "not registered" — which
    // would auto-register a duplicate cartridge for a tape that already has
    // one.
    let row = conn
        .query_row(&sql, params![value], |r| {
            Ok(CartridgeRow {
                id: r.get(0)?,
                barcode: r.get(1)?,
                media_type: r.get(2)?,
                nominal_capacity: r.get(3)?,
                status: r.get(4)?,
                serial_number: r.get(5)?,
                operator_serial: r.get(6)?,
            })
        })
        .optional()?;
    Ok(row)
}

/// Rows whose OPERATOR-typed claim matches `value`, restricted to
/// `serial_number IS NULL` (ADR-0012 amendment, 2026-09-16; issue #197):
/// once the chip has spoken, `operator_serial` is never consulted again, so a
/// row the chip has already confirmed under a DIFFERENT serial must never
/// match here.
///
/// Returns every match rather than assuming uniqueness — `operator_serial`
/// carries no UNIQUE index (two operators can mistype the same wrong value;
/// see the migration 016 header), so each CALLER decides what to do with more
/// than one.
///
/// `pub(crate)` for `catalog rebuild`'s `mam`-identity resolve (issue #214),
/// which is not on `lookup_cartridge`'s path at all — it resolves File 0's
/// own claim, not a `--cartridge`, and so needs this query directly. The
/// query and the `serial_number IS NULL` restriction are unchanged by that:
/// both callers want exactly the rows the chip has not yet confirmed.
pub(crate) fn select_cartridges_by_operator_serial(
    conn: &Connection,
    value: &str,
) -> Result<Vec<CartridgeRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, barcode, media_type, nominal_capacity, status, serial_number, operator_serial
         FROM cartridges WHERE operator_serial = ?1 AND serial_number IS NULL",
    )?;
    let rows = stmt
        .query_map(params![value], |r| {
            Ok(CartridgeRow {
                id: r.get(0)?,
                barcode: r.get(1)?,
                media_type: r.get(2)?,
                nominal_capacity: r.get(3)?,
                status: r.get(4)?,
                serial_number: r.get(5)?,
                operator_serial: r.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The one error text for "a MAM read contradicts a named row's OPERATOR
/// claim" (ADR-0012 amendment, 2026-09-16; issue #197) — shared by
/// [`lookup_cartridge`] (an explicit `--cartridge` at `volume init`),
/// [`corroborate_contact`] (every later contact) and
/// [`record_medium_serial`] (`catalog rebuild`'s resolve step, and the
/// structural backstop for the other two). Three call sites is exactly how
/// this kind of message drifts if it is typed three times, so it is typed
/// once. Mirrors `media_detect::resolve_media`'s contradicted-generation
/// shape: name both values, say tapectl cannot tell which is wrong, point at
/// the correction.
fn contradicted_operator_claim(barcode: &str, claimed: &str, loaded: &str) -> TapectlError {
    TapectlError::Other(format!(
        "cartridge \"{barcode}\" asserts operator-claimed serial {claimed}, but the loaded \
         medium reports {loaded}. Either the assertion is wrong or the wrong cartridge is \
         loaded, and tapectl cannot tell which. If the assertion is wrong: `tapectl cartridge \
         edit {barcode} --serial {loaded}`. If the wrong cartridge is loaded: load the right \
         one."
    ))
}

/// Register the cartridge whose CHIP reported `serial`, with that serial as
/// both its identity and its placeholder barcode, in `status` — the one
/// INSERT `volume init`'s auto-registration (`in_use`, a volume is about to
/// be bound) and `cartridge erase` (`available`, ADR-0012 2026-10-12 item 51)
/// share. Only a chip-witnessed serial is ever passed here.
///
/// Refuses, by name, a serial that is already some row's BARCODE (see the
/// comment inside); the caller has already found no row by `serial_number`.
pub(crate) fn register_from_chip(
    conn: &Connection,
    s: &str,
    generation: Generation,
    mam: &MamInfo,
    status: &str,
) -> Result<i64> {
    // The MAM serial matched no row by `serial_number` (else
    // `lookup_cartridge` would have returned it here already),
    // but `barcode` is `TEXT NOT NULL UNIQUE` and this INSERT is
    // about to bind `s` to BOTH columns. If a row already
    // carries `s` as its BARCODE -- exactly what an operator
    // gets by hand-registering a cartridge using the serial
    // printed on its shell, before it was ever loaded -- the
    // INSERT below collides. Refuse by name instead of
    // surfacing the raw UNIQUE constraint failure: silently
    // adopting that row would rewrite its identity on a guess,
    // the same mistake `lookup_cartridge` already refuses for
    // the sibling case above (a `--cartridge` naming a row with
    // a DIFFERENT recorded serial). This takes no `force` --
    // it is a fact tapectl cannot resolve on its own, not a
    // risk to accept.
    if select_cartridge(conn, "barcode", s)?.is_some() {
        return Err(TapectlError::Other(format!(
            "this medium reports serial {s}, which matches no registered \
                 cartridge — but a cartridge is already registered under the \
                 barcode \"{s}\". tapectl cannot tell whether that is this same \
                 physical cartridge, registered by hand before it was ever \
                 loaded, or a different one whose sticker happens to read the \
                 same. It will not guess.\n\
                 \n\
                 If it IS this cartridge, record that on the row, then \
                 re-run this command:\n    \
                 tapectl cartridge edit \"{s}\" --serial {s}\n\
                 (That writes the OPERATOR's claim, which this lookup then \
                 finds and the chip's own reading confirms. Unlike \
                 `--cartridge`, it works from `volume write` too, which has \
                 no such flag.)\n\
                 \n\
                 If it is a DIFFERENT cartridge, give the registered one a \
                 barcode of its own and retry:\n    \
                 tapectl cartridge relabel {s} <new-barcode>"
        )));
    }
    // `total_load_count` is bound explicitly (not left to the
    // schema's `DEFAULT 0`) so a drive that reports no load
    // count leaves this brand-new row NULL -- "never observed",
    // not a false "zero loads" (issue #184).
    //
    // `nominal_capacity` is the GENERATION TABLE's native figure
    // for the detected medium, never the caller's resolved
    // capacity (ADR-0010 decision 3, issue #183). A drive
    // `capacity_override` sits ABOVE the cartridge row in that
    // decision's precedence ladder precisely so it can lie about
    // ONE volume on ONE drive (mhvtl's 2400 MB fiction); writing
    // that resolved figure onto a brand-new row would make the
    // next `volume init` — on any drive, override or none — read
    // the drive's lie back as an operator's declaration at
    // `cartridge register --capacity`. The row describes the
    // plastic; only `volumes.capacity_bytes` (written by the
    // caller before this ever runs) is allowed to carry the
    // override.
    conn.execute(
        "INSERT INTO cartridges
                (barcode, media_type, manufacturer, serial_number,
                 tape_length_meters, nominal_capacity, status, total_load_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?8, ?7)",
        params![
            s,
            generation.as_str(),
            mam.manufacturer.as_deref(),
            s,
            mam.length_meters,
            generation.native_capacity_bytes() as i64,
            mam.load_count,
            status,
        ],
    )?;
    let id = conn.last_insert_rowid();
    events::log_created(conn, "cartridge", id, s, None)?;
    Ok(id)
}

/// What [`resolve_or_register_cartridge`] found or created — the row
/// [`mount_and_record`] mounts the volume onto, plus the two facts specific
/// to RESOLUTION (`auto_registered`, `serial_recorded`) that mounting itself
/// has no way to know.
struct ResolvedCartridge {
    id: i64,
    barcode: String,
    prior_status: String,
    auto_registered: bool,
    serial_recorded: bool,
}

/// Find or auto-register the cartridge a write is for, WITHOUT mounting
/// anything — the resolve half of what [`bind_cartridge`] used to do in one
/// function (issue #165 item 2, split so `catalog rebuild` can run its OWN
/// resolution — a serial OR a barcode identity, neither of which this
/// function knows about — and still share [`mount_and_record`]'s tail).
///
/// `Ok(None)` is the `bind_late` no-op: no row and no serial, nothing to bind
/// to. `volume_init` never sees it — [`require_named_cartridge`] refuses
/// first.
fn resolve_or_register_cartridge(
    conn: &Connection,
    row: Option<&CartridgeRow>,
    serial: Option<&str>,
    generation: Generation,
    mam: &MamInfo,
) -> Result<Option<ResolvedCartridge>> {
    match row {
        Some(r) => {
            // Record the serial on a row that was pre-registered by hand and
            // has now been seen in a drive for the first time.
            let mut serial_recorded = false;
            if r.serial_number.is_none() {
                if let Some(s) = serial {
                    // One writer, shared with `corroborate_contact`'s learn
                    // branch (ADR-0012, issue #193): write-once is the
                    // caller's `serial_number IS NULL` guard, here and
                    // there, rather than a rule spelled twice.
                    record_medium_serial(conn, r.id, &r.barcode, s)?;
                    serial_recorded = true;
                }
            }
            Ok(Some(ResolvedCartridge {
                id: r.id,
                barcode: r.barcode.clone(),
                prior_status: r.status.clone(),
                auto_registered: false,
                serial_recorded,
            }))
        }
        None => match serial {
            // Auto-register: the barcode IS the medium serial, because that
            // is the only identifier the tape itself carries. An operator who
            // wants a human barcode registers the cartridge first and passes
            // --cartridge.
            Some(s) => {
                let id = register_from_chip(conn, s, generation, mam, "in_use")?;
                Ok(Some(ResolvedCartridge {
                    id,
                    barcode: s.to_string(),
                    prior_status: "in_use".to_string(),
                    auto_registered: true,
                    serial_recorded: false,
                }))
            }
            // No row, no serial: nothing to bind to. mhvtl drives that
            // expose no medium serial land here, and lose nothing but the
            // binding itself.
            None => Ok(None),
        },
    }
}

/// Refuse to (re-)bind `volume_id` to `cartridge_id` when it is already,
/// permanently, bound to a DIFFERENT cartridge (ADR-0012, issue #162).
///
/// `cartridge_volumes` carries `UNIQUE(volume_id)`: a volume gets at most one
/// row for its whole life, open or closed. ADR-0012's closing sentence —
/// "a binding is permanent once its mount is closed" — makes that row's
/// cartridge a FACT once the mount exists, not a risk to accept. So,
/// structurally like [`refuse_retired`], [`require_named_cartridge`] and
/// [`refuse_unwitnessed_displacement`], this takes **no `force` parameter at
/// all**:
///
/// - no open mount for `volume_id` → `Ok(())`: nothing to conflict with, the
///   ordinary first bind.
/// - an open mount naming `cartridge_id` itself → `Ok(())`: a genuine
///   no-op — the same pair, re-asserted, which every caller below relies on
///   for an idempotent re-run.
/// - an open mount naming a DIFFERENT cartridge → `Err`, naming both
///   barcodes and the volume's label.
///
/// Compares `cartridge_id`s, never barcodes — a barcode is a relabelable
/// sticker (ADR-0012), the row id is the identity.
///
/// Called from [`mount_and_record`] immediately before its `INSERT`, so
/// every writer of `cartridge_volumes` — `volume init` (via
/// [`bind_cartridge`]), `volume write`'s late binding, and `catalog
/// rebuild` — gets the same refusal from the same place.
pub(crate) fn refuse_rebind(conn: &Connection, volume_id: i64, cartridge_id: i64) -> Result<()> {
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT c.id, c.barcode
             FROM cartridge_volumes cv
             JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
            params![volume_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((existing_id, existing_barcode)) = existing else {
        return Ok(());
    };
    if existing_id == cartridge_id {
        return Ok(());
    }
    let new_barcode: String = conn.query_row(
        "SELECT barcode FROM cartridges WHERE id = ?1",
        params![cartridge_id],
        |r| r.get(0),
    )?;
    let label: String = conn.query_row(
        "SELECT label FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    Err(TapectlError::Other(format!(
        "volume \"{label}\" is already bound to cartridge \"{existing_barcode}\", but this \
         contact resolves to cartridge \"{new_barcode}\". A binding is permanent once its \
         mount is closed (ADR-0012) — there is no --force for this; it is a fact tapectl \
         cannot resolve on its own, not a risk to accept. If \"{new_barcode}\" and \
         \"{existing_barcode}\" are the same physical cartridge registered twice, resolve \
         that by hand; if \"{existing_barcode}\"'s data is in fact gone, say so first \
         (`tapectl volume retire {label}` or `tapectl cartridge mark-erased \
         {existing_barcode}`)."
    )))
}

/// Mount `volume_id` onto `cartridge_id` and record everything that follows
/// from that: recording (never refusing) whatever it displaces, the
/// `cartridge_volumes` mount itself, ADR-0011 location inheritance, and the
/// `in_use` transition — the shared tail of every caller that has already
/// resolved (or auto-registered) a cartridge row (issue #165 item 2).
///
/// Call inside the same transaction as the volume row it mounts: a volume
/// that exists but is not bound, or a displacement recorded for a volume that
/// was never created, are both worse than either change alone.
///
/// - `serial` — the MAM medium serial, if this contact read one. Decides
///   `identity_source` (`Some` → `"mam"`, `None` → `"operator"`) exactly as
///   [`bind_cartridge`] always has.
/// - `mam` — used only for `total_load_count` bookkeeping here (the
///   auto-register write already happened in [`resolve_or_register_cartridge`]).
/// - `displaced_by` — names the ACT that is doing the displacing, for the
///   `events` row's detail text: `` `volume init` `` for the original two
///   callers, `` `catalog rebuild` `` for the new one (issue #165 item 3).
///   [`bind_cartridge`] passes `"volume init"` unconditionally — including
///   for `bind_late`'s late binding — which is pre-existing, byte-identical
///   behaviour this refactor does not change.
/// - `update_status` — `false` skips the final `in_use` transition entirely,
///   leaving `cartridges.status` exactly as found. The one caller that needs
///   this is `catalog rebuild` recording a mount onto a `retired_permanent`
///   cartridge (ADR-0012, issue #165 item 3): the mount is a physical fact,
///   but no amount of contact makes a medium declared permanently unfit fit
///   again, and flipping it to `in_use` here would say otherwise. Every
///   other caller passes `true`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mount_and_record(
    conn: &Connection,
    volume_id: i64,
    cartridge_id: i64,
    barcode: &str,
    prior_status: &str,
    serial: Option<&str>,
    mam: &MamInfo,
    displaced_by: &str,
    update_status: bool,
) -> Result<BindOutcome> {
    let mut outcome = BindOutcome {
        cartridge_id: Some(cartridge_id),
        barcode: Some(barcode.to_string()),
        ..BindOutcome::default()
    };

    // --- record the displacement (ADR-0010: never refuse it) -------------
    // Still never refused HERE, and the one case ADR-0010's rule does not
    // cover was already refused upstream: `volume_init` calls
    // `refuse_unwitnessed_displacement` before the transaction, so a
    // `--cartridge` with no serial MATCH naming a row bound to a live volume
    // never reaches this loop (ADR-0012, issue #155). What does reach it is a
    // serial match — where the medium itself proves which cartridge this is —
    // or a displacement of something not live.
    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.status FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL AND cv.volume_id != ?2",
    )?;
    let displaced: Vec<(i64, String, String)> = stmt
        .query_map(params![cartridge_id, volume_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    for (vol_id, label, prior) in &displaced {
        // Computed BEFORE the status change, so the evidence describes the
        // world the operator is being warned about.
        let impacts = retire_impacts(conn, *vol_id)?;
        conn.execute(
            "UPDATE volumes SET status = 'erased' WHERE id = ?1",
            params![vol_id],
        )?;
        events::log_field_change(
            conn,
            "volume",
            *vol_id,
            label,
            "erased",
            "status",
            Some(prior),
            "erased",
            None,
        )?;
        events::log_event(
            conn,
            "cartridge",
            cartridge_id,
            Some(barcode),
            "displaced",
            None,
            Some(label),
            None,
            Some(&format!(
                "volume \"{label}\" was displaced by `{displaced_by}` writing a new volume \
                 to this cartridge (ADR-0010); its bytes are gone from the medium"
            )),
            None,
        )?;
        outcome.displaced.push(Displaced {
            label: label.clone(),
            impacts,
        });
    }

    conn.execute(
        "UPDATE cartridge_volumes SET unmounted_at = datetime('now')
         WHERE cartridge_id = ?1 AND unmounted_at IS NULL AND volume_id != ?2",
        params![cartridge_id, volume_id],
    )?;

    // --- bind ------------------------------------------------------------
    // `identity_source` records which identity THIS BINDING was established
    // under (ADR-0012, migration 014, issue #192), and the rule has no
    // inference in it: `serial` IS the MAM read, so `Some` means the chip
    // identified this cartridge and `None` means the operator named it with
    // `volume init --cartridge <barcode>`. `volume write` reads this back to
    // fill File 0's `[media].cartridge_identity_source`, taking
    // `cartridges.serial_number` for 'mam' and `.barcode` for 'operator', so
    // the tape and the catalog cannot disagree about which string identifies
    // the cartridge.
    //
    // `bind_late` always reaches here with `Some` (it early-returns when no
    // serial is readable), so a late binding is always 'mam' — which is
    // exactly right: it exists only because a serial became readable.
    //
    // `refuse_rebind` (issue #162) runs BEFORE the insert: a volume already
    // bound to a DIFFERENT cartridge is refused loudly rather than silently
    // dropped. Once that check stands, the only way an open mount for
    // `volume_id` can still exist here is a re-assertion of THIS SAME
    // cartridge — a genuine no-op, skipped below rather than re-inserted
    // (inserting it again would still violate `UNIQUE(volume_id)`). With
    // both cases handled above the `INSERT`, a UNIQUE violation on it is a
    // bug, not an expected outcome, so it is a plain `INSERT` — no
    // `OR IGNORE`.
    refuse_rebind(conn, volume_id, cartridge_id)?;
    let already_mounted: bool = conn
        .query_row(
            "SELECT 1 FROM cartridge_volumes WHERE volume_id = ?1 AND unmounted_at IS NULL",
            params![volume_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let identity_source = if serial.is_some() { "mam" } else { "operator" };
    if !already_mounted {
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
             VALUES (?1, ?2, ?3)",
            params![cartridge_id, volume_id, identity_source],
        )?;
    }

    // ADR-0011 promises that a cartridge's place and its volumes' places
    // "cannot disagree", and reasons about `cartridge move` and `volume move`
    // as the only writers of the pair. Binding is a THIRD writer: it attaches
    // a volume to a cartridge that may already sit somewhere, and a volume
    // written to a cartridge on the offsite shelf would otherwise be recorded
    // nowhere at all -- `catalog locate` would have no answer for the very
    // tape whose place the catalog knows. Inherit it, the same way
    // `crate::location::move_together` records one, so the guarantee holds for every writer
    // rather than for two of the three.
    let cart_loc: Option<i64> = conn.query_row(
        "SELECT location_id FROM cartridges WHERE id = ?1",
        params![cartridge_id],
        |row| row.get(0),
    )?;
    if let Some(loc_id) = cart_loc {
        let vol_loc: Option<i64> = conn.query_row(
            "SELECT location_id FROM volumes WHERE id = ?1",
            params![volume_id],
            |row| row.get(0),
        )?;
        if vol_loc.is_none() {
            conn.execute(
                "INSERT INTO volume_movements (volume_id, from_location, to_location)
                 VALUES (?1, NULL, ?2)",
                params![volume_id, loc_id],
            )?;
            conn.execute(
                "UPDATE volumes SET location_id = ?1 WHERE id = ?2",
                params![loc_id, volume_id],
            )?;
        }
    }

    if !update_status {
        return Ok(outcome);
    }

    // `in_use` unconditionally, from ANY prior status. A precondition here
    // would be a consent gate in disguise: `pending_erase -> mt erase ->
    // volume init` is exactly the ordinary reuse ADR-0010 protects.
    //
    // `total_load_count` is recorded at the same contact (issue #184): it is
    // a monotone counter the DRIVE maintains, so this SETs the observed
    // value rather than incrementing it. `COALESCE(?2, total_load_count)`
    // means a read with no load count (`mam.load_count` is `None`) leaves
    // whatever was already recorded alone -- a later contact that cannot
    // read the attribute must not erase a value an earlier one established.
    // For the auto-register branch above, that prior value is already
    // exactly what this same MAM read produced (`None` or `Some`), so this
    // is a no-op there, not a second, conflicting write.
    if prior_status != "in_use" {
        conn.execute(
            "UPDATE cartridges SET status = 'in_use', last_use = datetime('now'),
                 total_load_count = COALESCE(?2, total_load_count)
             WHERE id = ?1",
            params![cartridge_id, mam.load_count],
        )?;
        events::log_field_change(
            conn,
            "cartridge",
            cartridge_id,
            barcode,
            "updated",
            "status",
            Some(prior_status),
            "in_use",
            None,
        )?;
    } else {
        conn.execute(
            "UPDATE cartridges SET last_use = datetime('now'),
                 total_load_count = COALESCE(?2, total_load_count)
             WHERE id = ?1",
            params![cartridge_id, mam.load_count],
        )?;
    }

    Ok(outcome)
}

/// Bind `volume_id` to the cartridge in the drive, recording (never
/// refusing) whatever it displaces — the one case ADR-0010's rule does not
/// cover having already been refused upstream by
/// [`refuse_unwitnessed_displacement`] (ADR-0012, issue #155).
///
/// Call inside the same transaction as the `volumes` INSERT: a volume that
/// exists but is not bound, or a displacement recorded for a volume that was
/// never created, are both worse than either change alone.
///
/// - `row` — the [`lookup_cartridge`] match, if there was one.
/// - `serial` — the MAM medium serial, if readable. With no row AND no
///   serial there is nothing to bind to and the volume is written unbound.
/// - `generation` — used only when auto-registering, and only to record the
///   detected generation's OWN native capacity onto the new row's
///   `nominal_capacity` (ADR-0010 decision 3, issue #183) — never any
///   caller-resolved figure; `volumes.capacity_bytes` is written by
///   `volume_write` alone, from a value this function never sees (its own
///   dead `capacity_bytes` parameter was dropped, issue #202).
///
/// A thin composition of [`resolve_or_register_cartridge`] +
/// [`mount_and_record`] (issue #165 item 2): resolve or auto-register, then
/// mount with `displaced_by = "volume init"` and `update_status = true`,
/// unconditionally — `bind_late` calls this too, so its own late binding also
/// reports as `` `volume init` ``, exactly as it always has. Behaviour is
/// unchanged by the split; every test below still drives this one function.
pub(crate) fn bind_cartridge(
    conn: &Connection,
    volume_id: i64,
    row: Option<&CartridgeRow>,
    serial: Option<&str>,
    generation: Generation,
    mam: &MamInfo,
) -> Result<BindOutcome> {
    let Some(resolved) = resolve_or_register_cartridge(conn, row, serial, generation, mam)? else {
        return Ok(BindOutcome::default());
    };
    let mut outcome = mount_and_record(
        conn,
        volume_id,
        resolved.id,
        &resolved.barcode,
        &resolved.prior_status,
        serial,
        mam,
        "volume init",
        true,
    )?;
    outcome.auto_registered = resolved.auto_registered;
    outcome.serial_recorded = resolved.serial_recorded;
    Ok(outcome)
}

// ── Corroboration at contact (ADR-0012, issue #193) ─────────────────────
//
// Everything above this line is about ESTABLISHING a binding at `volume
// init`. Everything below is about CHECKING it at every later contact —
// the other half of the same ADR-0012 ruling, and deliberately one
// implementation rather than one per call site.

/// What the catalog claims about the volume a contact names.
///
/// Built by [`claim_for_volume`]. The absence of the whole struct (the
/// caller passing `None`) is the DR case: a tape whose volume row does not
/// exist yet, which corroborates against nothing and proceeds.
#[derive(Debug, Clone)]
pub(crate) struct CatalogClaim {
    pub volume_label: String,
    /// `volumes.uuid`, read PLAINLY. Never via `volume::write::volume_uuid`,
    /// which self-heals a NULL by WRITING one — corroboration on a read path
    /// must not mutate the catalog just to have something to compare.
    pub volume_uuid: Option<String>,
    /// The open `cartridge_volumes` mount, when the volume has one. `None`
    /// is an absence (an unbound volume), never a contradiction.
    pub bound: Option<BoundCartridge>,
}

/// The cartridge a volume is currently mounted on, as the catalog has it.
#[derive(Debug, Clone)]
pub(crate) struct BoundCartridge {
    pub cartridge_id: i64,
    pub barcode: String,
    pub serial_number: Option<String>,
    /// The BINDING's identity source (migration 014): `"mam"`, `"operator"`,
    /// or `None` for a binding predating #192. Recorded for completeness —
    /// the `operator` case is corroborated by the EXISTENCE of this binding,
    /// not by anything compared against this field.
    pub identity_source: Option<String>,
    /// The operator's claimed serial (ADR-0012 amendment, 2026-09-16; issue
    /// #197), consulted by [`corroborate_contact`] only while
    /// `serial_number` is still `None`. Needed here, not just in
    /// [`record_medium_serial`]'s own check, because that check runs inside
    /// a BEST-EFFORT block this function swallows errors from — a
    /// contradiction must be a real refusal, not a swallowed warning.
    pub operator_serial: Option<String>,
}

/// What File 0 says, when File 0 was readable and parseable.
///
/// Every field is independently optional because every one of them is an
/// ABSENCE when missing: a tape that could not be read, a legacy thunk with
/// no `[media]` table, a pre-#192 `[media]` with no identity source. None of
/// those is a contradiction (issue #193: "Corroboration refuses a
/// contradiction, never an absence").
///
/// [`File0Facts::unreadable`] is the one field that is not a fact about the
/// cartridge's identity but about this reader.
#[derive(Debug, Clone, Default)]
pub(crate) struct File0Facts {
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub media: Option<crate::volume::format::IdThunkMedia>,
    /// Why this tapectl cannot read the tape File 0 describes, when File 0
    /// WAS read and says so: the sentence [`crate::volume::format::check_id_thunk_readable`]
    /// gives raw and rebuild (an unknown `requires` feature, another magic or
    /// layout, claims that do not parse; ADR-0012 2026-10-06 item 15, #476).
    /// `None` is both "readable" and "File 0 could not be read at all" — an
    /// absence, which proceeds. A read path that goes on to read the tape's
    /// content refuses on `Some`, before it makes a scratch directory, loads
    /// a key or reads a slice; the facts carry the verdict so that costs no
    /// second read of File 0.
    pub unreadable: Option<String>,
    /// File 0 is a volume of another layout than 3 (`volume-format-v3.md`
    /// §7.6; item 269): its label and layout, nothing else of it. Set with
    /// [`File0Facts::unreadable`], whose sentence names it.
    pub other_layout: Option<crate::volume::format::OtherLayout>,
    /// File 0's `[layout] seal_marker` pointer, when its `[layout]` table
    /// parsed: where a verify plans the seal when File 3 is damaged, from
    /// this same read (ADR-0012 item 350, Q48), not a second read of File 0.
    pub seal_marker: Option<i32>,
}

impl File0Facts {
    /// These facts, or the refusal when File 0 said this tapectl cannot read
    /// the tape ([`File0Facts::unreadable`]; ADR-0012 2026-10-06 item 15,
    /// #476). The one line every read contact that goes on to read a tape's
    /// slices or files takes right after `read_file0_facts`, so the refusal is
    /// the text `volume::raw` and `volume::rebuild` give, before any content
    /// is read and at no cost to the tape: it is a verdict on the File 0 text
    /// the contact has already read. A File 0 that could not be read at all
    /// carries none and passes, as before.
    pub(crate) fn readable(self) -> Result<Self> {
        match self.unreadable {
            Some(why) => Err(TapectlError::Other(why)),
            None => Ok(self),
        }
    }

    /// File 0's `cartridge_serial` **if and only if it is a chip serial**.
    ///
    /// `Some("operator")` means the string is a BARCODE, and ADR-0012 says
    /// in terms that it is "corroborated through the catalog binding, not by
    /// comparing its recorded barcode to the row's — the row may since have
    /// been relabelled" (`cartridge relabel`, issue #160, is a legitimate
    /// act). So it contributes nothing here, and the corroboration for that
    /// case is the binding itself.
    ///
    /// `None` means UNKNOWN and MUST NOT be read as `"mam"`: every tape
    /// written before the field existed omits it, and defaulting would make
    /// all of them falsely attest a chip-verified serial
    /// (`volume-format-v3.md` §1.1).
    fn chip_serial(&self) -> Option<&str> {
        let media = self.media.as_ref()?;
        match media.cartridge_identity_source.as_deref() {
            Some("mam") => Some(media.cartridge_serial.as_str()),
            _ => None,
        }
    }
}

/// Everything this contact can see about the medium in the drive.
///
/// `serial` is the MAM chip read (`None` = the drive cannot see one, as on
/// some virtual drives); `file0` is what the tape's own File 0 attests
/// (`File0Facts::default()` = not read, or unparseable).
#[derive(Debug, Clone, Default)]
pub(crate) struct MediumFacts {
    pub serial: Option<String>,
    pub file0: File0Facts,
    /// The contact itself showed this is the volume's cartridge, apart from
    /// File 0: a write past every refusal, its seal recorded (ADR-0012 item
    /// 365, Q8). With `file0` naming the claim's label and uuid, what lets a
    /// serial-less row learn the chip's serial ([`MediumFacts::proves`]).
    pub proven: bool,
}

impl MediumFacts {
    /// The MAM read alone — the shape the two WRITE contacts use.
    ///
    /// `volume write` and `volume resume` deliberately offer no File 0 here:
    /// their File-0 discipline is the ADR-0003 CONSENT gate
    /// (`check_fresh_write_contact` for a fresh write, `check_tape_contact`
    /// → divergence → quarantine for a resume), and a fact refusal running
    /// first would pre-empt both — including the quarantine that is how a
    /// resume is supposed to record a divergent tape.
    pub(crate) fn from_serial(serial: Option<String>) -> Self {
        Self {
            serial,
            file0: File0Facts::default(),
            proven: false,
        }
    }

    /// The MAM read plus File 0 — the shape every READ contact uses.
    pub(crate) fn new(serial: Option<String>, file0: File0Facts) -> Self {
        Self {
            serial,
            file0,
            proven: false,
        }
    }

    /// The MAM read of a contact that wrote this volume past every refusal
    /// and recorded its seal (ADR-0012 item 365, Q8): the write's own proof
    /// that the loaded cartridge is the volume's.
    pub(crate) fn proven(serial: Option<String>) -> Self {
        Self {
            serial,
            file0: File0Facts::default(),
            proven: true,
        }
    }

    /// Whether this contact showed the loaded cartridge is `claim`'s volume:
    /// [`MediumFacts::proven`], or File 0 naming its label AND its uuid
    /// (ADR-0012 item 365, Q8, review 15 G3-1). A blank or unreadable File 0,
    /// a bare chip read, or a label without the uuid shows nothing.
    fn proves(&self, claim: &CatalogClaim) -> bool {
        self.proven
            || (self.file0.label.as_deref() == Some(claim.volume_label.as_str())
                && self.file0.uuid.is_some()
                && self.file0.uuid == claim.volume_uuid)
    }
}

/// What [`corroborate_contact`] concluded. There is no "refused" variant:
/// a contradiction is an `Err`, like every other fact refusal in this
/// module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Corroboration {
    /// Every fact both sides know agrees, or one side does not know it.
    Agreed,
    /// The bound row had no serial recorded and the medium reported one, so
    /// the row has now learnt it — once.
    SerialLearned { barcode: String, serial: String },
}

/// Read File 0 off `store` and parse what it says about identity, LENIENTLY.
///
/// Never errors. A tape read failure, a File 0 that is not v2, a missing
/// `[media]` table — all are absences, and an absence proceeds (ADR-0010's
/// read-path leniency, issue #193's constraint 1). The refusals this feeds
/// are for two KNOWN facts that disagree.
pub(crate) fn read_file0_facts(store: &mut dyn crate::store::Store) -> File0Facts {
    // Bounded (issue #400): read no further than `SMALL_FILE_CAP`.
    let raw = match crate::volume::tape_map::read_file0(store) {
        Ok(raw) => raw,
        Err(e) => {
            tracing::warn!(err = %e, "could not read File 0 at contact; corroborating without it");
            return File0Facts::default();
        }
    };
    file0_facts_from_text(&String::from_utf8_lossy(&raw))
}

/// [`read_file0_facts`] over File 0 text already in hand — the shape
/// `volume identify` needs, having just read and printed those bytes.
pub(crate) fn file0_facts_from_text(text: &str) -> File0Facts {
    use crate::volume::format;
    let identity = format::parse_id_thunk_identity(text).ok();
    File0Facts {
        label: identity.as_ref().map(|i| i.label.clone()),
        uuid: identity.as_ref().map(|i| i.uuid.clone()),
        media: format::parse_id_thunk_media(text).ok(),
        unreadable: format::check_id_thunk_readable(text)
            .err()
            .map(|e| e.to_string()),
        other_layout: format::recognise_other_layout(text),
        seal_marker: format::parse_id_thunk_layout_pointers(text)
            .ok()
            .map(|p| p.seal_marker),
    }
}

/// The backend that resolved for `device` and **the whole MAM reading** it
/// yielded, or `None` when no backend resolved.
///
/// Returns the whole `MamInfo`, not just the serial it used to (issue #296):
/// the contact record wants the chip's `load_count` from the SAME reading the
/// corroboration check takes its serial from, and the `st` driver refuses a
/// second concurrent open, so there is no second reading to be had. One read,
/// one value, both purposes — `ContactSite::medium_serial` is how the serial
/// is taken back out.
///
/// LENIENT by construction (ADR-0010, "Read paths stay usable without a
/// configured drive"): the MAM lives behind the drive's SCSI generic
/// node, which is only known from a configured backend. A rebuilt machine
/// with keys and no `drive add` gets `None` — an absence, so every read
/// path still works, which is exactly ADR-0005's DR path.
///
/// Resolved through [`crate::config::resolve_device`], NOT by comparing
/// `device_tape` to `device` as strings. That raw comparison is issue #187's
/// defect, and this was a second instance of it the issue did not name: the
/// device-numbering hazard makes a `/dev/tape/by-id/...` path the RECOMMENDED
/// form, and a by-id path never string-matches the `/dev/nstN` a backend
/// records. The failure was silent and pointed the wrong way — no serial
/// reads as an ABSENCE, and corroboration treats absence as "cannot see,
/// cannot contradict" and proceeds. So following the recommended practice
/// quietly switched off the cartridge-identity check on every read path.
///
/// The read's verbatim capture is HELD in `reads` (issue #297) — hook
/// `loaded_medium_serial`, the second of a read path's two MAM reads — and
/// journalled when the command's contact opens. No backend, no read, nothing
/// held.
pub(crate) fn loaded_medium<'a>(
    config: &'a crate::config::Config,
    device: &str,
    reads: &crate::tape::mam_journal::MamReads<'_>,
) -> Option<(
    &'a crate::config::LtoBackendConfig,
    crate::tape::mam::MamInfo,
)> {
    let backend = crate::config::resolve_device(config, Some(device))
        .ok()
        .and_then(|(_, b)| b)?;
    let det = crate::tape::media_detect::detect(device, &backend.device_sg);
    reads.hold(
        crate::tape::mam_journal::Hook::LoadedMediumSerial,
        det.capture,
    );
    Some((backend, det.mam))
}

/// The catalog's claim about one volume, for [`corroborate_contact`].
pub(crate) fn claim_for_volume(
    conn: &Connection,
    volume_id: i64,
    label: &str,
) -> Result<CatalogClaim> {
    let volume_uuid: Option<String> = conn
        .query_row(
            "SELECT uuid FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    // `.optional()?`, never `.ok()` — the same rule `select_cartridge`
    // states: a locked or malformed database must surface, not silently read
    // as "unbound" and wave a wrong cartridge through.
    let bound = conn
        .query_row(
            "SELECT c.id, c.barcode, c.serial_number, cv.identity_source, c.operator_serial
             FROM cartridge_volumes cv
             JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
            params![volume_id],
            |r| {
                Ok(BoundCartridge {
                    cartridge_id: r.get(0)?,
                    barcode: r.get(1)?,
                    serial_number: r.get(2)?,
                    identity_source: r.get(3)?,
                    operator_serial: r.get(4)?,
                })
            },
        )
        .optional()?;
    Ok(CatalogClaim {
        volume_label: label.to_string(),
        volume_uuid,
        bound,
    })
}

/// Corroborate one volume at contact: load the catalog's claim about it and
/// run [`corroborate_contact`] against it.
///
/// **The entry point every contact uses** — `volume write`, `volume resume`,
/// `volume verify`, `volume read-slices`, `volume compact-read`, `restore`,
/// `catalog rebuild` and `volume identify`. It exists so a call site is one
/// line and cannot get the claim wrong; the RULE is still the one function
/// below.
///
/// A learnt serial is announced here rather than inside the rule, so every
/// contact reports it identically and none has to remember to.
pub(crate) fn corroborate_volume(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    medium: &MediumFacts,
) -> Result<Corroboration> {
    let claim = claim_for_volume(conn, volume_id, label)?;
    let outcome = corroborate_contact(conn, Some(&claim), medium, None)?;
    if let Corroboration::SerialLearned { barcode, serial } = &outcome {
        eprintln!(
            "note: cartridge \"{barcode}\" had no medium serial recorded; learnt {serial} \
             from the tape in the drive at this contact."
        );
    }
    Ok(outcome)
}

/// Corroborate the loaded medium against the catalog, at ANY contact
/// (ADR-0012, issue #193). **The one implementation; never re-write it per
/// call site.**
///
/// ADR-0012, the corroboration half of "A cartridge is known by the serial
/// its chip reports; a barcode is a label":
///
/// > when the medium and the bound row both have a serial they must agree,
/// > and a different serial is a different cartridge, refused; a bound row
/// > that has no serial yet learns it at that contact, once (`NULL` → value,
/// > never value → value) — unless another row already holds that serial, in
/// > which case the loaded tape *is* that other cartridge and the write is
/// > refused; when the medium reports no serial, `--cartridge` must name the
/// > bound row. A File 0 whose identity source is `operator` is corroborated
/// > through the catalog binding, not by comparing its recorded barcode to
/// > the row's — the row may since have been relabelled.
///
/// CONTEXT.md **Contact**: "the only moment the tape is authoritative, and
/// therefore the reconciliation event".
///
/// **Absence is not contradiction.** This is the rule the call sites get
/// wrong and the one to re-read before adding any refusal here. A drive that
/// reports no serial, a row with none recorded, a volume with no binding, a
/// missing or unparseable File 0, a `cartridge_identity_source` that is not
/// there — every one of those is a fact this contact cannot see, and a check
/// that cannot see cannot refuse (the rule [`check_loaded_cartridge`]'s doc
/// comment introduced, preserved verbatim here). Only two KNOWN facts that
/// differ are a contradiction. `claim = None` — the rebuilt machine, the DR
/// path, a `catalog rebuild` on a tape whose row does not exist yet —
/// proceeds unconditionally.
///
/// [`check_loaded_cartridge`]: crate::volume::write
///
/// **`identity_source = "operator"` is corroborated THROUGH THE BINDING.**
/// File 0 names the volume; the volume's open `cartridge_volumes` mount
/// names the cartridge. That chain IS the corroboration. File 0's recorded
/// barcode is never string-matched against `cartridges.barcode`, because
/// `cartridge relabel` (issue #160) is a legitimate act and the sticker may
/// since have changed — see [`File0Facts::chip_serial`].
///
/// Like [`refuse_retired`], [`require_named_cartridge`] and
/// [`refuse_unwitnessed_displacement`], this takes **no `force` parameter at
/// all**, structurally, so no caller can defeat it by mistake. Its refusals
/// are facts tapectl cannot resolve on its own, not risks to accept
/// (ADR-0008).
///
/// `requested_barcode` is the ruling's `--cartridge` clause. Today only
/// `volume init` has that flag, and init is the ESTABLISHING event
/// ([`lookup_cartridge`] + [`require_named_cartridge`] +
/// [`refuse_unwitnessed_displacement`]), so every production contact passes
/// `None`. The branch lives here anyway: the whole point of this function is
/// that the rule exists once, so a contact that later gains the flag wires
/// it in rather than writing a fifth copy.
pub(crate) fn corroborate_contact(
    conn: &Connection,
    claim: Option<&CatalogClaim>,
    medium: &MediumFacts,
    requested_barcode: Option<&str>,
) -> Result<Corroboration> {
    // ABSENCE: no catalog claim at all. The DR path — a tape whose volume
    // row does not exist yet — has nothing to contradict, so it proceeds.
    let Some(claim) = claim else {
        return Ok(Corroboration::Agreed);
    };
    let label = &claim.volume_label;

    // CONTRADICTION: File 0 names a DIFFERENT volume than the one asked
    // about (issue #164). Checked before the cartridge, because it is the
    // cheaper and more legible statement of the same wrong-tape fact.
    if let Some(found) = &claim_mismatch_label(claim, medium) {
        return Err(TapectlError::Other(format!(
            "wrong tape: this command names volume \"{label}\", but the loaded cartridge's \
             File 0 identifies volume \"{found}\". Load \"{label}\"'s cartridge, or re-run \
             naming \"{found}\". There is no --force for this — it is a fact tapectl cannot \
             resolve on its own, not a risk to accept."
        )));
    }
    if let (Some(found), Some(expected)) = (&medium.file0.uuid, &claim.volume_uuid) {
        if !found.is_empty() && !expected.is_empty() && found != expected {
            return Err(TapectlError::Other(format!(
                "wrong tape: volume \"{label}\" is uuid {expected} in this catalog, but the \
                 loaded cartridge's File 0 carries uuid {found} under the same label. A label \
                 can be reused after a retire; the uuid cannot, so this is a different volume \
                 (`layout-session.md`). There is no --force for this."
            )));
        }
    }

    // ABSENCE: the volume has no open binding, so there is no cartridge
    // claim to corroborate. `bind_late` exists precisely for volumes
    // initialised before ADR-0010 and must keep working.
    let Some(bound) = &claim.bound else {
        return Ok(Corroboration::Agreed);
    };
    let barcode = &bound.barcode;

    // The ruling's first clause: the medium and the bound row both have a
    // serial, so they must agree. Wording preserved from the
    // `check_loaded_cartridge` this replaces, so an operator who has seen
    // this refusal before still recognises it.
    if let (Some(recorded), Some(loaded)) = (&bound.serial_number, &medium.serial) {
        if recorded != loaded {
            return Err(TapectlError::Other(format!(
                "wrong cartridge: volume \"{label}\" was initialised on {recorded} \
                 (cartridge {barcode}), the drive holds {loaded}. Load that cartridge, or \
                 `volume init` a new label on this one."
            )));
        }
    }

    // File 0's own claim, but ONLY where it says the string is a chip serial
    // — see `File0Facts::chip_serial` for why `operator` and `None` are not.
    if let Some(file0_chip) = medium.file0.chip_serial() {
        if let Some(loaded) = &medium.serial {
            if file0_chip != loaded {
                return Err(TapectlError::Other(format!(
                    "wrong cartridge: the tape's own File 0 records that volume \"{label}\" was \
                     written to medium serial {file0_chip}, but the drive reports {loaded}. \
                     Those are two different cartridges. There is no --force for this."
                )));
            }
        }
        if let Some(recorded) = &bound.serial_number {
            if file0_chip != recorded {
                return Err(TapectlError::Other(format!(
                    "wrong cartridge: the tape's own File 0 records that volume \"{label}\" was \
                     written to medium serial {file0_chip}, but this catalog binds it to \
                     cartridge {barcode} (serial {recorded}). There is no --force for this."
                )));
            }
        }
    }

    // The ruling's third clause: with no serial off the medium, the bound
    // row is the only thing identifying the cartridge, so an explicit
    // `--cartridge` naming a different row is a contradiction.
    if medium.serial.is_none() {
        if let Some(requested) = requested_barcode {
            if requested != barcode {
                return Err(TapectlError::Other(format!(
                    "wrong cartridge: --cartridge names \"{requested}\", but volume \"{label}\" \
                     is bound to cartridge \"{barcode}\" — and this drive reports no medium \
                     serial, so tapectl cannot tell which tape is actually loaded. Name \
                     \"{barcode}\", or load the cartridge you did name. There is no --force \
                     for this."
                )));
            }
        }
        return Ok(Corroboration::Agreed);
    }

    // The ruling's second clause: a bound row that has no serial yet LEARNS
    // it at this contact, once. `value -> value` is impossible by
    // construction — this arm is only reached when `serial_number IS NULL`.
    let Some(loaded) = medium.serial.as_deref() else {
        return Ok(Corroboration::Agreed);
    };
    if bound.serial_number.is_some() {
        return Ok(Corroboration::Agreed);
    }

    // ...but ONLY for a binding that never had one. `bind_cartridge` records
    // `identity_source = 'mam'` exactly when its `serial` argument was
    // `Some` (migration 014), so `'mam'` with a NULL `serial_number` is not
    // ADR-0012's "a bound row that has no serial YET" — it is a row that HAD
    // a chip serial and has since lost it. That is an inconsistent catalog,
    // and `volume::write::resolve_cartridge_identity` already refuses it by
    // name, pointing at `db backup`.
    //
    // Learning here would silently repair it from THIS CONTACT'S MAM read
    // and make that guard unreachable — sealing File 0 with a serial taken
    // from whichever drive happened to write the tape, which is precisely
    // the source #192 rejected ("the identity comes from the binding, never
    // from a fresh MAM read"). A damaged catalog is not a fact this contact
    // can establish, so it is left exactly as it is: an ABSENCE on the read
    // paths, and the write path's own refusal where it matters.
    if bound.identity_source.as_deref() == Some("mam") {
        tracing::warn!(
            cartridge = %barcode,
            "binding claims a chip-reported identity but the cartridge row records no \
             serial; not learning one from this contact (inconsistent catalog)"
        );
        return Ok(Corroboration::Agreed);
    }

    // ...unless another row already holds that serial, in which case the
    // loaded tape IS that other cartridge. Refused BEFORE the UPDATE and by
    // name: `idx_cartridges_serial_number` would otherwise surface this as a
    // bare UNIQUE constraint error, which names neither cartridge.
    if let Some(other) = row_holding_serial(conn, loaded, bound.cartridge_id)? {
        return Err(TapectlError::Other(format!(
            "wrong cartridge: the drive reports medium serial {loaded}, which this catalog \
             already records for cartridge \"{other}\" — so the loaded tape IS \"{other}\", \
             not \"{barcode}\", which volume \"{label}\" is bound to. Load \"{barcode}\", or \
             if \"{other}\" and \"{barcode}\" are the same physical cartridge registered \
             twice, resolve that first. There is no --force for this — it is a fact tapectl \
             cannot resolve on its own, not a risk to accept."
        )));
    }

    // ...or the bound row itself carries an OPERATOR claim that disagrees
    // (ADR-0012 amendment, 2026-09-16; issue #197). This is a REAL refusal,
    // deliberately checked HERE and not left to `record_medium_serial`'s own
    // check alone: everything below is the BEST-EFFORT block, and a write
    // failure there is swallowed to a warning on purpose (a locked catalog
    // must not turn a working contact into a failure). A CONTRADICTION is
    // not a write failure — it is exactly the fact this function exists to
    // refuse — so it must never reach that swallow.
    if let Some(claimed) = &bound.operator_serial {
        if claimed != loaded {
            return Err(contradicted_operator_claim(barcode, claimed, loaded));
        }
    }

    // ADR-0012 item 365 (Q8, review 15 G3-1): learnt only where this contact
    // showed the loaded cartridge is the volume's (File 0 naming its label
    // and uuid, or a write's seal); a chip read alone, before any of that,
    // could teach the row a wrong cartridge's serial for good.
    if !medium.proves(claim) {
        return Ok(Corroboration::Agreed);
    }

    // BEST-EFFORT, deliberately (issue #193's judgement point). The serial is
    // a fact the chip reported; it is true whether or not this contact's
    // operation succeeds, so it is recorded rather than discarded. But
    // learning is BOOKKEEPING, not consent: every refusal above has already
    // run, and nothing downstream reads this row again. So a catalog that
    // cannot be written — read-only media, a locked database, the DR machine
    // — warns and proceeds, because an unwritable catalog must never turn a
    // working READ into a failure (ADR-0010's read-path leniency). On a
    // write path a locked database fails at the next statement anyway.
    tracing::info!(
        cartridge = %barcode,
        serial = %loaded,
        // How the binding was established (migration 014). Not compared
        // against anything — an `operator` binding is corroborated by its own
        // existence — but it is the fact that EXPLAINS the missing serial, so
        // it belongs beside the repair in the log.
        bound_as = bound.identity_source.as_deref().unwrap_or("unknown"),
        "recording the medium serial for a binding that had none"
    );
    if let Err(e) = record_medium_serial(conn, bound.cartridge_id, barcode, loaded) {
        tracing::warn!(
            err = %e,
            cartridge = %barcode,
            serial = %loaded,
            "could not record the medium serial learnt at this contact (continuing)"
        );
        return Ok(Corroboration::Agreed);
    }
    Ok(Corroboration::SerialLearned {
        barcode: barcode.clone(),
        serial: loaded.to_string(),
    })
}

/// File 0's label when it DISAGREES with the claim's, else `None`.
///
/// Split out so the absence rule is legible at the call site: an
/// unparseable File 0 has no label, and no label is no contradiction.
fn claim_mismatch_label(claim: &CatalogClaim, medium: &MediumFacts) -> Option<String> {
    let found = medium.file0.label.as_ref()?;
    (found != &claim.volume_label).then(|| found.clone())
}

/// The barcode of a DIFFERENT cartridge row already recording `serial`.
fn row_holding_serial(conn: &Connection, serial: &str, excluding: i64) -> Result<Option<String>> {
    let found = conn
        .query_row(
            "SELECT barcode FROM cartridges WHERE serial_number = ?1 AND id != ?2",
            params![serial, excluding],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    Ok(found)
}

/// Record a medium serial onto a cartridge row that has none, with the
/// events row that says where it came from.
///
/// The ONE writer of `cartridges.serial_number` on the binding paths, shared
/// by [`bind_cartridge`] (establishing), [`corroborate_contact`] (learning at
/// a later contact), and `catalog rebuild`'s own resolve step (issue #165
/// item 3: an operator-identity File 0 whose bound row has no serial yet,
/// learned from a serial this contact separately observed). Write-once is
/// the CALLER's guarantee — every caller calls it only under `serial_number
/// IS NULL` — which is what makes ADR-0012's "`NULL` → value, never value →
/// value" structural rather than a rule repeated in three places.
///
/// **Also the ONE place that checks a MAM read against `operator_serial`**
/// (ADR-0012 amendment, 2026-09-16; issue #197). `lookup_cartridge` already
/// refuses this contradiction at `volume init`, before the tape is even
/// opened, but its OTHER two callers — [`corroborate_contact`]'s learn
/// branch (every later contact: `volume write`, `resume`, `verify`,
/// `read-slices`, `compact-read`, `restore`, `volume identify`) and `catalog
/// rebuild`'s resolve step — never go through `lookup_cartridge` at all. Since
/// all three funnel through this one function to actually WRITE
/// `serial_number`, the confirm/contradict rule is stated here once rather
/// than duplicated (or, worse, missed) at each of them. A claim that AGREES
/// is simply superseded by the chip's own reading, which is about to become
/// the truth; a claim that DISAGREES means either the assertion was wrong or
/// the wrong cartridge is loaded, and tapectl cannot tell which — the same
/// shape `media_detect::resolve_media` uses for a contradicted generation.
pub(crate) fn record_medium_serial(
    conn: &Connection,
    cartridge_id: i64,
    barcode: &str,
    serial: &str,
) -> Result<()> {
    let operator_serial: Option<String> = conn.query_row(
        "SELECT operator_serial FROM cartridges WHERE id = ?1",
        params![cartridge_id],
        |r| r.get(0),
    )?;
    if let Some(claimed) = &operator_serial {
        if claimed != serial {
            return Err(contradicted_operator_claim(barcode, claimed, serial));
        }
    }

    conn.execute(
        "UPDATE cartridges SET serial_number = ?1 WHERE id = ?2",
        params![serial, cartridge_id],
    )?;
    events::log_field_change(
        conn,
        "cartridge",
        cartridge_id,
        barcode,
        "updated",
        "serial_number",
        None,
        serial,
        None,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn register(conn: &Connection, barcode: &str, gen: &str, serial: Option<&str>, status: &str) {
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
             VALUES (?1, ?2, 2500000000000, ?3, ?4)",
            params![barcode, gen, serial, status],
        )
        .unwrap();
    }

    /// Issue #434: the chip proof is a clean zero from a read that also
    /// named the cartridge. A missing attribute (mhvtl, a failed read), a
    /// non-zero total, or no serial is nothing.
    #[test]
    fn the_chip_proves_blank_only_on_a_clean_zero_that_names_its_cartridge() {
        let mam = |serial: Option<&str>, life: Option<i64>| MamInfo {
            serial: serial.map(str::to_string),
            life_written_mib_raw: life,
            ..MamInfo::default()
        };
        assert_eq!(
            chip_blank_proof(&mam(Some("S"), Some(0))),
            Some(BlankProof::Chip {
                serial: "S".into(),
                life_written_mib: 0
            })
        );
        assert_eq!(chip_blank_proof(&mam(Some("S"), Some(1))), None);
        assert_eq!(chip_blank_proof(&mam(Some("S"), None)), None);
        assert_eq!(chip_blank_proof(&mam(None, Some(0))), None);
        assert_eq!(chip_blank_proof(&MamInfo::default()), None);
    }

    /// Issue #434: every operation is classified (the match is exhaustive),
    /// and the writers are exactly the three that open a tape to record on it.
    #[test]
    fn only_init_write_and_resume_contacts_count_as_writes() {
        let writers: Vec<&str> = Operation::ALL
            .iter()
            .copied()
            .filter(|op| operation_may_write_the_medium(*op))
            .map(Operation::as_str)
            .collect();
        assert_eq!(writers, ["volume init", "volume write", "volume resume"]);
    }

    /// Issue #400: the live volumes on the cartridge whose chip serial is
    /// given — sealed and open-mounted counts, an `initialized` or a
    /// closed-mount one does not, and no serial names nothing.
    #[test]
    fn live_volumes_on_serial_names_only_live_open_mounted_volumes() {
        let conn = db::open_memory().unwrap();
        db::allow_two_open_mounts(&conn);
        register(&conn, "C1", "LTO-6", Some("SER-1"), "in_use");
        let cid: i64 = conn
            .query_row("SELECT id FROM cartridges WHERE barcode = 'C1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        for (label, status, open) in [
            ("LIVE", "sealed", true),
            ("NEW", "initialized", true),
            ("OLD", "sealed", false),
        ] {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2)",
                params![label, status],
            )
            .unwrap();
            let vid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source,
                                                unmounted_at)
                 VALUES (?1, ?2, 'mam', CASE WHEN ?3 THEN NULL ELSE datetime('now') END)",
                params![cid, vid, open],
            )
            .unwrap();
        }
        assert_eq!(
            live_volumes_on_serial(&conn, Some("SER-1")).unwrap(),
            vec!["LIVE".to_string()]
        );
        assert!(live_volumes_on_serial(&conn, Some("OTHER"))
            .unwrap()
            .is_empty());
        assert!(live_volumes_on_serial(&conn, None).unwrap().is_empty());
    }

    /// Like [`register`], but for a PRE-REGISTERED cartridge: the operator's
    /// claim lives in `operator_serial`, `serial_number` stays `NULL`
    /// (ADR-0012 amendment, 2026-09-16; issue #197) — the shape
    /// `cartridge register --serial` actually produces since the fix.
    fn register_claimed(conn: &Connection, barcode: &str, gen: &str, operator_serial: &str) {
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, operator_serial, status)
             VALUES (?1, ?2, 2500000000000, ?3, 'available')",
            params![barcode, gen, operator_serial],
        )
        .unwrap();
    }

    fn row_serial_columns(conn: &Connection, barcode: &str) -> (Option<String>, Option<String>) {
        conn.query_row(
            "SELECT serial_number, operator_serial FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn new_volume(conn: &Connection, label: &str) -> i64 {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
            params![label],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn volume_status(conn: &Connection, id: i64) -> String {
        conn.query_row(
            "SELECT status FROM volumes WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn cartridge_status(conn: &Connection, id: i64) -> String {
        conn.query_row(
            "SELECT status FROM cartridges WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn binding_identity_source(conn: &Connection, volume_id: i64) -> Option<String> {
        conn.query_row(
            "SELECT identity_source FROM cartridge_volumes
             WHERE volume_id = ?1 AND unmounted_at IS NULL",
            params![volume_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn open_mounts(conn: &Connection, cartridge_id: i64) -> Vec<i64> {
        let mut stmt = conn
            .prepare(
                "SELECT volume_id FROM cartridge_volumes
                 WHERE cartridge_id = ?1 AND unmounted_at IS NULL ORDER BY volume_id",
            )
            .unwrap();
        stmt.query_map(params![cartridge_id], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    // ---- lookup_cartridge ------------------------------------------------

    #[test]
    fn a_serial_match_finds_the_registered_cartridge() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        assert_eq!(found.row.unwrap().barcode, "BC001");
    }

    // ---- ADR-0012 items 208 and 219: --cartridge and the first barcode ----

    /// Item 208: `--cartridge` names a cartridge by its barcode or its chip
    /// serial; naming it by serial is not a superseded request.
    #[test]
    fn cartridge_flag_takes_the_chip_serial_as_well_as_the_barcode() {
        let conn = db::open_memory().unwrap();
        register(&conn, "A001L6", "LTO-6", Some("SER-Q"), "available");
        // A drive that reports no serial: the flag alone names the row.
        let by_serial = lookup_cartridge(&conn, None, Some("SER-Q")).unwrap();
        assert_eq!(by_serial.row.unwrap().barcode, "A001L6");
        let by_barcode = lookup_cartridge(&conn, None, Some("A001L6")).unwrap();
        assert_eq!(by_barcode.row.unwrap().barcode, "A001L6");
        // The chip and the flag naming the same row, the flag by serial.
        let both = lookup_cartridge(&conn, Some("SER-Q"), Some("SER-Q")).unwrap();
        assert_eq!(both.row.unwrap().barcode, "A001L6");
        assert!(
            both.superseded_request.is_none(),
            "the serial names the row"
        );
    }

    fn row_named(conn: &Connection, barcode: &str) -> CartridgeRow {
        select_cartridge(conn, "barcode", barcode).unwrap().unwrap()
    }

    /// Item 219: a cartridge being registered takes the volume's label, and
    /// `--barcode` wins over it.
    #[test]
    fn a_cartridge_being_registered_takes_the_label_or_the_barcode_flag() {
        let conn = db::open_memory().unwrap();
        let first = plan_first_barcode(&conn, "L6-0001", None, None, Some("SER-N"), None)
            .unwrap()
            .expect("a cartridge being registered takes a barcode");
        assert_eq!(first.barcode, "L6-0001");
        assert!(!first.from_flag);
        let first = plan_first_barcode(
            &conn,
            "L6-0001",
            Some(" STICKER-7 "),
            None,
            Some("SER-N"),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(first.barcode, "STICKER-7", "--barcode wins over the label");
        assert!(first.from_flag);
        let err = plan_first_barcode(&conn, "L6-0001", Some("  "), None, Some("SER-N"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--barcode is empty"), "{err}");
    }

    /// Item 219: 1.8.1's placeholder (its chip serial as its barcode) takes
    /// the label at the next init; a barcode of its own is kept.
    #[test]
    fn a_placeholder_takes_the_label_and_a_barcode_of_its_own_is_kept() {
        let conn = db::open_memory().unwrap();
        register(&conn, "SER-P", "LTO-6", Some("SER-P"), "available");
        let placeholder = row_named(&conn, "SER-P");
        assert!(wears_placeholder(&placeholder));
        let first = plan_first_barcode(
            &conn,
            "L6-0002",
            None,
            None,
            Some("SER-P"),
            Some(&placeholder),
        )
        .unwrap();
        assert_eq!(first.map(|f| f.barcode).as_deref(), Some("L6-0002"));

        register(&conn, "A001L6", "LTO-6", Some("SER-A"), "available");
        let own = row_named(&conn, "A001L6");
        assert!(!wears_placeholder(&own));
        assert_eq!(
            plan_first_barcode(&conn, "L6-0003", None, None, Some("SER-A"), Some(&own)).unwrap(),
            None,
            "a cartridge with a barcode of its own keeps it"
        );
        // The same barcode given again is no disagreement.
        assert_eq!(
            plan_first_barcode(
                &conn,
                "L6-0003",
                Some("A001L6"),
                None,
                Some("SER-A"),
                Some(&own)
            )
            .unwrap(),
            None
        );
        // A hand-registered row whose chip has not spoken has no placeholder:
        // its barcode was typed, and the serial it learns now does not
        // change it.
        register(&conn, "HAND-1", "LTO-6", None, "available");
        let hand = row_named(&conn, "HAND-1");
        assert_eq!(
            plan_first_barcode(&conn, "L6-0004", None, None, Some("SER-H"), Some(&hand)).unwrap(),
            None
        );
    }

    /// Item 219: `--barcode` against a cartridge's own barcode is refused,
    /// naming it and `cartridge relabel`; with `--cartridge` too, naming
    /// both flags.
    #[test]
    fn a_barcode_flag_disagreeing_with_a_cartridges_own_is_refused() {
        let conn = db::open_memory().unwrap();
        register(&conn, "A001L6", "LTO-6", Some("SER-A"), "available");
        let own = row_named(&conn, "A001L6");
        let err = plan_first_barcode(
            &conn,
            "L6-0003",
            Some("B2"),
            None,
            Some("SER-A"),
            Some(&own),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("already wears that barcode")
                && err.contains("tapectl cartridge relabel A001L6 B2"),
            "{err}"
        );
        let err = plan_first_barcode(
            &conn,
            "L6-0003",
            Some("B2"),
            Some("A001L6"),
            Some("SER-A"),
            Some(&own),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("--cartridge A001L6 and --barcode B2 disagree"),
            "{err}"
        );
        // No chip serial: the barcode is the identity this contact records,
        // so a different --barcode is refused there too.
        let err = plan_first_barcode(
            &conn,
            "L6-0003",
            Some("B2"),
            Some("A001L6"),
            None,
            Some(&own),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("disagree"), "{err}");
        assert_eq!(
            plan_first_barcode(&conn, "L6-0003", None, Some("A001L6"), None, Some(&own)).unwrap(),
            None,
            "with no chip serial nothing is relabelled"
        );
        // `--cartridge <serial>` with `--barcode` on a placeholder agrees:
        // the flag gives the placeholder its sticker.
        register(&conn, "SER-P", "LTO-6", Some("SER-P"), "available");
        let placeholder = row_named(&conn, "SER-P");
        let first = plan_first_barcode(
            &conn,
            "L6-0005",
            Some("B5"),
            Some("SER-P"),
            Some("SER-P"),
            Some(&placeholder),
        )
        .unwrap();
        assert_eq!(first.map(|f| f.barcode).as_deref(), Some("B5"));
    }

    /// Item 219: the barcode a cartridge would take being another
    /// cartridge's is refused by name, never a duplicate row or a UNIQUE
    /// failure; a row never loaded may be this cartridge (`--cartridge`).
    #[test]
    fn a_first_barcode_another_cartridge_wears_is_refused() {
        let conn = db::open_memory().unwrap();
        register(&conn, "L6-0004", "LTO-6", None, "available");
        let err = plan_first_barcode(&conn, "L6-0004", None, None, Some("SER-X"), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("its volume's label \"L6-0004\"") && err.contains("--cartridge L6-0004"),
            "{err}"
        );
        register(&conn, "B9", "LTO-6", Some("SER-B9"), "available");
        let err = plan_first_barcode(&conn, "L6-0009", Some("B9"), None, Some("SER-X"), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--barcode B9") && err.contains("SER-B9") && err.contains("different"),
            "{err}"
        );
    }

    /// Item 219: the relabel is recorded as `cartridge relabel` records one.
    #[test]
    fn the_first_barcode_is_recorded_as_a_relabel() {
        let conn = db::open_memory().unwrap();
        register(&conn, "SER-P", "LTO-6", Some("SER-P"), "available");
        let id = row_named(&conn, "SER-P").id;
        let first = FirstBarcode {
            barcode: "L6-0002".into(),
            from_flag: false,
        };
        give_first_barcode(&conn, id, "SER-P", &first).unwrap();
        assert_eq!(
            row_named(&conn, "L6-0002").serial_number.as_deref(),
            Some("SER-P")
        );
        let (action, field, old, new): (String, String, String, String) = conn
            .query_row(
                "SELECT action, field, old_value, new_value FROM events
                 WHERE entity_type = 'cartridge' AND entity_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (action.as_str(), field.as_str(), old.as_str(), new.as_str()),
            ("renamed", "barcode", "SER-P", "L6-0002")
        );
    }

    // ---- ADR-0011: the one status-based refusal binding has -------------

    /// A medium the operator declared permanently unfit cannot be bound.
    /// The message must name the way back, because there is exactly one.
    #[test]
    fn a_retired_permanent_cartridge_is_refused() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "retired_permanent");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let err = refuse_retired(found.row.as_ref().unwrap())
            .expect_err("a retired_permanent cartridge must never be written again");
        let msg = err.to_string();
        assert!(msg.contains("retired_permanent"), "got: {msg}");
        assert!(
            msg.contains("unretire"),
            "the refusal must name the way back; got: {msg}"
        );
    }

    /// The refusal takes no `force` parameter AT ALL — it is structurally
    /// un-overridable, like `session.rs`'s `AlreadySealed`. This test
    /// exists so that adding one later fails to compile here first.
    #[test]
    fn every_other_status_still_binds_silently() {
        // ADR-0010: binding relitigates nothing. `in_use` (a live volume),
        // `pending_erase` (awaiting an erase) and `available` are all
        // ordinary reuse, and File 0 already made the decision.
        for status in ["available", "in_use", "pending_erase"] {
            let conn = db::open_memory().unwrap();
            register(&conn, "BC001", "LTO-6", Some("SER-1"), status);
            let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
            refuse_retired(found.row.as_ref().unwrap())
                .unwrap_or_else(|e| panic!("status {status:?} must bind silently: {e}"));
        }
    }

    #[test]
    fn an_unknown_serial_with_no_cartridge_flag_matches_nothing() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-OTHER"), None).unwrap();
        assert!(found.row.is_none());
        assert!(found.superseded_request.is_none());
    }

    #[test]
    fn cartridge_flag_naming_an_unregistered_barcode_is_an_error() {
        let conn = db::open_memory().unwrap();
        let err = lookup_cartridge(&conn, None, Some("NOPE"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"NOPE\" is not registered"), "{err}");
    }

    /// The serial was read off the medium; the barcode was typed by a human.
    /// A superseded `--cartridge` is not among the refusals ADR-0010 and
    /// ADR-0012 introduce, so this is reported, not refused. (ADR-0010's
    /// original text called the row-vs-medium GENERATION disagreement "the
    /// only new refusal"; its 2026-09-14 and 2026-09-16 corrections retract
    /// that — see [`lookup_cartridge`]'s own doc comment for the current
    /// count.)
    #[test]
    fn a_serial_match_supersedes_an_explicit_cartridge_flag_without_erroring() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        register(&conn, "BC002", "LTO-6", None, "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), Some("BC002")).unwrap();
        assert_eq!(found.row.unwrap().barcode, "BC001");
        assert_eq!(found.superseded_request.as_deref(), Some("BC002"));
    }

    /// `--cartridge B` where B already carries a DIFFERENT medium serial is
    /// a different physical cartridge. Binding anyway would strand the
    /// volume — the first `volume write` re-reads the serial and refuses —
    /// and re-pointing B's row at this medium would rewrite one cartridge's
    /// identity as another's.
    #[test]
    fn cartridge_flag_naming_a_row_with_a_different_serial_is_an_error() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let err = lookup_cartridge(&conn, Some("SER-2"), Some("BC001"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("registered with medium serial SER-1"), "{err}");
        assert!(err.contains("the drive holds SER-2"), "{err}");
    }

    /// ...but re-naming the SAME cartridge is fine, and so is naming one
    /// that has never been in a drive.
    #[test]
    fn cartridge_flag_naming_a_matching_or_serial_less_row_is_accepted() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        register(&conn, "BC002", "LTO-6", None, "available");
        assert_eq!(
            lookup_cartridge(&conn, Some("SER-1"), Some("BC001"))
                .unwrap()
                .row
                .unwrap()
                .barcode,
            "BC001"
        );
        assert_eq!(
            lookup_cartridge(&conn, Some("SER-9"), Some("BC002"))
                .unwrap()
                .row
                .unwrap()
                .barcode,
            "BC002"
        );
    }

    // ---- ADR-0012 amendment, 2026-09-16: operator_serial (issue #197) ----

    /// The whole point of pre-registration: a cartridge registered with
    /// `cartridge register --serial` (operator_serial only, no
    /// --cartridge on the command line) must still match when the medium is
    /// first loaded, with NO `--cartridge` given.
    #[test]
    fn a_pre_registered_cartridge_matches_on_first_load_with_no_cartridge_flag() {
        let conn = db::open_memory().unwrap();
        register_claimed(&conn, "BC001", "LTO-6", "SER-1");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        assert_eq!(found.row.unwrap().barcode, "BC001");
    }

    /// Once `serial_number` is set, `operator_serial` is never consulted
    /// again: a lookup by the CHIP-CONFIRMED value still finds the row, but
    /// a lookup by the (now-irrelevant) OPERATOR-claimed value finds
    /// nothing, because the fallback query excludes any row whose
    /// `serial_number` is no longer NULL.
    #[test]
    fn once_chip_confirmed_the_operator_claim_is_never_consulted_again() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges
                (barcode, media_type, nominal_capacity, serial_number, operator_serial, status)
             VALUES ('BC001', 'LTO-6', 2500000000000, 'SER-CHIP', 'SER-CLAIMED', 'available')",
            [],
        )
        .unwrap();

        assert_eq!(
            lookup_cartridge(&conn, Some("SER-CHIP"), None)
                .unwrap()
                .row
                .unwrap()
                .barcode,
            "BC001",
            "the chip-confirmed serial must still match"
        );
        assert!(
            lookup_cartridge(&conn, Some("SER-CLAIMED"), None)
                .unwrap()
                .row
                .is_none(),
            "a differing operator claim must not affect lookup once the chip has spoken"
        );
    }

    /// Ordering (ADR-0012 amendment, 2026-09-16; issue #197): an explicit
    /// `--cartridge` outranks the `operator_serial` fallback. A human-typed
    /// claim that happens to match the loaded medium must NEVER silently
    /// beat an operator's EXPLICIT instruction on this very command line —
    /// the fallback exists only to stand in for a MISSING `--cartridge`,
    /// never to override one that was given.
    #[test]
    fn an_explicit_cartridge_flag_outranks_the_operator_serial_fallback() {
        let conn = db::open_memory().unwrap();
        // BC001's claim matches the loaded medium...
        register_claimed(&conn, "BC001", "LTO-6", "SER-1");
        // ...but the operator explicitly named BC002, which has no claim at
        // all and no serial recorded either.
        register(&conn, "BC002", "LTO-6", None, "available");

        let found = lookup_cartridge(&conn, Some("SER-1"), Some("BC002")).unwrap();
        assert_eq!(
            found.row.unwrap().barcode,
            "BC002",
            "an explicit --cartridge must win over an operator_serial match on a \
             DIFFERENT row"
        );
    }

    /// A MAM read that CONTRADICTS a named row's claim is refused, naming
    /// both values and the correction command — the same shape
    /// `media_detect::resolve_media` uses for a contradicted generation.
    #[test]
    fn cartridge_flag_naming_a_row_whose_operator_claim_disagrees_is_an_error() {
        let conn = db::open_memory().unwrap();
        register_claimed(&conn, "BC001", "LTO-6", "SER-CLAIMED");
        let err = lookup_cartridge(&conn, Some("SER-ACTUAL"), Some("BC001"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("asserts operator-claimed serial SER-CLAIMED"),
            "{err}"
        );
        assert!(
            err.contains("the loaded medium reports SER-ACTUAL"),
            "{err}"
        );
        assert!(
            err.contains("cartridge edit BC001 --serial SER-ACTUAL"),
            "must name the correction command: {err}"
        );
    }

    /// ...but a MAM read that CONFIRMS the claim is accepted silently, same
    /// as any other serial-less-row match.
    #[test]
    fn cartridge_flag_naming_a_row_whose_operator_claim_agrees_is_accepted() {
        let conn = db::open_memory().unwrap();
        register_claimed(&conn, "BC001", "LTO-6", "SER-1");
        let found = lookup_cartridge(&conn, Some("SER-1"), Some("BC001")).unwrap();
        assert_eq!(found.row.unwrap().barcode, "BC001");
    }

    /// Two operators can mistype the same wrong serial for two different
    /// cartridges (migration 016's header) — `operator_serial` carries no
    /// UNIQUE index, so both rows exist. When the medium is finally loaded
    /// with no `--cartridge` given, tapectl cannot silently guess which one
    /// it is; it refuses and names both, pointing at `--cartridge`.
    #[test]
    fn two_rows_claiming_the_same_serial_are_refused_as_ambiguous() {
        let conn = db::open_memory().unwrap();
        register_claimed(&conn, "BC001", "LTO-6", "SER-1");
        register_claimed(&conn, "BC002", "LTO-6", "SER-1");
        let err = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("BC001"), "{err}");
        assert!(err.contains("BC002"), "{err}");
        assert!(err.contains("--cartridge"), "{err}");
    }

    // ---- record_medium_serial: the confirm/contradict gate on the OTHER
    // two writers (corroborate_contact's learn branch, catalog rebuild) that
    // never go through lookup_cartridge at all (issue #197) -------------

    #[test]
    fn record_medium_serial_confirms_a_matching_operator_claim() {
        let conn = db::open_memory().unwrap();
        register_claimed(&conn, "BC001", "LTO-6", "SER-1");
        let id: i64 = conn
            .query_row(
                "SELECT id FROM cartridges WHERE barcode = 'BC001'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        record_medium_serial(&conn, id, "BC001", "SER-1").unwrap();

        let (serial_number, operator_serial) = row_serial_columns(&conn, "BC001");
        assert_eq!(serial_number.as_deref(), Some("SER-1"));
        assert_eq!(
            operator_serial.as_deref(),
            Some("SER-1"),
            "the assertion stands as the historical record of what was claimed"
        );
    }

    #[test]
    fn record_medium_serial_refuses_a_contradicting_operator_claim() {
        let conn = db::open_memory().unwrap();
        register_claimed(&conn, "BC001", "LTO-6", "SER-CLAIMED");
        let id: i64 = conn
            .query_row(
                "SELECT id FROM cartridges WHERE barcode = 'BC001'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        let err = record_medium_serial(&conn, id, "BC001", "SER-ACTUAL")
            .unwrap_err()
            .to_string();
        assert!(err.contains("SER-CLAIMED"), "{err}");
        assert!(err.contains("SER-ACTUAL"), "{err}");
        assert!(
            err.contains("cartridge edit BC001 --serial SER-ACTUAL"),
            "{err}"
        );

        // Refused BEFORE the write: neither column may have moved.
        let (serial_number, operator_serial) = row_serial_columns(&conn, "BC001");
        assert_eq!(serial_number, None);
        assert_eq!(operator_serial.as_deref(), Some("SER-CLAIMED"));
    }

    // ---- bind_cartridge --------------------------------------------------

    #[test]
    fn binding_an_available_cartridge_marks_it_in_use_and_opens_a_mount() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let cart_id = found.row.as_ref().unwrap().id;
        let vol = new_volume(&conn, "L6-0001");

        let out = bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();

        assert_eq!(out.cartridge_id, Some(cart_id));
        assert_eq!(out.barcode.as_deref(), Some("BC001"));
        assert!(!out.auto_registered);
        assert!(out.displaced.is_empty());
        assert_eq!(cartridge_status(&conn, cart_id), "in_use");
        assert_eq!(open_mounts(&conn, cart_id), vec![vol]);
    }

    /// ADR-0011 promises a cartridge's place and its volumes' places "cannot
    /// disagree", reasoning about `cartridge move` and `volume move` as the
    /// only writers of the pair. Binding is the third writer, and it was
    /// silently not one: a volume written to a cartridge already on the
    /// offsite shelf was recorded nowhere, so `catalog locate` had no answer
    /// for the one tape whose place the catalog knew.
    #[test]
    fn a_bound_volume_inherits_its_cartridge_location() {
        let conn = db::open_memory().unwrap();
        conn.execute("INSERT INTO locations (name) VALUES ('bank')", [])
            .unwrap();
        let loc: i64 = conn
            .query_row("SELECT id FROM locations WHERE name = 'bank'", [], |r| {
                r.get(0)
            })
            .unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let cart_id = found.row.as_ref().unwrap().id;
        conn.execute(
            "UPDATE cartridges SET location_id = ?1 WHERE id = ?2",
            rusqlite::params![loc, cart_id],
        )
        .unwrap();
        let vol = new_volume(&conn, "L6-0001");

        bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();

        let vol_loc: Option<i64> = conn
            .query_row(
                "SELECT location_id FROM volumes WHERE id = ?1",
                rusqlite::params![vol],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            vol_loc,
            Some(loc),
            "a volume bound to a located cartridge must inherit its location"
        );
        let movements: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM volume_movements WHERE volume_id = ?1 AND to_location = ?2",
                rusqlite::params![vol, loc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            movements, 1,
            "the inherited place must leave a movement row"
        );
    }

    /// A cartridge with no location leaves the volume's location alone —
    /// inheriting NULL over NULL must not manufacture a movement row.
    #[test]
    fn binding_an_unlocated_cartridge_records_no_movement() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let vol = new_volume(&conn, "L6-0001");
        bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        let movements: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM volume_movements WHERE volume_id = ?1",
                rusqlite::params![vol],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(movements, 0);
    }

    // ---- ADR-0012: init must be able to name the cartridge --------------

    /// The `(None, None)` input — no medium serial, no `--cartridge` — is the
    /// one case `volume init` refuses (ADR-0012). Everything else passes
    /// through untouched, including the barcode-only case that IS the
    /// operator naming the cartridge.
    #[test]
    fn init_refuses_only_when_nothing_can_name_the_cartridge() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let row = lookup_cartridge(&conn, Some("SER-1"), None).unwrap().row;

        // A chip serial names it.
        require_named_cartridge(Some("SER-1"), None).unwrap();
        // A `--cartridge` that matched a registered row names it.
        require_named_cartridge(None, row.as_ref()).unwrap();
        // Both is fine too.
        require_named_cartridge(Some("SER-1"), row.as_ref()).unwrap();

        let err = require_named_cartridge(None, None)
            .expect_err("nothing can name the loaded cartridge; init must refuse")
            .to_string();
        assert!(
            err.contains("--cartridge"),
            "the refusal must name the flag; got: {err}"
        );
        assert!(
            err.contains("no medium serial"),
            "the refusal must say why; got: {err}"
        );
        // `--force` is named only to say it does not exist here, exactly as
        // `refuse_retired` does — never offered as a way past.
        assert!(
            err.contains("no --force for this"),
            "the refusal must close the --force door explicitly; got: {err}"
        );
    }

    // ---- #155: the serial-less displacement that has no witness ----------

    /// Bind `label` to `barcode` with the serial `serial`, then force the
    /// resulting volume to `status`. Produces the open `cartridge_volumes`
    /// mount that [`refuse_unwitnessed_displacement`] is asked about, built
    /// through the real binding path rather than by hand-inserting the join
    /// row — a fabricated mount would not prove the refusal sees what
    /// `bind_cartridge` actually writes.
    fn bind_then_set_status(
        conn: &Connection,
        barcode: &str,
        serial: Option<&str>,
        label: &str,
        status: &str,
    ) -> i64 {
        let found = lookup_cartridge(conn, serial, Some(barcode)).unwrap();
        let vol = new_volume(conn, label);
        bind_cartridge(
            conn,
            vol,
            found.row.as_ref(),
            serial,
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET status = ?1 WHERE id = ?2",
            params![status, vol],
        )
        .unwrap();
        vol
    }

    /// The #155 defect itself. An operator whose drive reports no medium
    /// serial loads blank BC003 and types `--cartridge BC002`, one digit
    /// wrong. BC002 is the sealed tape on the shelf holding the only copy of
    /// a unit. File 0 on the loaded tape is blank, so the contact check
    /// consents — but it consented for the tape in the DRIVE, and nothing
    /// proves that is BC002.
    ///
    /// ADR-0012 refuses this: "a blank tape plus `--cartridge B`, where B is
    /// bound to a live volume, is either B erased or a different tape wearing
    /// B's sticker, and tapectl cannot tell which."
    #[test]
    fn a_serial_less_cartridge_flag_will_not_displace_a_live_volume() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        bind_then_set_status(&conn, "BC002", None, "L6-SEALED", "sealed");

        let found = lookup_cartridge(&conn, None, Some("BC002")).unwrap();
        let err = refuse_unwitnessed_displacement(&conn, None, found.row.as_ref())
            .expect_err("no serial witnesses this displacement; init must refuse")
            .to_string();

        assert!(
            err.contains("no medium serial"),
            "the refusal must say why it cannot tell; got: {err}"
        );
        assert!(
            err.contains("BC002") && err.contains("L6-SEALED"),
            "the refusal must name the cartridge AND the volume at stake; got: {err}"
        );
        assert!(
            err.contains("wearing"),
            "the refusal must name the ambiguity — a different tape wearing that \
             sticker; got: {err}"
        );
        assert!(
            err.contains("tapectl volume retire L6-SEALED")
                && err.contains("tapectl cartridge mark-erased BC002"),
            "the refusal must name both ways past, ready to paste; got: {err}"
        );
        // `--force` is named only to close the door, exactly as
        // `refuse_retired` and `require_named_cartridge` do.
        assert!(
            err.contains("no --force for this"),
            "the refusal must close the --force door explicitly; got: {err}"
        );

        // #536: the mark-erased remedy carries the flag it needs from the
        // cartridge's status, and in that state it works as printed, while
        // the bare spelling is refused unattended.
        let status: String = conn
            .query_row(
                "SELECT status FROM cartridges WHERE barcode = 'BC002'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(status, "pending_erase");
        assert!(
            err.contains("tapectl cartridge mark-erased BC002 --force\n"),
            "{err}"
        );
        assert!(
            crate::cli::cartridge::cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC002",
                false,
                crate::cli::Globals::default()
            )
            .is_err(),
            "unattended, the bare spelling is refused"
        );
        crate::cli::cartridge::cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "BC002",
            true,
            crate::cli::Globals::default(),
        )
        .expect("the remedy as printed");
        let volume: String = conn
            .query_row(
                "SELECT status FROM volumes WHERE label = 'L6-SEALED'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(volume, "erased");
    }

    /// #468: the refusal's remedy offered only `volume retire` and `cartridge
    /// mark-erased`, which the absolute zero floor refuses when the volume is
    /// a unit's only copy, and never offered the other half of its own
    /// dichotomy (the wrong cartridge is loaded). It now names both halves,
    /// and where a live volume holds a last copy it says so and what has to
    /// exist before the two commands run.
    #[test]
    fn the_unwitnessed_displacement_remedy_names_both_halves_and_the_zero_floor() {
        use crate::cli::remedy_commands;
        use crate::destructive::refuse_last_eligible_copy;
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        let sealed = bind_then_set_status(&conn, "BC002", None, "L6-SEALED", "sealed");
        // `photos` v1 is carried by L6-SEALED alone.
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'photos', 1, 'mtime_size', 1, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (1, 1, 'full', 'current', '/srv/photos')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size)
             VALUES (1, 'staged', 524288)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (1, 1, ?1, 'completed')",
            params![sealed],
        )
        .unwrap();
        let refusal = |serial: Option<&str>| {
            let found = lookup_cartridge(&conn, serial, Some("BC002")).unwrap();
            refuse_unwitnessed_displacement(&conn, serial, found.row.as_ref())
                .expect_err("no serial witnesses this displacement")
                .to_string()
        };
        let fill = [("<BARCODE>", "BC009"), ("<GEN>", "LTO-6")];

        // A drive that reads no serial: the other tape is named by barcode.
        let err = refusal(None);
        assert!(
            err.contains("load the cartridge you meant") && err.contains("really is \"BC002\""),
            "both halves of the ambiguity get a remedy: {err}"
        );
        remedy_commands::assert_names_parsing_commands(
            &err,
            &fill,
            &[
                "tapectl cartridge register --barcode BC009 --generation LTO-6",
                "tapectl volume retire L6-SEALED",
                "tapectl cartridge mark-erased BC002 --force",
            ],
        );
        assert!(
            err.contains("\"L6-SEALED\" holds the only copy of unit \"photos\" v1"),
            "the unit the two commands would be refused for is named: {err}"
        );

        // The claim is true in that state: both commands stop at the floor,
        // and the refusal names the copy-out steps the message points at.
        let impacts = retire_impacts(&conn, sealed).unwrap();
        let floor =
            refuse_last_eligible_copy(&conn, "retire volume \"L6-SEALED\"", "L6-SEALED", &impacts)
                .expect_err("the only copy cannot be retired")
                .to_string();
        assert!(
            floor.contains("tapectl volume read-slices photos --from L6-SEALED"),
            "{floor}"
        );

        // A drive that reads a serial the row lacks: the other tape is
        // registered from its own serial, no `--cartridge`.
        let err = refusal(Some("SER-9"));
        assert!(
            err.contains("without `--cartridge`") && !err.contains("cartridge register"),
            "{err}"
        );

        // Positive control: once another cartridge holds the copy, the floor
        // is gone and so is the sentence about it.
        let copy = new_volume(&conn, "L6-COPY");
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
            params![copy],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (1, 1, ?1, 'completed')",
            params![copy],
        )
        .unwrap();
        let impacts = retire_impacts(&conn, sealed).unwrap();
        refuse_last_eligible_copy(&conn, "retire volume \"L6-SEALED\"", "L6-SEALED", &impacts)
            .expect("with a copy elsewhere the retire is allowed");
        let err = refusal(None);
        assert!(!err.contains("only copy"), "{err}");
        remedy_commands::assert_names_parsing_commands(
            &err,
            &fill,
            &["tapectl volume retire L6-SEALED"],
        );
    }

    /// The other half of "matched by MAM serial" (ADR-0010's Correction
    /// 2026-09-14): a match needs a serial on BOTH sides, and here the DRIVE
    /// has one but the named ROW does not. The serial proves the tape in the
    /// drive is *some* cartridge; it proves nothing about BC002, which has
    /// nothing recorded to have matched.
    ///
    /// Strictly worse than the serial-less case above, which is why the
    /// condition covers both: binding would ALSO record SER-9 onto BC002
    /// permanently (`bind_cartridge` writes a serial onto a row that lacks
    /// one), so the real BC002 could never be bound again — data loss with a
    /// dead end attached.
    ///
    /// The non-displacing version of this exact input stays legal and is
    /// covered by `a_hand_registered_cartridge_learns_its_serial_on_first_bind`
    /// below: ADR-0012's "a bound row that has no serial yet learns it at that
    /// contact" is about corroboration, not about asserting over a live volume.
    #[test]
    fn a_cartridge_flag_naming_a_serial_less_row_will_not_displace_a_live_volume() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        bind_then_set_status(&conn, "BC002", None, "L6-SEALED", "sealed");

        // The drive DOES read a serial this time; it just matches nothing.
        let found = lookup_cartridge(&conn, Some("SER-9"), Some("BC002")).unwrap();
        assert_eq!(found.row.as_ref().unwrap().barcode, "BC002");
        assert!(
            found.row.as_ref().unwrap().serial_number.is_none(),
            "fixture must give BC002 no recorded serial — that is the whole point"
        );

        let err = refuse_unwitnessed_displacement(&conn, Some("SER-9"), found.row.as_ref())
            .expect_err("a serial the named row cannot match witnesses nothing; init must refuse")
            .to_string();

        assert!(
            err.contains("SER-9") && err.contains("none recorded to compare it against"),
            "the refusal must say the gap is in the catalog, not the drive — an operator \
             watching the drive read a serial needs that; got: {err}"
        );
        assert!(
            err.contains("could never be bound again"),
            "the refusal must name the dead end binding would create; got: {err}"
        );
        assert!(
            err.contains("BC002") && err.contains("L6-SEALED"),
            "the refusal must name the cartridge AND the volume at stake; got: {err}"
        );
        assert!(
            err.contains("tapectl volume retire L6-SEALED")
                && err.contains("tapectl cartridge mark-erased BC002"),
            "the refusal must name both ways past, ready to paste; got: {err}"
        );
        assert!(
            err.contains("no --force for this"),
            "the refusal must close the --force door explicitly; got: {err}"
        );
    }

    /// The deliberate line, pinned so it stays where ADR-0012 put it: an
    /// `initialized` volume holds no bytes, so it is NOT live and must still
    /// displace. Refusing here would block re-initialising a cartridge whose
    /// first init was abandoned — an ordinary workflow precisely on the
    /// serial-less drives this refusal is about. Same reading of "live" as
    /// `free_cartridge_if_last_live`, and the same named predicate.
    ///
    /// Both layers are pinned: the refusal passes, AND the displacement it
    /// declines to block actually happens.
    #[test]
    fn a_serial_less_cartridge_flag_still_displaces_an_initialized_volume() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        // `new_volume` already creates `initialized`; set it explicitly so
        // the fixture's default cannot silently change what this test means.
        let abandoned = bind_then_set_status(&conn, "BC002", None, "L6-ABANDONED", "initialized");

        let found = lookup_cartridge(&conn, None, Some("BC002")).unwrap();
        refuse_unwitnessed_displacement(&conn, None, found.row.as_ref())
            .expect("an initialized volume is not live; re-init must not be blocked");

        let fresh = new_volume(&conn, "L6-RETRY");
        let out = bind_cartridge(
            &conn,
            fresh,
            found.row.as_ref(),
            None,
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        assert_eq!(out.displaced.len(), 1);
        assert_eq!(out.displaced[0].label, "L6-ABANDONED");
        assert_eq!(volume_status(&conn, abandoned), "erased");
        assert_eq!(open_mounts(&conn, found.row.unwrap().id), vec![fresh]);
    }

    /// A mount that is already closed displaces nothing, so there is nothing
    /// to be undecidable about. The refusal asks about OPEN mounts only —
    /// `unmounted_at IS NULL` — exactly like `bind_cartridge`'s own
    /// displacement query.
    #[test]
    fn a_serial_less_cartridge_flag_is_fine_when_the_mount_is_already_closed() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        let vol = bind_then_set_status(&conn, "BC002", None, "L6-SEALED", "sealed");
        let found = lookup_cartridge(&conn, None, Some("BC002")).unwrap();
        let cart_id = found.row.as_ref().unwrap().id;
        conn.execute(
            "UPDATE cartridge_volumes SET unmounted_at = datetime('now') WHERE volume_id = ?1",
            params![vol],
        )
        .unwrap();
        assert!(open_mounts(&conn, cart_id).is_empty());

        refuse_unwitnessed_displacement(&conn, None, found.row.as_ref())
            .expect("a closed mount displaces nothing; there is nothing to refuse");
    }

    /// An `erased` volume's bytes are already gone — the operator has said
    /// so, which is the exact statement the refusal's message asks for. It is
    /// not `in_service`, so re-init proceeds without a second ceremony.
    #[test]
    fn a_serial_less_cartridge_flag_is_fine_over_an_already_erased_volume() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        bind_then_set_status(&conn, "BC002", None, "L6-GONE", "erased");
        let found = lookup_cartridge(&conn, None, Some("BC002")).unwrap();
        refuse_unwitnessed_displacement(&conn, None, found.row.as_ref())
            .expect("an erased volume is not live; re-init must not be blocked");
    }

    /// The restriction is a RESTRICTION, not a replacement, and this is its
    /// precise boundary: a serial on BOTH sides that agree. The medium itself
    /// then proves which cartridge is loaded, the second fact ADR-0010 rests
    /// on is present, and its original reasoning still governs — the
    /// displacement is recorded, never refused. Identical setup to the two
    /// refusal tests above apart from the serials, so what separates them is
    /// exactly the match and nothing else.
    #[test]
    fn a_witnessed_displacement_of_a_live_volume_still_proceeds() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", Some("SER-1"), "available");
        let sealed = bind_then_set_status(&conn, "BC002", Some("SER-1"), "L6-SEALED", "sealed");

        let found = lookup_cartridge(&conn, Some("SER-1"), Some("BC002")).unwrap();
        // What makes this "witnessed" is the RECORDED serial, not just the one
        // the drive read — assert the fixture really provides it, or this test
        // would silently become a third copy of the refusal case.
        assert_eq!(
            found.row.as_ref().unwrap().serial_number.as_deref(),
            Some("SER-1")
        );
        refuse_unwitnessed_displacement(&conn, Some("SER-1"), found.row.as_ref())
            .expect("the serial proves which cartridge this is (ADR-0010); never refuse");

        let fresh = new_volume(&conn, "L6-NEW");
        let out = bind_cartridge(
            &conn,
            fresh,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .expect("a witnessed binding must never refuse (ADR-0010)");
        assert_eq!(out.displaced.len(), 1);
        assert_eq!(out.displaced[0].label, "L6-SEALED");
        assert_eq!(volume_status(&conn, sealed), "erased");
        assert_eq!(open_mounts(&conn, found.row.unwrap().id), vec![fresh]);
    }

    /// ADR-0010: no medium serial (some virtual drives expose none) means no
    /// binding, and that must be a clean unbound write rather than an error.
    ///
    /// **This is now the `bind_late` path specifically.** ADR-0012 made
    /// `volume_init` refuse `(None, None)` before it ever reaches here
    /// ([`require_named_cartridge`], drilled just above), but `bind_late` —
    /// which has no `--cartridge` to offer — still calls `bind_cartridge`
    /// with this shape, and its silent no-op is what keeps `volume write`
    /// working on volumes initialised before that rule existed. This test is
    /// the only coverage of that input, so it stays.
    #[test]
    fn no_serial_and_no_row_leaves_the_volume_unbound_without_erroring() {
        let conn = db::open_memory().unwrap();
        let vol = new_volume(&conn, "L6-0001");
        let out = bind_cartridge(
            &conn,
            vol,
            None,
            None,
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        assert!(out.cartridge_id.is_none());
        assert!(out.barcode.is_none());
        assert!(!out.auto_registered);
    }

    /// Migration 014 / ADR-0012: the binding records which identity it was
    /// established under, and the rule is exactly "did the chip say so".
    /// `volume write` reads this back to fill File 0's
    /// `[media].cartridge_identity_source`, so getting it wrong here seals a
    /// provenance claim the catalog does not support.
    #[test]
    fn the_binding_records_whether_the_chip_or_the_operator_named_the_cartridge() {
        // A MAM serial was read: the chip identified this cartridge.
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let vol = new_volume(&conn, "L6-0001");
        bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        assert_eq!(binding_identity_source(&conn, vol).as_deref(), Some("mam"));

        // No serial was readable, so the operator named the cartridge with
        // `--cartridge BC002`. The identity on tape will be that barcode.
        let conn = db::open_memory().unwrap();
        register(&conn, "BC002", "LTO-6", None, "available");
        let found = lookup_cartridge(&conn, None, Some("BC002")).unwrap();
        let vol = new_volume(&conn, "L6-0002");
        bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            None,
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        assert_eq!(
            binding_identity_source(&conn, vol).as_deref(),
            Some("operator")
        );
    }

    #[test]
    fn an_unmatched_serial_auto_registers_a_cartridge_whose_barcode_is_that_serial() {
        let conn = db::open_memory().unwrap();
        let vol = new_volume(&conn, "L6-0001");
        let mam = MamInfo {
            manufacturer: Some("HP".into()),
            length_meters: Some(846),
            ..MamInfo::default()
        };
        let out = bind_cartridge(
            &conn,
            vol,
            None,
            Some("E01001L8_1775794348"),
            Generation::Lto8,
            &mam,
        )
        .unwrap();

        assert!(out.auto_registered);
        assert_eq!(out.barcode.as_deref(), Some("E01001L8_1775794348"));
        let (barcode, media_type, cap, manuf, len, serial, status): (
            String,
            String,
            i64,
            Option<String>,
            Option<i64>,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT barcode, media_type, nominal_capacity, manufacturer,
                        tape_length_meters, serial_number, status
                 FROM cartridges WHERE id = ?1",
                params![out.cartridge_id.unwrap()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(barcode, "E01001L8_1775794348");
        assert_eq!(serial.as_deref(), Some("E01001L8_1775794348"));
        assert_eq!(media_type, "LTO-8");
        assert_eq!(cap, 12_000_000_000_000);
        assert_eq!(manuf.as_deref(), Some("HP"));
        assert_eq!(len, Some(846));
        assert_eq!(status, "in_use");
    }

    #[test]
    fn auto_register_records_the_generation_tables_capacity_not_a_drive_override() {
        // ADR-0010 decision 3's precedence ladder puts a drive
        // `capacity_override` ABOVE the cartridge row — "the drive lies, as
        // mhvtl does" — precisely so `resolve_capacity` can hand `volume
        // init` a fiction for THAT VOLUME. That resolved figure never
        // reaches `bind_cartridge` at all (its dead `capacity_bytes`
        // parameter was removed, issue #202): auto-registering a brand-new
        // cartridge row must not copy a drive's resolved/overridden figure
        // into `nominal_capacity` — the row describes the plastic, and the
        // next init on a drive with no override at all must not read the
        // first drive's lie back as an operator declaration (issue #183).
        // `override_bytes` below stands in for that never-passed resolved
        // figure purely as a comparison value.
        let conn = db::open_memory().unwrap();
        let vol = new_volume(&conn, "L8-0001");
        let mam = MamInfo {
            manufacturer: Some("HP".into()),
            length_meters: Some(846),
            ..MamInfo::default()
        };
        let override_bytes: i64 = 2_400_000_000; // mhvtl's 2400 MB fiction
        let out = bind_cartridge(
            &conn,
            vol,
            None,
            Some("E01001L8_1775794348"),
            Generation::Lto8,
            &mam,
        )
        .unwrap();

        let cap: i64 = conn
            .query_row(
                "SELECT nominal_capacity FROM cartridges WHERE id = ?1",
                params![out.cartridge_id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            cap,
            Generation::Lto8.native_capacity_bytes() as i64,
            "the new cartridge row must record the generation table's native \
             capacity for the detected medium, never the drive's resolved \
             (possibly overridden) figure"
        );
        assert_ne!(
            cap, override_bytes,
            "a drive capacity_override must not leak onto the cartridge row"
        );
    }

    #[test]
    fn binding_never_touches_the_volumes_own_resolved_capacity() {
        // The other half of issue #183's acceptance: the fix above must not
        // stop the override reaching the VOLUME. `volumes.capacity_bytes` is
        // written by `volume_INIT` -- not `volume_write`, as this comment
        // said until 2026-09-17 (issue #216). ADR-0010 decision 3 is explicit
        // that capacity is decided ONCE at init and every later gate reads the
        // stored row, so naming the wrong command here pointed a reader at a
        // path that does not write this column. The assertion itself was
        // always right: binding leaves that column alone, whatever it
        // auto-registers onto the cartridge row.
        let conn = db::open_memory().unwrap();
        let override_bytes: i64 = 2_400_000_000; // mhvtl's 2400 MB fiction
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L8-0001', 'lto', 'lto0', 'LTO-8', ?1, 'initialized')",
            params![override_bytes],
        )
        .unwrap();
        let vol = conn.last_insert_rowid();

        bind_cartridge(
            &conn,
            vol,
            None,
            Some("E01001L8_1775794348"),
            Generation::Lto8,
            &MamInfo::default(),
        )
        .unwrap();

        let vol_cap: i64 = conn
            .query_row(
                "SELECT capacity_bytes FROM volumes WHERE id = ?1",
                params![vol],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            vol_cap, override_bytes,
            "the override must still determine the volume's own capacity_bytes \
             (ADR-0010 decision 3) — only what auto-registration persists onto \
             the cartridge row changes for issue #183"
        );
    }

    #[test]
    fn a_hand_registered_cartridge_learns_its_serial_on_first_bind() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", None, "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), Some("BC001")).unwrap();
        let vol = new_volume(&conn, "L6-0001");
        let out = bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        assert!(out.serial_recorded);
        let serial: Option<String> = conn
            .query_row(
                "SELECT serial_number FROM cartridges WHERE barcode = 'BC001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serial.as_deref(), Some("SER-1"));
    }

    // ---- MAM load count recording (issue #184) ----------------------------
    //
    // `total_load_count` was SELECTed by `cartridge list`/`info` and written
    // by nothing: every cartridge showed "Loads: 0" forever, a wrong number
    // presented as a fact about wear. The MAM load count is already read at
    // both contacts `bind_cartridge` serves (`volume init` and `volume
    // write`'s late binding, both of which pass `&MamInfo` in), so the fix
    // lives entirely inside `bind_cartridge`: no new MAM read.

    #[test]
    fn bind_cartridge_records_the_mam_load_count_on_an_existing_row() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let cart_id = found.row.as_ref().unwrap().id;
        let vol = new_volume(&conn, "L6-0001");
        let mam = MamInfo {
            load_count: Some(7),
            ..MamInfo::default()
        };

        bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &mam,
        )
        .unwrap();

        let loads: Option<i64> = conn
            .query_row(
                "SELECT total_load_count FROM cartridges WHERE id = ?1",
                params![cart_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            loads,
            Some(7),
            "a MAM-reported load count must be recorded onto the bound cartridge row"
        );
    }

    #[test]
    fn bind_cartridge_leaves_an_unreadable_load_count_null_on_auto_register() {
        let conn = db::open_memory().unwrap();
        let vol = new_volume(&conn, "L6-0001");

        let out = bind_cartridge(
            &conn,
            vol,
            None,
            Some("E01001L8_1775794348"),
            Generation::Lto8,
            &MamInfo::default(), // no load_count -- this drive/read did not report one
        )
        .unwrap();

        let loads: Option<i64> = conn
            .query_row(
                "SELECT total_load_count FROM cartridges WHERE id = ?1",
                params![out.cartridge_id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            loads, None,
            "a newly auto-registered cartridge with no readable MAM load count must stay \
             NULL (unknown), never fall back to the schema's DEFAULT 0"
        );
    }

    /// It is a monotone counter the drive itself maintains -- `bind_cartridge`
    /// must SET the latest observed value, never accumulate across contacts.
    #[test]
    fn bind_cartridge_writes_the_observed_load_count_not_an_increment() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let cart_id = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap()
            .row
            .unwrap()
            .id;

        let vol1 = new_volume(&conn, "L6-0001");
        let row1 = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        bind_cartridge(
            &conn,
            vol1,
            row1.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo {
                load_count: Some(3),
                ..MamInfo::default()
            },
        )
        .unwrap();

        // A later contact (e.g. re-initialising the same cartridge for a new
        // volume, ADR-0010's displacement) sees the drive's counter having
        // advanced.
        let vol2 = new_volume(&conn, "L6-0002");
        let row2 = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        bind_cartridge(
            &conn,
            vol2,
            row2.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo {
                load_count: Some(5),
                ..MamInfo::default()
            },
        )
        .unwrap();

        let loads: Option<i64> = conn
            .query_row(
                "SELECT total_load_count FROM cartridges WHERE id = ?1",
                params![cart_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            loads,
            Some(5),
            "the column must be SET to the drive's latest observed count, never incremented \
             (3 + 5 must never appear)"
        );
    }

    /// A contact whose MAM read has no load count (e.g. a drive that does not
    /// expose the attribute) must not erase a value a PRIOR contact already
    /// established -- "unknown" is for never-observed, not for
    /// observed-then-forgotten.
    #[test]
    fn bind_cartridge_preserves_a_known_load_count_when_a_later_contact_reports_none() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let cart_id = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap()
            .row
            .unwrap()
            .id;

        let vol1 = new_volume(&conn, "L6-0001");
        let row1 = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        bind_cartridge(
            &conn,
            vol1,
            row1.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo {
                load_count: Some(9),
                ..MamInfo::default()
            },
        )
        .unwrap();

        let vol2 = new_volume(&conn, "L6-0002");
        let row2 = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        bind_cartridge(
            &conn,
            vol2,
            row2.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(), // this contact's read reported none
        )
        .unwrap();

        let loads: Option<i64> = conn
            .query_row(
                "SELECT total_load_count FROM cartridges WHERE id = ?1",
                params![cart_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            loads,
            Some(9),
            "a later contact with no readable load count must not erase a previously \
             observed value"
        );
    }

    /// The rule ADR-0010's "Binding adds no second consent gate" paragraph
    /// exists for, and the shape `scripts/mhvtl-verify-gate.sh` depends on:
    /// four volumes initialised on ONE cartridge in a single run, each after
    /// an `mt erase`, WITHOUT `--force`. Every one must succeed, closing the
    /// previous mount and marking the previous volume erased.
    #[test]
    fn re_initialising_a_bound_cartridge_displaces_rather_than_refuses() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let cart_id = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap()
            .row
            .unwrap()
            .id;

        let mut previous: Option<(i64, String)> = None;
        for label in ["MHVTLG", "MHVTLR1", "MHVTLR2", "MHVTLR3"] {
            let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
            let vol = new_volume(&conn, label);
            let out = bind_cartridge(
                &conn,
                vol,
                found.row.as_ref(),
                Some("SER-1"),
                Generation::Lto6,
                &MamInfo::default(),
            )
            .expect("binding must never refuse (ADR-0010)");

            match &previous {
                None => assert!(out.displaced.is_empty()),
                Some((prev_id, prev_label)) => {
                    assert_eq!(out.displaced.len(), 1, "{label} should displace one volume");
                    assert_eq!(&out.displaced[0].label, prev_label);
                    assert_eq!(volume_status(&conn, *prev_id), "erased");
                }
            }
            // Exactly one open mount at all times: the volume just written.
            assert_eq!(open_mounts(&conn, cart_id), vec![vol]);
            previous = Some((vol, label.to_string()));
        }
    }

    /// The lifecycle ADR-0010 makes live for the first time: a cartridge left
    /// `pending_erase` by `compact-finish`, erased in the drive, then reused. No
    /// precondition, no `--force`.
    #[test]
    fn a_pending_erase_cartridge_is_reusable_with_no_override() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "pending_erase");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let cart_id = found.row.as_ref().unwrap().id;
        let vol = new_volume(&conn, "L6-0002");
        bind_cartridge(
            &conn,
            vol,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();
        assert_eq!(cartridge_status(&conn, cart_id), "in_use");
    }

    // ---- #160: the barcode collision auto-register can reach -------------

    /// The reachable defect from #160: an operator hand-registers a
    /// cartridge using the serial printed on its shell as the barcode, with
    /// no `--serial` given (the operator guide used to teach exactly this).
    /// When that tape is loaded, `lookup_cartridge` finds nothing by serial
    /// (the row's `serial_number` is NULL), so `bind_cartridge` reaches its
    /// auto-register arm and would collide on the `barcode` UNIQUE
    /// constraint. This must be refused BY NAME, naming both the medium
    /// serial and the conflicting barcode, and must not adopt the existing
    /// row (that would rewrite its identity on a guess) or write anything.
    #[test]
    fn auto_register_refuses_a_barcode_collision_with_no_serial_match() {
        let conn = db::open_memory().unwrap();
        register(&conn, "E01001L8_1775794348", "LTO-8", None, "available");
        let vol = new_volume(&conn, "L6-0001");
        let mam = MamInfo {
            manufacturer: Some("HP".into()),
            ..MamInfo::default()
        };

        // No row matched by serial -- `lookup_cartridge` would have found
        // nothing, exactly like a fresh tape.
        let err = match bind_cartridge(
            &conn,
            vol,
            None,
            Some("E01001L8_1775794348"),
            Generation::Lto8,
            &mam,
        ) {
            Ok(_) => panic!("a barcode collision must be refused, not silently bound"),
            Err(e) => e.to_string(),
        };

        assert!(
            err.contains("E01001L8_1775794348"),
            "must name the colliding serial/barcode: {err}"
        );
        assert!(err.contains("relabel"), "must point at the remedy: {err}");

        let cartridge_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cartridges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            cartridge_count, 1,
            "the refusal must not have written a second row"
        );
        let event_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            event_count, 0,
            "the refusal is read-only and must log nothing (the test's `register` \
             helper writes straight SQL, unlike the CLI, so there is no prior event)"
        );
    }

    /// #160 defect bullet 1 claimed `serial_number` could be written more
    /// than once. The coordinator's verification found two independent
    /// guards already prevent it: `lookup_cartridge` refuses a `--cartridge`
    /// naming a row with a DIFFERENT recorded serial
    /// (`cartridge_flag_naming_a_row_with_a_different_serial_is_an_error`,
    /// above), and `bind_cartridge`'s own UPDATE only fires
    /// `if r.serial_number.is_none()` (binding.rs). This pins the SECOND,
    /// deeper guard directly against `bind_cartridge` -- bypassing
    /// `lookup_cartridge`'s refusal on purpose -- so a future change that
    /// reaches `bind_cartridge` by any other path cannot silently start
    /// overwriting a recorded serial. Documents shipped behaviour; fixes
    /// nothing.
    #[test]
    fn bind_cartridge_never_overwrites_an_existing_serial() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let row = lookup_cartridge(&conn, None, Some("BC001"))
            .unwrap()
            .row
            .unwrap();
        let cart_id = row.id;
        let vol = new_volume(&conn, "L6-0001");

        let out = bind_cartridge(
            &conn,
            vol,
            Some(&row),
            Some("SER-2"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();

        assert!(
            !out.serial_recorded,
            "a row that already has a serial must not report one as newly recorded"
        );
        let serial: Option<String> = conn
            .query_row(
                "SELECT serial_number FROM cartridges WHERE id = ?1",
                params![cart_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serial.as_deref(),
            Some("SER-1"),
            "bind_cartridge must never overwrite a recorded serial with a different one"
        );
    }

    /// The displacement warning must be able to name the units that just
    /// lost their last copy — that is the whole reason it is a warning and
    /// not a log line. The count comes from `retire_impacts`, unmodified.
    #[test]
    fn displacement_reports_units_that_lose_their_last_copy() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");

        // A unit whose only completed write is on the volume about to be
        // displaced.
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'photos', 1, 'mtime_size', 1, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (1, 1, 'full', 'current', '/srv/photos')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size)
             VALUES (1, 'staged', 524288)",
            [],
        )
        .unwrap();

        let old = new_volume(&conn, "L6-OLD");
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
            params![old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (1, 1, ?1, 'completed')",
            params![old],
        )
        .unwrap();
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        bind_cartridge(
            &conn,
            old,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();

        let new = new_volume(&conn, "L6-NEW");
        let found = lookup_cartridge(&conn, Some("SER-1"), None).unwrap();
        let out = bind_cartridge(
            &conn,
            new,
            found.row.as_ref(),
            Some("SER-1"),
            Generation::Lto6,
            &MamInfo::default(),
        )
        .unwrap();

        assert_eq!(out.displaced.len(), 1);
        let impacts = &out.displaced[0].impacts;
        assert_eq!(impacts.len(), 1);
        assert_eq!(impacts[0].unit_name, "photos");
        assert_eq!(
            impacts[0].other_copies, 0,
            "photos has no other copy — the warning must be able to say so"
        );
    }

    // ---- issue #165 item 2: mount_and_record is bind_cartridge's tail ----

    /// `bind_cartridge` is now a thin composition of
    /// `resolve_or_register_cartridge` + `mount_and_record`, calling the
    /// latter with `displaced_by = "volume init"` unconditionally. This
    /// drills `mount_and_record` DIRECTLY with that same literal and proves
    /// the event text it writes is byte-identical to what `bind_cartridge`
    /// itself has always produced — the refactor's whole promise: `volume
    /// init`'s (and `bind_late`'s) behaviour did not move by one byte.
    #[test]
    fn mount_and_record_with_volume_init_reproduces_bind_cartridges_own_event_text() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let cart_id = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap()
            .row
            .unwrap()
            .id;
        let displaced_vol = new_volume(&conn, "L6-DISPLACED");
        // Open a mount on BC001 the same way `bind_cartridge` would, so the
        // displacement path below has something real to displace.
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
             VALUES (?1, ?2, 'mam')",
            params![cart_id, displaced_vol],
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
            params![displaced_vol],
        )
        .unwrap();

        let new_vol = new_volume(&conn, "L6-NEW");
        mount_and_record(
            &conn,
            new_vol,
            cart_id,
            "BC001",
            "in_use",
            Some("SER-1"),
            &MamInfo::default(),
            "volume init",
            true,
        )
        .unwrap();

        let detail: String = conn
            .query_row(
                "SELECT details FROM events WHERE entity_type = 'cartridge' \
                 AND action = 'displaced' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            detail,
            "volume \"L6-DISPLACED\" was displaced by `volume init` writing a new volume \
             to this cartridge (ADR-0010); its bytes are gone from the medium",
            "mount_and_record's event text for `displaced_by = \"volume init\"` must be \
             byte-identical to what bind_cartridge always wrote"
        );
        assert_eq!(volume_status(&conn, displaced_vol), "erased");
        assert_eq!(open_mounts(&conn, cart_id), vec![new_vol]);
    }

    // ---- issue #162: a re-bind to a DIFFERENT cartridge refuses loudly ---

    /// `cartridge_volumes` carries `UNIQUE(volume_id)`, and ADR-0012's
    /// closing sentence rules "a binding is permanent once its mount is
    /// closed." Today's `INSERT OR IGNORE` silently drops a second mount for
    /// the same volume naming a different cartridge — the catalog keeps the
    /// FIRST binding, but the caller still gets `Ok` back and reports the
    /// SECOND cartridge as if the write went there. This test is written
    /// BEFORE the fix and must fail against current code: the second call
    /// below returns `Ok`, not `Err`.
    #[test]
    fn a_rebind_to_a_different_cartridge_is_refused_naming_both() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        register(&conn, "BC002", "LTO-6", Some("SER-2"), "available");
        let cart_a = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap()
            .row
            .unwrap()
            .id;
        let cart_b = lookup_cartridge(&conn, Some("SER-2"), None)
            .unwrap()
            .row
            .unwrap()
            .id;
        let vol = new_volume(&conn, "L6-0001");

        // First bind: succeeds, leaves the mount open (never closed).
        mount_and_record(
            &conn,
            vol,
            cart_a,
            "BC001",
            "available",
            Some("SER-1"),
            &MamInfo::default(),
            "volume init",
            true,
        )
        .unwrap();

        // Second bind, same volume, a DIFFERENT cartridge, mount still open.
        // (`BindOutcome` has no `Debug`, so match rather than `expect_err`.)
        let result = mount_and_record(
            &conn,
            vol,
            cart_b,
            "BC002",
            "available",
            Some("SER-2"),
            &MamInfo::default(),
            "volume init",
            true,
        );
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "a re-bind to a different cartridge while the first mount is open must refuse"
            ),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("BC001"),
            "must name the existing cartridge: {msg}"
        );
        assert!(
            msg.contains("BC002"),
            "must name the requested cartridge: {msg}"
        );
        assert!(
            msg.contains("permanent once its mount is closed"),
            "must cite ADR-0012's closing ruling: {msg}"
        );
        // And the catalog must still show exactly the FIRST binding, since
        // the refused call must not touch it.
        assert_eq!(open_mounts(&conn, cart_a), vec![vol]);
        assert!(open_mounts(&conn, cart_b).is_empty());
    }

    /// The benign twin of the test above: re-asserting the SAME cartridge
    /// must still succeed (every caller below relies on this for an
    /// idempotent re-run) and must leave exactly one open mount row — not a
    /// second one, which `UNIQUE(volume_id)` would refuse anyway.
    #[test]
    fn a_rebind_to_the_same_cartridge_succeeds_and_stays_one_row() {
        let conn = db::open_memory().unwrap();
        register(&conn, "BC001", "LTO-6", Some("SER-1"), "available");
        let cart_a = lookup_cartridge(&conn, Some("SER-1"), None)
            .unwrap()
            .row
            .unwrap()
            .id;
        let vol = new_volume(&conn, "L6-0001");

        mount_and_record(
            &conn,
            vol,
            cart_a,
            "BC001",
            "available",
            Some("SER-1"),
            &MamInfo::default(),
            "volume init",
            true,
        )
        .unwrap();

        mount_and_record(
            &conn,
            vol,
            cart_a,
            "BC001",
            "in_use",
            Some("SER-1"),
            &MamInfo::default(),
            "volume init",
            true,
        )
        .unwrap();

        assert_eq!(open_mounts(&conn, cart_a), vec![vol]);
        let row_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cartridge_volumes WHERE volume_id = ?1",
                params![vol],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            row_count, 1,
            "a same-cartridge re-bind must not add a second row"
        );
    }

    /// ── ADR-0012 corroboration, one test per branch (issue #193) ────────
    ///
    /// These drill [`corroborate_contact`] itself. The per-call-site tests
    /// live with their call sites and prove only that the contact CALLS
    /// this — "a contact that skips corroboration is the defect returning".
    mod corroboration {
        use super::*;
        use crate::volume::format::IdThunkMedia;

        /// A volume bound to one cartridge, with `serial` recorded on the
        /// row (or not) and `source` on the binding.
        fn bound(
            barcode: &str,
            serial: Option<&str>,
            source: Option<&str>,
        ) -> (Connection, i64, i64) {
            let conn = db::open_memory().unwrap();
            register(&conn, barcode, "LTO-6", serial, "in_use");
            let cart_id = conn.last_insert_rowid();
            let vol_id = new_volume(&conn, "L6-0001");
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
                 VALUES (?1, ?2, ?3)",
                params![cart_id, vol_id, source],
            )
            .unwrap();
            (conn, vol_id, cart_id)
        }

        fn claim(conn: &Connection, vol_id: i64) -> CatalogClaim {
            claim_for_volume(conn, vol_id, "L6-0001").unwrap()
        }

        fn row_serial(conn: &Connection, cart_id: i64) -> Option<String> {
            conn.query_row(
                "SELECT serial_number FROM cartridges WHERE id = ?1",
                params![cart_id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// File 0 attesting `serial` with the given identity source.
        fn file0(label: &str, serial: &str, source: Option<&str>) -> File0Facts {
            File0Facts {
                label: Some(label.to_string()),
                uuid: None,
                media: Some(IdThunkMedia {
                    cartridge_serial: serial.to_string(),
                    cartridge_identity_source: source.map(str::to_string),
                    cartridge_manufacturer: None,
                    tape_length_meters: None,
                }),
                unreadable: None,
                other_layout: None,
                seal_marker: None,
            }
        }

        // ── Branch 1: both sides have a serial ──

        #[test]
        fn serials_that_agree_proceed() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            let c = claim(&conn, vol);
            let out = corroborate_contact(
                &conn,
                Some(&c),
                &MediumFacts::from_serial(Some("SER-1".into())),
                None,
            )
            .unwrap();
            assert_eq!(out, Corroboration::Agreed);
        }

        #[test]
        fn serials_that_differ_are_refused_naming_both() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            let c = claim(&conn, vol);
            let err = corroborate_contact(
                &conn,
                Some(&c),
                &MediumFacts::from_serial(Some("SER-2".into())),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong cartridge"), "{err}");
            assert!(
                err.contains("SER-1"),
                "must name what the catalog claims: {err}"
            );
            assert!(
                err.contains("SER-2"),
                "must name what the drive holds: {err}"
            );
            assert!(err.contains("BC001"), "must name the cartridge: {err}");
        }

        // ── Branch 2: the row learns a serial, ONCE ──

        /// File 0 naming this volume by its label and uuid: what lets a
        /// read contact teach a row its serial (ADR-0012 item 365, Q8).
        fn this_volumes_file0(conn: &Connection, vol: i64) -> File0Facts {
            conn.execute(
                "UPDATE volumes SET uuid = COALESCE(uuid, 'uuid-L6-0001') WHERE id = ?1",
                params![vol],
            )
            .unwrap();
            File0Facts {
                label: Some("L6-0001".into()),
                uuid: Some("uuid-L6-0001".into()),
                ..File0Facts::default()
            }
        }

        #[test]
        fn a_row_with_no_serial_learns_it_once() {
            let (conn, vol, cart) = bound("BC001", None, Some("operator"));
            let file0 = this_volumes_file0(&conn, vol);
            let out = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::new(Some("SER-1".into()), file0),
                None,
            )
            .unwrap();
            assert_eq!(
                out,
                Corroboration::SerialLearned {
                    barcode: "BC001".into(),
                    serial: "SER-1".into()
                }
            );
            assert_eq!(row_serial(&conn, cart).as_deref(), Some("SER-1"));

            // NULL -> value happened; value -> value must not. A second
            // contact with the SAME serial is a plain agreement, and the
            // row is not rewritten (nothing to rewrite it to).
            let out2 = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(Some("SER-1".into())),
                None,
            )
            .unwrap();
            assert_eq!(out2, Corroboration::Agreed, "learning must happen once");
            assert_eq!(row_serial(&conn, cart).as_deref(), Some("SER-1"));

            // And a second contact with a DIFFERENT serial is now branch 1:
            // refused, never a silent value -> value rewrite.
            let err = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(Some("SER-9".into())),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong cartridge"), "{err}");
            assert_eq!(
                row_serial(&conn, cart).as_deref(),
                Some("SER-1"),
                "a refused contact must not have rewritten the serial"
            );
        }

        /// ADR-0012 item 365 (Q8, review 15 G3-1): a serial-less row learns
        /// the chip's serial only from a contact that showed it is this
        /// volume's cartridge: File 0 naming its label AND uuid, or a write
        /// past its refusals ([`MediumFacts::proven`]). A bare chip read (the
        /// write paths' pre-check), a blank or unreadable File 0, or a File 0
        /// naming the label with another uuid teaches nothing.
        #[test]
        fn a_row_learns_its_serial_only_where_the_contact_proved_the_cartridge() {
            let (conn, vol, cart) = bound("BC001", None, Some("operator"));
            let matching = this_volumes_file0(&conn, vol);
            for (what, medium) in [
                (
                    "a bare chip read",
                    MediumFacts::from_serial(Some("SER-9".into())),
                ),
                (
                    "a blank or unreadable File 0",
                    MediumFacts::new(Some("SER-9".into()), File0Facts::default()),
                ),
                (
                    "the label alone",
                    MediumFacts::new(
                        Some("SER-9".into()),
                        File0Facts {
                            uuid: None,
                            ..matching.clone()
                        },
                    ),
                ),
            ] {
                let out =
                    corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None).unwrap();
                assert_eq!(out, Corroboration::Agreed, "{what}");
                assert_eq!(row_serial(&conn, cart), None, "{what}: nothing learnt");
            }
            let out = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::proven(Some("SER-1".into())),
                None,
            )
            .unwrap();
            assert!(
                matches!(out, Corroboration::SerialLearned { .. }),
                "{out:?}"
            );
            assert_eq!(row_serial(&conn, cart).as_deref(), Some("SER-1"));
        }

        /// ADR-0012 amendment, 2026-09-16 (issue #197). This is the case the
        /// advisor caught: `record_medium_serial`'s own contradiction check
        /// runs INSIDE the best-effort block below, which deliberately
        /// swallows write failures to a warning. A contradicted OPERATOR
        /// claim is not a write failure, so it must be refused HERE, before
        /// that block ever runs — never swallowed to `Agreed` with a log
        /// line nobody watching `volume write`/`resume`/`verify`/`restore`
        /// would see.
        #[test]
        fn a_contradicted_operator_claim_is_refused_at_contact_not_swallowed() {
            let conn = db::open_memory().unwrap();
            register_claimed(&conn, "BC001", "LTO-6", "SER-CLAIMED");
            let cart_id: i64 = conn
                .query_row(
                    "SELECT id FROM cartridges WHERE barcode = 'BC001'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let vol_id = new_volume(&conn, "L6-0001");
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
                 VALUES (?1, ?2, 'operator')",
                params![cart_id, vol_id],
            )
            .unwrap();

            let err = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol_id)),
                &MediumFacts::from_serial(Some("SER-ACTUAL".into())),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("SER-CLAIMED"), "{err}");
            assert!(err.contains("SER-ACTUAL"), "{err}");
            assert!(
                err.contains("cartridge edit BC001 --serial SER-ACTUAL"),
                "{err}"
            );

            // Refused before either column could move.
            let (serial_number, operator_serial) = row_serial_columns(&conn, "BC001");
            assert_eq!(serial_number, None);
            assert_eq!(operator_serial.as_deref(), Some("SER-CLAIMED"));
        }

        /// `bind_cartridge` writes `identity_source = 'mam'` exactly when
        /// it had a serial to record (migration 014), so `'mam'` beside a
        /// NULL `serial_number` is a row that HAD a chip serial and lost it
        /// — an inconsistent catalog, which
        /// `volume::write::resolve_cartridge_identity` refuses by name.
        ///
        /// Learning here would repair it from THIS contact's MAM read and
        /// make that guard unreachable, sealing File 0 with a serial taken
        /// from whichever drive wrote the tape — the source #192 rejected.
        #[test]
        fn a_mam_binding_that_lost_its_serial_is_not_repaired_from_the_drive() {
            let (conn, vol, cart) = bound("BC001", None, Some("mam"));
            let out = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(Some("SER-1".into())),
                None,
            )
            .unwrap();
            assert_eq!(out, Corroboration::Agreed, "an absence, not a repair");
            assert!(
                row_serial(&conn, cart).is_none(),
                "the write path's inconsistent-catalog refusal must stay reachable"
            );
        }

        // ── Branch 3: another row already holds that serial ──

        #[test]
        fn a_serial_another_row_already_holds_is_refused() {
            let (conn, vol, cart) = bound("BC001", None, Some("operator"));
            register(&conn, "BC002", "LTO-6", Some("SER-1"), "in_use");
            let err = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(Some("SER-1".into())),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("BC002"),
                "must name the cartridge it really is: {err}"
            );
            assert!(
                err.contains("BC001"),
                "must name the one it was expected to be: {err}"
            );
            assert!(err.contains("SER-1"), "{err}");
            assert!(
                row_serial(&conn, cart).is_none(),
                "a refused contact must learn nothing"
            );
        }

        // ── Branch 4: the medium reports no serial ──

        #[test]
        fn no_medium_serial_with_a_cartridge_naming_the_bound_row_proceeds() {
            let (conn, vol, _) = bound("BC001", None, Some("operator"));
            let out = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(None),
                Some("BC001"),
            )
            .unwrap();
            assert_eq!(out, Corroboration::Agreed);
        }

        #[test]
        fn no_medium_serial_with_a_cartridge_naming_another_row_is_refused() {
            let (conn, vol, _) = bound("BC001", None, Some("operator"));
            let err = corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(None),
                Some("BC002"),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("BC002"), "{err}");
            assert!(err.contains("BC001"), "{err}");
        }

        // ── The branch most likely to be got wrong ──

        /// ADR-0012: "A File 0 whose identity source is `operator` is
        /// corroborated through the catalog binding, not by comparing its
        /// recorded barcode to the row's — the row may since have been
        /// relabelled." `cartridge relabel` (issue #160) is legitimate, so a
        /// File 0 recording the OLD sticker must still corroborate.
        #[test]
        fn an_operator_file0_corroborates_through_the_binding_after_a_relabel() {
            let (conn, vol, cart) = bound("OLD-STICKER", None, Some("operator"));
            conn.execute(
                "UPDATE cartridges SET barcode = 'NEW-STICKER' WHERE id = ?1",
                params![cart],
            )
            .unwrap();

            // File 0 still records the barcode it was sealed with.
            let medium = MediumFacts::new(None, file0("L6-0001", "OLD-STICKER", Some("operator")));
            let out = corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None).unwrap();
            assert_eq!(
                out,
                Corroboration::Agreed,
                "a relabelled cartridge must still corroborate: File 0 names the volume, \
                 the volume's binding names the cartridge"
            );
        }

        /// The same rule stated from the other side: an `operator` File 0 is
        /// never string-matched against anything, so even a barcode that
        /// matches NOTHING in the catalog is not a contradiction.
        #[test]
        fn an_operator_file0_barcode_is_never_string_matched() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            let medium = MediumFacts::new(
                Some("SER-1".into()),
                file0("L6-0001", "SOME-OTHER-STICKER", Some("operator")),
            );
            corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None)
                .expect("an operator-sourced barcode is corroborated through the binding");
        }

        /// A `mam` File 0 IS a chip serial, and contradicts a drive that
        /// reports a different one.
        #[test]
        fn a_mam_file0_contradicting_the_drive_is_refused() {
            let (conn, vol, _) = bound("BC001", None, None);
            let medium =
                MediumFacts::new(Some("SER-2".into()), file0("L6-0001", "SER-1", Some("mam")));
            let err = corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("SER-1"), "{err}");
            assert!(err.contains("SER-2"), "{err}");
        }

        /// `volume-format-v3.md` §1.1: an absent `cartridge_identity_source`
        /// means UNKNOWN and must never be read as `"mam"`. Every tape
        /// written before #192 omits it, and defaulting would make all of
        /// them falsely attest a chip-verified serial — and here, refuse.
        #[test]
        fn a_file0_with_no_identity_source_is_unknown_not_mam() {
            let (conn, vol, _) = bound("BC001", None, None);
            let medium = MediumFacts::new(Some("SER-2".into()), file0("L6-0001", "SER-1", None));
            corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None)
                .expect("an unknown identity source contributes nothing, and proceeds");
        }

        // ── Absence is not contradiction ──

        /// The DR path: a tape whose volume row does not exist at all. This
        /// is `catalog rebuild` on a rebuilt machine, and it must proceed.
        #[test]
        fn no_catalog_claim_at_all_proceeds() {
            let conn = db::open_memory().unwrap();
            let medium = MediumFacts::new(
                Some("SER-1".into()),
                file0("SOME-TAPE", "SER-9", Some("mam")),
            );
            let out = corroborate_contact(&conn, None, &medium, Some("BC-ANY")).unwrap();
            assert_eq!(out, Corroboration::Agreed);
        }

        /// A check that cannot see cannot refuse — the rule
        /// `check_loaded_cartridge` introduced, preserved. Virtual drives
        /// that expose no medium serial keep working unchanged.
        #[test]
        fn an_unreadable_medium_serial_is_silent_rather_than_a_refusal() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            corroborate_contact(
                &conn,
                Some(&claim(&conn, vol)),
                &MediumFacts::from_serial(None),
                None,
            )
            .unwrap();
        }

        #[test]
        fn an_unbound_volume_is_silent() {
            let conn = db::open_memory().unwrap();
            let vol = new_volume(&conn, "L6-0001");
            let c = claim_for_volume(&conn, vol, "L6-0001").unwrap();
            assert!(c.bound.is_none());
            corroborate_contact(
                &conn,
                Some(&c),
                &MediumFacts::from_serial(Some("SER-2".into())),
                None,
            )
            .unwrap();
        }

        #[test]
        fn an_unparseable_file0_is_an_absence() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            let medium = MediumFacts::new(Some("SER-1".into()), File0Facts::default());
            corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None).unwrap();
        }

        // ── File 0 names a different volume (issue #164) ──

        #[test]
        fn a_file0_naming_a_different_volume_is_refused() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            let medium =
                MediumFacts::new(Some("SER-1".into()), file0("L6-0002", "SER-1", Some("mam")));
            let err = corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("wrong tape"), "{err}");
            assert!(
                err.contains("L6-0001"),
                "must name what was asked for: {err}"
            );
            assert!(err.contains("L6-0002"), "must name what was found: {err}");
        }

        /// `layout-session.md`: label AND uuid must match, so a label reused
        /// after a retire reads as a different volume.
        #[test]
        fn a_file0_with_the_same_label_but_a_different_uuid_is_refused() {
            let (conn, vol, _) = bound("BC001", Some("SER-1"), Some("mam"));
            conn.execute(
                "UPDATE volumes SET uuid = 'uuid-catalog' WHERE id = ?1",
                params![vol],
            )
            .unwrap();
            let mut f = file0("L6-0001", "SER-1", Some("mam"));
            f.uuid = Some("uuid-on-tape".into());
            let medium = MediumFacts::new(Some("SER-1".into()), f);
            let err = corroborate_contact(&conn, Some(&claim(&conn, vol)), &medium, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("uuid-catalog"), "{err}");
            assert!(err.contains("uuid-on-tape"), "{err}");
        }

        /// Structural, not asserted at runtime: the refusal takes no `force`
        /// of any kind, like its four siblings. Adding one fails to compile
        /// here first.
        #[test]
        fn corroboration_takes_no_force() {
            let f: fn(
                &Connection,
                Option<&CatalogClaim>,
                &MediumFacts,
                Option<&str>,
            ) -> Result<Corroboration> = corroborate_contact;
            let _ = f;
        }
    }

    // ── render_displacement (issue #235) ────────────────────────────────
    //
    // These pin the EXACT lines `volume init` has always printed. The
    // renderer was extracted from `write.rs::report_binding` so `catalog
    // rebuild` could stop discarding the zero-copy half of it; an
    // extraction that silently reworded the warning would be a regression
    // in the one place that already worked. Expected strings are typed
    // literally here, never derived from the format strings, so a reword
    // cannot pass by changing both sides at once.

    fn impact(name: &str, status: &str, other_copies: i64) -> RetireImpact {
        RetireImpact {
            unit_name: name.to_string(),
            unit_status: status.to_string(),
            other_copies,
            evidence: Vec::new(),
            at_stake: Vec::new(),
        }
    }

    fn now() -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 9, 17)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
    }

    #[test]
    fn a_displacement_warning_reads_exactly_as_volume_init_has_always_printed_it() {
        let d = Displaced {
            label: "L6-0004".to_string(),
            impacts: vec![
                impact("photos", "tape_only", 0),
                impact("archive", "active", 2),
            ],
        };
        assert_eq!(
            render_displacement("A001L6", &d, now()),
            vec![
                "warning: cartridge A001L6 previously held volume \"L6-0004\"; it is now marked \
                 erased because these bytes are being overwritten (ADR-0010)."
                    .to_string(),
                "         *** unit \"photos\" [tape_only] now has ZERO copies ***".to_string(),
                "         unit \"archive\" [active]: 2 other copy/copies remain".to_string(),
            ]
        );
    }

    /// A displacement that costs nothing is one line: no volume on the
    /// cartridge held a completed write, so there is no unit to name.
    #[test]
    fn a_displacement_with_no_impacts_renders_the_header_alone() {
        let d = Displaced {
            label: "L6-0004".to_string(),
            impacts: Vec::new(),
        };
        assert_eq!(render_displacement("A001L6", &d, now()).len(), 1);
    }

    /// The ADR-0004 evidence parenthetical still appends to the
    /// copies-remain line — the half `describe` supplies.
    #[test]
    fn remaining_coverage_evidence_appends_to_the_copies_remain_line() {
        let d = Displaced {
            label: "L6-0004".to_string(),
            impacts: vec![RetireImpact {
                unit_name: "archive".to_string(),
                unit_status: "active".to_string(),
                other_copies: 1,
                evidence: vec![crate::policy::evidence::CoverageEvidence {
                    kind: crate::policy::evidence::EvidenceKind::Tape,
                    volume_label: "L6-0009".to_string(),
                    last_verified: None,
                    deposited_at: None,
                    location: None,
                    least_covered_copies: None,
                }],
                at_stake: Vec::new(),
            }],
        };
        let lines = render_displacement("A001L6", &d, now());
        assert_eq!(lines.len(), 2);
        assert!(
            lines[1]
                .starts_with("         unit \"archive\" [active]: 1 other copy/copies remain ("),
            "{}",
            lines[1]
        );
        assert!(lines[1].ends_with(')'), "{}", lines[1]);
    }

    /// #476: every read contact that reads File 0's facts and then goes on to
    /// read a tape's content takes the claims from that same read
    /// (`File0Facts::readable`). The defect was a reader that parsed File 0
    /// for identity alone, and the next such reader is added the same way: so
    /// a production call of `read_file0_facts` with no `.readable()` on it is
    /// a reader that cannot refuse a tape it does not know how to read. A
    /// call that is not meant to refuse (none today) is listed here BY NAME,
    /// with its reason.
    #[test]
    fn every_production_read_of_file0_facts_asks_for_its_claims() {
        const NOT_REFUSING: &[(&str, &str)] = &[];
        // Every production file's production text (issue #654): every
        // `#[cfg(test)]` module dropped wherever it stands, and the files
        // only `#[cfg(test)]` reaches (`cost_budget.rs` among them) skipped.
        let sources = crate::source_walk::production_sources();
        assert!(
            !sources.iter().any(|(p, _)| p == "volume/cost_budget.rs"),
            "positive control: the test-only cost_budget.rs is skipped"
        );
        let (mut calls, mut unasked) = (0, Vec::new());
        for (path, production) in &sources {
            let path = std::path::Path::new(path);
            for (at, _) in production.match_indices("read_file0_facts(") {
                let line_start = production[..at].rfind('\n').map_or(0, |i| i + 1);
                let line = production[line_start..]
                    .lines()
                    .next()
                    .unwrap()
                    .trim_start();
                if line.starts_with("//") || line.contains("fn read_file0_facts(") {
                    continue;
                }
                calls += 1;
                let tail = &production[at..(at + 80).min(production.len())];
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if !tail.contains(".readable()") && !NOT_REFUSING.iter().any(|(f, _)| *f == name) {
                    unasked.push(format!("{}: {}", path.display(), line));
                }
            }
        }
        // recovery.rs's recovery reads (read-slices, compact-read) share one
        // call since S2 (ADR-0012 item 339): with verify's and restore's,
        // three.
        assert!(
            calls >= 3,
            "positive control: the scan found the restore and write.rs readers ({calls})"
        );
        assert!(
            unasked.is_empty(),
            "a read contact reads File 0's facts but never asks whether this tapectl can read \
             the tape (add `.readable()?`): {unasked:#?}"
        );
    }
}
