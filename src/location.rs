//! The one mover behind `volume move` and `cartridge move` (ADR-0011), and
//! the move a write asks for once its copy stands: moved down from
//! `cli::location` unchanged (ADR-0012 items 343 and 345, candidate 6).

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::events;
use crate::error::{Result, TapectlError};

/// Everything one move touched: the cartridge that physically moved (when
/// there was one) and every volume that went with it.
#[derive(Debug)]
pub struct MoveOutcome {
    pub cartridge: Option<String>,
    pub volumes: Vec<String>,
    /// The cartridge and every volume on it were already at the destination
    /// (ADR-0012 item 220): nothing was changed and no event was written.
    /// The command says it is already there, never "moved".
    pub already_there: bool,
}

/// The single mover behind BOTH `volume move` and `cartridge move`
/// (ADR-0011: "Both write the same two rows, so the cartridge's place and
/// its volumes' places cannot disagree").
///
/// There is deliberately no second implementation. A cartridge is the thing
/// that physically moves and the data goes with it, so whichever noun the
/// operator names, the same rows change: `cartridges.location_id`, and
/// `volumes.location_id` for every volume currently mounted on it. Two
/// writers would let a cartridge sit in `offsite` while its volume claimed
/// `home-rack` — the exact drift ADR-0011 removed the `offsite` STATUS to
/// prevent.
///
/// `volume_movements` gets a row per volume regardless of which command was
/// used, so a volume's movement history does not depend on which noun the
/// operator happened to type.
///
/// `dry_run` (issue #230) is honoured HERE rather than in the two `Move`
/// arms, for the same reason there is only one mover: two dry-run gates
/// would be two chances to disagree. The global `--dry-run` was accepted by
/// both commands and ignored by both — the transaction below ran anyway.
/// The early return sits immediately before that transaction and AFTER the
/// destination lookup and the warehouse refusal, so a dry run still fails
/// on a destination the real run would reject: a dry run that hides a
/// refusal is worse than none, because the operator drops the flag
/// expecting the move to work. `MoveOutcome` is built entirely from the
/// arguments, so the answer a dry run prints is the same one the real run
/// would have returned.
fn move_together(
    conn: &Connection,
    cartridge: Option<(i64, String)>,
    volumes: &[(i64, String)],
    location_name: &str,
    dry_run: bool,
) -> Result<MoveOutcome> {
    // Issue #231 (finding 2): the destination is operator-typed at the CLI
    // and never trimmed, and `locations.name` is a BINARY-collated UNIQUE
    // column (001_initial.sql) that a trailing space defeats. Trim here,
    // once, so every use below (the lookup, the refusal text, and the
    // event's `new_value`) agrees with what `add`/`rename` actually stored.
    let location_name = location_name.trim();
    let (loc_id, loc_kind) = find(conn, location_name)?;

    // Issue #100 (fallout from #73). `volumes.location_id` answers exactly one
    // question — "where do I go to fetch this cartridge" — and the answer can
    // never be an S3 bucket. Recording a physical tape as sitting inside cold
    // cloud storage is an incoherent record, not merely an odd one.
    //
    // A warehouse copy is a DEPOSIT of an already-sealed volume, which is why
    // #73 gave it its own table rather than reusing this column: the two facts
    // are asymmetric (a cartridge has one location; a volume can have many
    // deposits, and a deposit never moves). See the header of
    // 007_warehouse_locations.sql.
    //
    // ADR-0011 adds `cartridges.location_id` as a second column this refusal
    // has to cover, and it covers it for the same reason and more literally:
    // a physical cartridge cannot be inside a bucket.
    //
    // Issue #231 (finding 4): this function is the only production writer of
    // `cartridges.location_id` -- not, as an earlier version of this comment
    // claimed, of "either column". `volumes.location_id` has a second
    // production writer, `volume::binding::mount_and_record`
    // (src/volume/binding.rs), which is a THIRD writer by its own comment's
    // count. The conclusion still holds, for a different reason: binding
    // only ever COPIES a value out of `cartridges.location_id` (never an
    // independent one), so the vetting this refusal does on that column
    // covers whatever binding later propagates. And `locations.kind` is
    // immutable after `add` -- `LocationCommands` has no `edit` or
    // `rename`-the-kind arm -- so a shelf this refusal already passed cannot
    // later turn into a warehouse behind binding's back. That is what lets
    // the one refusal here still close the whole path.
    if loc_kind == "warehouse" {
        let hint = match volumes.first() {
            Some((vol_id, label)) => {
                // Issue #231 (finding 1): the recipe below must be one that
                // runs, so it is offered only when `volume deposit add`
                // would accept the volume; an `active` volume (what `volume
                // init` inserts) or a `retired` one gets a hint that runs.
                // Issue #273: since #242 a quarantined volume still reads
                // `status = 'sealed'`, so the question is the deposit's own
                // gate, asked through the one verdict `run_deposit` reads
                // (`coverage::deposit_verdict`, `coverage::eligible`
                // underneath; review round 1, T12), never a second
                // hand-written status/condition check (#96).
                use crate::policy::coverage::{self, DepositRefusal, VolumeKey};
                let (_, verdict) = coverage::deposit_verdict(conn, VolumeKey::Id(*vol_id))?;
                match verdict {
                    Ok(()) => format!(
                        "To record that a copy of this volume was uploaded to \
                         \"{location_name}\", use:\n    \
                         tapectl volume deposit add {label} --to {location_name}"
                    ),
                    Err(refusal @ DepositRefusal::Untrusted { .. }) => format!(
                        "{reason}, so a warehouse deposit must never be recorded for it. \
                         Move the cartridge to a shelf location instead \
                         (`tapectl location list` shows the shelves).",
                        reason = refusal.reason(label)
                    ),
                    Err(refusal @ DepositRefusal::NotSealed { .. }) => {
                        // Not merely unrunnable for `retired` -- wrong: the
                        // volume's bytes are condemned, so a warehouse copy
                        // of them must never be recorded, sealed or not.
                        // Moving the physical cartridge to another SHELF
                        // remains fine (ADR-0011 licenses exactly that);
                        // only the warehouse destination is refused, so that
                        // is the step named here, and `location list` always
                        // runs.
                        let condemned = match &refusal {
                            DepositRefusal::NotSealed { status } if status == "retired" => {
                                " -- and because it is retired, its bytes are \
                                  condemned, so a warehouse deposit must never be \
                                  recorded for it even after that"
                            }
                            _ => "",
                        };
                        format!(
                            "{reason}, so no deposit can be recorded for it{condemned}. \
                             Move the cartridge to a shelf location instead \
                             (`tapectl location list` shows the shelves).",
                            reason = refusal.reason(label)
                        )
                    }
                }
            }
            None => format!(
                "A warehouse only ever receives RECORDED deposits of sealed volumes \
                 (`tapectl volume deposit add <LABEL> --to {location_name}`)."
            ),
        };
        return Err(TapectlError::Other(format!(
            "\"{location_name}\" is a warehouse location, and a physical cartridge cannot \
             be moved into one — `location_id` records where to go to FETCH the \
             tape. {hint}"
        )));
    }

    // ADR-0012 item 220: a move to where the cartridge and every volume on it
    // already are changes nothing, so it writes nothing — no movement row, no
    // event — and says so. A volume whose place disagrees with its
    // cartridge's is not already there: the move puts them together.
    let at_destination = |table: &str, id: i64| -> Result<bool> {
        let here: Option<i64> = conn.query_row(
            &format!("SELECT location_id FROM {table} WHERE id = ?1"),
            params![id],
            |row| row.get(0),
        )?;
        Ok(here == Some(loc_id))
    };
    let mut already_there = match &cartridge {
        Some((cart_id, _)) => at_destination("cartridges", *cart_id)?,
        None => true,
    };
    for (vol_id, _) in volumes {
        already_there = already_there && at_destination("volumes", *vol_id)?;
    }

    // Issue #230: everything above this line is a lookup or a refusal, so a
    // dry run has already surfaced every reason this move could fail. From
    // here down it is all writes.
    if dry_run || already_there {
        return Ok(MoveOutcome {
            cartridge: cartridge.map(|(_, barcode)| barcode),
            volumes: volumes.iter().map(|(_, label)| label.clone()).collect(),
            already_there,
        });
    }

    // One transaction: a cartridge recorded in a new place while its volumes
    // still claim the old one is precisely the disagreement ADR-0011 exists to
    // make impossible, and a half-applied move would create it.
    let tx = crate::db::busy::immediate_tx(conn)?;

    if let Some((cart_id, barcode)) = &cartridge {
        let old_loc: Option<i64> = tx.query_row(
            "SELECT location_id FROM cartridges WHERE id = ?1",
            params![cart_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE cartridges SET location_id = ?1 WHERE id = ?2",
            params![loc_id, cart_id],
        )?;
        let old_loc_name = resolve_location_name(&tx, old_loc)?;
        events::log_field_change(
            &tx,
            "cartridge",
            *cart_id,
            barcode,
            "moved",
            "location",
            old_loc_name.as_deref(),
            location_name,
            None,
        )?;
    }

    for (vol_id, label) in volumes {
        let old_loc: Option<i64> = tx.query_row(
            "SELECT location_id FROM volumes WHERE id = ?1",
            params![vol_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO volume_movements (volume_id, from_location, to_location)
             VALUES (?1, ?2, ?3)",
            params![vol_id, old_loc, loc_id],
        )?;
        tx.execute(
            "UPDATE volumes SET location_id = ?1 WHERE id = ?2",
            params![loc_id, vol_id],
        )?;
        let old_loc_name = resolve_location_name(&tx, old_loc)?;
        events::log_field_change(
            &tx,
            "volume",
            *vol_id,
            label,
            "moved",
            "location",
            old_loc_name.as_deref(),
            location_name,
            None,
        )?;
    }

    tx.commit()?;

    Ok(MoveOutcome {
        cartridge: cartridge.map(|(_, barcode)| barcode),
        volumes: volumes.iter().map(|(_, label)| label.clone()).collect(),
        already_there: false,
    })
}

/// Resolves a location id to its current name, for logging into an audit
/// event's `old_value`/`new_value` (ADR-0012's consequences bullet: "Move
/// events carry location *names* on both sides, never an id on one and a
/// name on the other").
///
/// `.optional()` makes this tolerant of a stale id whose row is gone: a
/// move must never fail because history points at a location that no
/// longer exists. When the id is present but the name cannot be resolved,
/// this returns `None` rather than falling back to the id itself — the
/// ruling is that an id must never appear in these fields, not even as a
/// fallback.
///
/// Takes `&Connection` so it can be called with `&tx` (a `Transaction`
/// derefs to `Connection`) — callers must resolve the name from inside the
/// same transaction the move runs in (ADR-0011's one-transaction property:
/// a cartridge recorded in a new place while its volumes still claim the
/// old one is exactly the disagreement it exists to prevent), never on a
/// separate `conn`.
fn resolve_location_name(conn: &Connection, location_id: Option<i64>) -> Result<Option<String>> {
    let Some(id) = location_id else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT name FROM locations WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?)
}

/// The parenthesised tail of every "location ... not found" refusal: the
/// registered names, or how to add the first one. The one spelling (round 8
/// U2/A3); each caller adds its own prefix and suffix.
/// A location by the name the operator typed: `(id, kind)`. The one lookup
/// every command that names a location makes (review 15 #39, X4-6): the name
/// is trimmed, as `location add` and `rename` store it (#231); only "no row"
/// is "not found" (T8), and any other error is the catalog's, busy included
/// (busy rule 4); the refusal lists the known locations, and a failing list
/// is the catalog's error too (item 358 Q91). A caller adds its own tail.
pub(crate) fn find(conn: &Connection, name: &str) -> Result<(i64, String)> {
    let name = name.trim();
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, kind FROM locations WHERE name = ?1",
            params![name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match found {
        Some(found) => Ok(found),
        None => {
            let known = known_location_names(conn)?;
            let list = known_locations_hint(&known);
            Err(TapectlError::Other(format!(
                "location \"{name}\" not found ({list})"
            )))
        }
    }
}

pub(crate) fn known_locations_hint(known: &[String]) -> String {
    if known.is_empty() {
        "no locations are defined yet — add one with `tapectl location add <NAME>`".to_string()
    } else {
        format!("known locations: {}", known.join(", "))
    }
}

pub(crate) fn known_location_names(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM locations ORDER BY name")?;
    let names = stmt
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(names)
}

/// Every volume currently mounted on `cartridge_id`, in label order.
fn mounted_volumes(conn: &Connection, cartridge_id: i64) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT v.id, v.label FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
         ORDER BY v.label",
    )?;
    let rows = stmt
        .query_map(params![cartridge_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Move a volume to a location (used by `volume move`).
///
/// ADR-0011: the name and meaning are unchanged, and now it also moves the
/// cartridge the volume is bound to — plus any OTHER volume on that same
/// cartridge, because they are all one piece of plastic and it is the
/// plastic that travels. A volume with no binding (a warehouse deposit, an
/// export, a tape written before ADR-0010 taught `volume init` to bind)
/// moves alone, exactly as before.
pub fn move_volume(
    conn: &Connection,
    volume_label: &str,
    location_name: &str,
    dry_run: bool,
) -> Result<MoveOutcome> {
    let vol_id: i64 = crate::db::queries::volume_id(conn, volume_label)?
        .ok_or_else(|| TapectlError::VolumeNotFound(volume_label.to_string()))?;

    let bound: Option<(i64, String)> = conn
        .query_row(
            "SELECT c.id, c.barcode FROM cartridge_volumes cv
             JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
            params![vol_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    match bound {
        Some((cart_id, barcode)) => {
            // Every volume on that cartridge, not just this one: they share
            // the medium, so they share the shelf.
            let volumes = mounted_volumes(conn, cart_id)?;
            move_together(
                conn,
                Some((cart_id, barcode)),
                &volumes,
                location_name,
                dry_run,
            )
        }
        None => move_together(
            conn,
            None,
            &[(vol_id, volume_label.to_string())],
            location_name,
            dry_run,
        ),
    }
}

/// Move a cartridge to a location (used by `cartridge move`).
///
/// ADR-0011: `offsite` left `cartridges.status` because it was never a
/// status — it is a place, and this is the writer for it. The cartridge is
/// the thing that physically moves; every volume on it goes along.
pub fn move_cartridge(
    conn: &Connection,
    barcode: &str,
    location_name: &str,
    dry_run: bool,
) -> Result<MoveOutcome> {
    let cart_id: i64 = conn
        .query_row(
            "SELECT id FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| TapectlError::Other(format!("cartridge \"{barcode}\" not found")))?;

    let volumes = mounted_volumes(conn, cart_id)?;
    move_together(
        conn,
        Some((cart_id, barcode.to_string())),
        &volumes,
        location_name,
        dry_run,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 358 Q91 (item 356 Q76): a destination that is not found lists the
    /// known locations; when that list cannot be read the catalog's error
    /// goes up as itself (a busy catalog exits 75), never "none defined yet".
    /// The fault is an authorizer that lets the lookup read `locations.name`
    /// and refuses the list's read of it, as a catalog going busy between
    /// the two statements would.
    #[test]
    fn a_failing_known_locations_list_is_the_catalogs_error_not_none_defined() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut conn = crate::db::open_memory().unwrap();
        // Positive control: with the list readable the refusal names it.
        let err = move_together(&conn, None, &[], "nowhere", true).unwrap_err();
        assert!(
            err.to_string().contains("no locations are defined yet"),
            "{err}"
        );
        let reads = AtomicUsize::new(0);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "locations",
                column_name: "name",
            } if reads.fetch_add(1, Ordering::SeqCst) >= 1 => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
        let err = move_together(&conn, None, &[], "nowhere", true).unwrap_err();
        assert!(
            !err.to_string().contains("no locations are defined yet"),
            "a failing list must not read as none defined: {err}"
        );
        assert!(err.to_string().contains("prohibited"), "{err}");
    }
}
