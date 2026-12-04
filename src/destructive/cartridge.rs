//! The cartridge's half of giving a volume up: freed when its last live
//! volume is retired, and recorded erased when its bytes are gone.

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::events;
use crate::error::Result;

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

/// The catalog half of "the bytes on this cartridge are gone", shared by
/// `cartridge mark-erased` (the operator's statement) and `cartridge erase`
/// (tapectl's own, after it erased the tape and read it back blank; ADR-0012
/// 2026-10-12 item 51). The caller holds the transaction and has already
/// passed every refusal; this only writes:
///
/// - the cartridge to `new_status` — `available`, or, for `cartridge erase`
///   on a `retired_permanent` cartridge (erased before it leaves the
///   operator's hands), its own status unchanged: erasing a medium declared
///   unfit does not make it fit (ADR-0011);
/// - every open mount on it closed;
/// - each of `erased_volume_ids` to `erased`, with an `erased` event on the
///   volume naming its label and the status it had (#606 R-2), as `cartridge
///   retire` and `cartridge erase`'s unknown-cartridge branch record theirs;
///   a volume already `erased` is not logged again;
/// - one `erased` event on the cartridge, `details` carrying what the
///   caller knows about the act (`cartridge erase`: the mode, the contact,
///   what File 0 said). Each volume's row carries the same `details`, or,
///   with none (`cartridge mark-erased`), a line naming the cartridge.
pub(crate) fn record_cartridge_erased(
    tx: &Connection,
    cartridge_id: i64,
    barcode: &str,
    prior_status: &str,
    erased_volume_ids: &[i64],
    new_status: &str,
    details: Option<&str>,
) -> Result<()> {
    tx.execute(
        "UPDATE cartridges SET status = ?2 WHERE id = ?1",
        params![cartridge_id, new_status],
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
    for vol_id in erased_volume_ids {
        // Read BEFORE the change, so the row records the real transition.
        let (label, prior): (String, String) = tx.query_row(
            "SELECT label, status FROM volumes WHERE id = ?1",
            params![vol_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "UPDATE volumes SET status = 'erased' WHERE id = ?1",
            params![vol_id],
        )?;
        if prior != "erased" {
            events::log_event(
                tx,
                "volume",
                *vol_id,
                Some(&label),
                "erased",
                Some("status"),
                Some(&prior),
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
