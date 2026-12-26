//! `snapshot delete` (R3, #618; ADR-0012 items 329 and 331): a `plan` that
//! reads what the delete checks and collects, inside the IMMEDIATE
//! transaction that deletes (A-5, #613), and an `apply` that cascades,
//! commits and unlinks. The CLI (`cli::snapshot`) keeps the prints and
//! the `--json`; its dry run asks the same checks ([`delete_refusal`],
//! which [`plan_delete`] runs inside its transaction).
//!
//! And `snapshot purge` and `snapshot mark-reclaimable` (R3 step 3) in the
//! same shape: [`plan_purge`] and [`plan_mark_reclaimable`] read and
//! refuse, [`apply_purge`] and [`apply_mark_reclaimable`] commit, as before
//! the move; `mark-reclaimable`'s consent stays with the CLI.

use rusqlite::{params, Connection, Transaction};

use super::commit::{before_the_commit, restate_status, IfTheRowChanged, StatusTable};
use crate::db::{events, queries};
use crate::error::{Result, TapectlError};

/// The volumes holding an `interrupted` write of `snap_id` (issue #176 step
/// 4). A delete used to remove such rows and warn; since #540 one refuses
/// the delete ([`snapshot_write_hold_refusal`]): `volume resume` continues
/// that session from the staged slices the delete would remove.
fn interrupted_write_volumes(conn: &Connection, snap_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT v.label FROM writes w
         JOIN volumes v ON v.id = w.volume_id
         WHERE w.snapshot_id = ?1 AND w.status = 'interrupted'",
    )?;
    let rows = stmt.query_map(params![snap_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Why `snapshot delete` refuses version `version` (snapshot `snap_id`), when
/// it is on tape: a `completed` write holds it whole, and a `range` write
/// (#478) holds a run of its slices, maybe the only copy of them while its
/// span is in progress. Deleting the snapshot would drop the catalog's
/// record of bytes that are on a cartridge. `snapshot.rs`' dry run asks the
/// same question through this function, so the two refuse alike.
pub(crate) fn snapshot_on_tape_refusal(
    conn: &Connection,
    snap_id: i64,
    version: i64,
) -> Result<Option<String>> {
    let (completed, ranges): (i64, i64) = conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(w.status = 'completed'), 0), COALESCE(SUM(w.status = 'range'), 0)
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         WHERE ss.snapshot_id = ?1 AND {holds_w}",
            holds_w = crate::policy::coverage::holds_slices("w")
        ),
        params![snap_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(match (completed, ranges) {
        (0, 0) => None,
        (n, 0) => Some(format!(
            "snapshot v{version} has {} — cannot delete",
            crate::render::plural(n, "completed write", "completed writes")
        )),
        (0, r) => Some(format!(
            "snapshot v{version} has {}: a range of its slices is on tape, part of a version \
             across tapes — cannot delete",
            crate::render::plural(r, "range write", "range writes")
        )),
        (n, r) => Some(format!(
            "snapshot v{version} has {} and {} — cannot delete",
            crate::render::plural(n, "completed write", "completed writes"),
            crate::render::plural(r, "range write", "range writes")
        )),
    })
}

/// Why `snapshot delete` refuses version `version` of `unit_name` (snapshot
/// `snap_id`) while a write session holds its staged slices (issue #540),
/// `--force` or not: the delete removes the slices AND the `writes` rows that
/// record the session. `stage clean --force` keeps a set from a session
/// running now (`staging::clean`'s `drop_held`); a delete also takes the record, so it refuses a session
/// that can still be taken up too: an `interrupted` write (`volume resume`
/// continues it from these slices) and an `aborted` one whose seal is
/// recorded (`volume resume` re-confirms it after a clean full verify,
/// #280, #325). An `aborted` session that can never be re-confirmed, a
/// `failed` one, and a `planned` or `in_progress` row no process holds are
/// not refused. `snapshot.rs`' dry run asks the same question through this
/// function, so the two refuse alike.
pub(crate) fn snapshot_write_hold_refusal(
    conn: &Connection,
    snap_id: i64,
    unit_name: &str,
    version: i64,
) -> Result<Option<String>> {
    use crate::staging::clean::{live_session_labels, reconfirmable_aborted_on};
    let what = format!("snapshot {unit_name} v{version}");
    let sets: Vec<i64> = conn
        .prepare("SELECT id FROM stage_sets WHERE snapshot_id = ?1 ORDER BY id")?
        .query_map(params![snap_id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for &set in &sets {
        let live = live_session_labels(conn, set)?;
        if let Some(label) = live.first() {
            return Ok(Some(format!(
                "{what} is being written right now: a write session on volume \"{label}\" \
                 holds its staged slices — cannot delete. Let the session finish (or stop \
                 it), then run this again"
            )));
        }
    }
    if let Some(label) = interrupted_write_volumes(conn, snap_id)?.first() {
        return Ok(Some(format!(
            "{what} has an interrupted write on volume \"{label}\": `tapectl volume resume \
             {label}` continues it from these staged slices, and deleting them would make it \
             unrecoverable — cannot delete. Resume it, or give that write up first \
             (`tapectl volume abort {label}`) and run this again"
        )));
    }
    for &set in &sets {
        if let Some(label) = reconfirmable_aborted_on(conn, set)? {
            return Ok(Some(format!(
                "{what} has an aborted write on volume \"{label}\" whose seal is recorded: \
                 after a clean full verify (`tapectl volume verify {label}`), `tapectl volume \
                 resume {label}` re-confirms that tape from these staged slices — cannot \
                 delete. Verify and resume it, or give that tape up first (`tapectl volume \
                 retire {label}`) and run this again"
            )));
        }
    }
    Ok(None)
}

/// What `snapshot delete` refuses, read without the transaction the delete
/// takes: `snapshot delete --dry-run`'s check (issue #241: a dry run refuses
/// exactly what the real delete would). The same reads, in the same order,
/// as [`plan_delete`] makes inside its transaction ([`delete_checks`]), so
/// the two cannot drift apart. A refusal is the `Err`. For a version it takes,
/// what is to be said first, if so: that the staged slices it deletes may be
/// the only copy (it looks at the source, so never inside the transaction).
pub(crate) fn delete_refusal(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    force: bool,
) -> Result<Option<crate::policy::only_copy::OnlyCopy>> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;
    delete_checks(conn, unit.id, unit_name, version, force)?;
    Ok(
        crate::policy::only_copy::staged_only_copies(conn, Some(unit.id), Some(version))?
            .into_iter()
            .next(),
    )
}

/// `snapshot delete`'s checks on unit `unit_id`'s version `version`, over
/// whatever `conn` is: [`plan_delete`]'s transaction, or the dry run's
/// plain read ([`delete_refusal`]). Returns the snapshot's id and status.
fn delete_checks(
    conn: &Connection,
    unit_id: i64,
    unit_name: &str,
    version: i64,
    force: bool,
) -> Result<(i64, String)> {
    let (snap_id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit_id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("snapshot v{version} not found for \"{unit_name}\""))
            })
        })?;

    // Check if snapshot has been written to tape: a completed write, or a
    // range of one (#478), whose slices are on its tape as surely.
    if let Some(refusal) = snapshot_on_tape_refusal(conn, snap_id, version)? {
        return Err(TapectlError::Other(refusal));
    }
    // Issue #540: a write session that holds the staged slices, running now
    // or one that can be taken up again, before the cascade and whatever
    // `--force` says.
    if let Some(refusal) = snapshot_write_hold_refusal(conn, snap_id, unit_name, version)? {
        return Err(TapectlError::Other(refusal));
    }

    // A stage of this version running now, by `unit remove`'s own question:
    // its rows gone, hours of staging end in a database error (review 18 F3).
    // One that crashed holds nothing.
    let running: Vec<i64> = conn
        .prepare("SELECT id FROM stage_sets WHERE snapshot_id = ?1 AND status = 'staging'")?
        .query_map(params![snap_id], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if running
        .iter()
        .any(|set| crate::staging::lock::stage_live(conn, *set))
    {
        return Err(TapectlError::Other(format!(
            "cannot delete v{version} of \"{unit_name}\": a stage of it is running now. Stop that \
             `stage create` first, or let it finish"
        )));
    }

    // Check if staged (allow with --force)
    let staged_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM stage_sets WHERE snapshot_id = ?1 AND status = 'staged'",
        params![snap_id],
        |row| row.get(0),
    )?;
    if staged_count > 0 && !force {
        let only =
            crate::policy::only_copy::staged_only_copies(conn, Some(unit_id), Some(version))?;
        let only = crate::policy::only_copy::sentences(&only)
            .map(|said| format!(". {said}"))
            .unwrap_or_default();
        return Err(TapectlError::Other(format!(
            "snapshot v{version} has staged data — use --force to delete anyway{only}"
        )));
    }
    Ok((snap_id, status))
}

/// `snapshot delete`'s plan: the transaction its facts were read in, held
/// open to [`apply_delete`], and what the cascade and the unlinks need.
pub(crate) struct SnapshotDelete<'c> {
    tx: Transaction<'c>,
    unit_name: String,
    version: i64,
    tenant_id: i64,
    snap_id: i64,
    status: String,
    staging_paths: Vec<String>,
    session_dirs: Vec<String>,
}

/// Read what `snapshot delete` checks and collects, inside the IMMEDIATE
/// transaction that deletes: a refusal is an `Err`, and drops the
/// transaction with nothing written. `force` is the `--force` precondition
/// for staged data, not consent.
pub(crate) fn plan_delete<'c>(
    conn: &'c Connection,
    unit_name: &str,
    version: i64,
    force: bool,
) -> Result<SnapshotDelete<'c>> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // A-5 (#613), a sibling of #540: what the delete checks (no write on
    // tape, no session holding the staged slices, `--force` for staged
    // data) and the paths it collects are read INSIDE the immediate
    // transaction that deletes, so a write cannot reach the tape, or be
    // planned, between the checks and the cascade. A refusal drops the
    // transaction, which rolls back nothing written.
    let tx = crate::db::busy::immediate_tx(conn)?;

    let (snap_id, status) = delete_checks(&tx, unit.id, unit_name, version, force)?;

    // The `stage_slices.staging_path` rows about to be deleted are the ONLY
    // handle anything has on the encrypted `.age` files in staging:
    // `staging::clean_staging` finds files exclusively by joining
    // `stage_slices`. So dropping these rows without first recording the
    // paths orphans those files permanently — no cleanup path can ever see
    // them again. Reachable today via `--force` (the only way to delete a
    // snapshot that still has `staged` sets). Collected inside the
    // transaction; unlinked after it commits, for the reason below.
    let staging_paths: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT sl.staging_path
             FROM stage_slices sl
             JOIN stage_sets ss ON ss.id = sl.stage_set_id
             WHERE ss.snapshot_id = ?1 AND sl.staging_path IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![snap_id], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    // `writes.session_dir` (migration 006) is the only handle a restarted
    // process has on a resumable write session's staging directory. Same
    // reasoning as `staging_paths` above (issue #176, mirrors #55):
    // collected inside the transaction, removed after commit, and only for
    // a directory no OTHER writes row still references — a multi-unit
    // `collection run` session shares one `session_dir` across snapshots.
    let session_dirs = session_dirs_of(&tx, "?1", snap_id)?;

    Ok(SnapshotDelete {
        tx,
        unit_name: unit_name.to_string(),
        version,
        tenant_id: unit.tenant_id,
        snap_id,
        status,
        staging_paths,
        session_dirs,
    })
}

/// Commit `snapshot delete`: the cascade and its audit row in the plan's
/// transaction, then, after the commit, the staged slices and the write
/// session directories no other row names. Returns the status the snapshot
/// had, which the CLI reports.
pub(crate) fn apply_delete(conn: &Connection, delete: SnapshotDelete<'_>) -> Result<String> {
    let SnapshotDelete {
        tx,
        unit_name,
        version,
        tenant_id,
        snap_id,
        status,
        staging_paths,
        session_dirs,
    } = delete;
    let unit_name = unit_name.as_str();

    // Cascade delete: verification_results -> write_positions -> writes ->
    // stage_slices -> stage_sets -> files -> snapshot
    //
    // One transaction, including the event (issue #55): as bare
    // `conn.execute` calls, a failure partway left a half-deleted snapshot —
    // e.g. `stage_slices` gone but `stage_sets` still present, referencing
    // slices that no longer exist. Mirrors `apply_purge` (`snapshot purge`), which
    // already had this treatment.
    //
    // The new head (issue #176): a snapshot's `writes` row can sit at any
    // non-`completed` status (the guard above only refuses `completed`),
    // and `write_positions`/`writes` are never touched by the rest of the
    // cascade, so their FKs on `stage_slices`/`stage_sets`/`snapshots`
    // tripped on the very first DELETE below. `verification_results` rows
    // (written on a failed confirm, or by a later `volume verify`) point at
    // both `write_positions` and `stage_slices`, so they must go first;
    // the `stage_slice_id` predicate alone covers both FKs, because every
    // such row's `write_position_id` and `stage_slice_id` come from the
    // same `write_positions` row. `verification_sessions` is evidence about
    // the *volume*, not this snapshot, and is never touched.
    before_the_commit();
    delete_version_rows(&tx, snap_id)?;

    events::log_event(
        &tx,
        "snapshot",
        snap_id,
        Some(&format!("{unit_name}/v{version}")),
        "deleted",
        None,
        None,
        None,
        None,
        Some(tenant_id),
    )?;

    tx.commit()?;

    // Unlink AFTER the commit, deliberately. If the transaction fails, the
    // snapshot still exists and its slices must still be on disk for it to
    // remain usable — deleting files first would strand a live snapshot
    // pointing at nothing, and `volume write` would then fail on rows that
    // look perfectly valid. Unlinking after means the worst case (a crash
    // between commit and unlink) is an orphaned file, which is exactly
    // today's behaviour and strictly better than a corrupt live snapshot.
    // Best-effort: a file already gone, or one we cannot remove, must not
    // turn a completed delete into an error.
    let mut removed = 0usize;
    for path in &staging_paths {
        match std::fs::remove_file(path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(path = %path, error = %e, "could not remove staged slice"),
        }
    }
    if removed > 0 {
        tracing::info!(
            count = removed,
            snapshot = %format!("{unit_name}/v{version}"),
            "removed staged slice files belonging to the deleted snapshot"
        );
    }

    // Same after-commit treatment as the staged slices above, for the same
    // reason: a rolled-back delete that had already removed a session
    // directory would leave a live, resumable snapshot pointing at nothing.
    remove_unreferenced_session_dirs(conn, &session_dirs, &format!("{unit_name}/v{version}"));
    Ok(status)
}

/// Delete every row of snapshot `snap_id`, itself last, inside the caller's
/// transaction: `snapshot delete`'s cascade ([`apply_delete`], whose comment
/// says why in this order), and `unit remove`'s for each version.
pub(super) fn delete_version_rows(tx: &Connection, snap_id: i64) -> Result<()> {
    tx.execute(
        "DELETE FROM verification_results WHERE stage_slice_id IN
         (SELECT sl.id FROM stage_slices sl
          JOIN stage_sets ss ON ss.id = sl.stage_set_id
          WHERE ss.snapshot_id = ?1)",
        params![snap_id],
    )?;
    tx.execute(
        "DELETE FROM write_positions WHERE write_id IN
         (SELECT id FROM writes WHERE snapshot_id = ?1)",
        params![snap_id],
    )?;
    tx.execute(
        "DELETE FROM writes WHERE snapshot_id = ?1",
        params![snap_id],
    )?;
    tx.execute(
        "DELETE FROM stage_slices WHERE stage_set_id IN
         (SELECT id FROM stage_sets WHERE snapshot_id = ?1)",
        params![snap_id],
    )?;
    tx.execute(
        "DELETE FROM stage_sets WHERE snapshot_id = ?1",
        params![snap_id],
    )?;
    crate::db::files::delete_version(tx, snap_id)?;
    tx.execute("DELETE FROM snapshots WHERE id = ?1", params![snap_id])?;
    Ok(())
}

/// The write session directories the writes of some snapshots name;
/// `snapshots` is SQL for their ids, over the parameter `id`.
pub(super) fn session_dirs_of(tx: &Connection, snapshots: &str, id: i64) -> Result<Vec<String>> {
    Ok(tx
        .prepare(&format!(
            "SELECT DISTINCT session_dir FROM writes
             WHERE snapshot_id IN ({snapshots}) AND session_dir IS NOT NULL"
        ))?
        .query_map(params![id], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?)
}

/// Remove those of `session_dirs` that no `writes` row names any more, after
/// the commit that deleted `of`'s rows. A directory another surviving row
/// still names (a multi-unit `collection run` session) is left alone: `stage
/// clean`'s RETAIN/RECLAIM rules still govern it.
pub(super) fn remove_unreferenced_session_dirs(
    conn: &Connection,
    session_dirs: &[String],
    of: &str,
) {
    let mut session_dirs_removed = 0usize;
    for dir in session_dirs {
        // Fail OPEN on the query and CLOSED on the removal. The delete is
        // already committed by this point, so propagating an error here
        // would report failure for work that actually succeeded — and the
        // operator's natural retry would then answer "snapshot not found".
        // That is the same principle the `remove_dir_all` below already
        // follows (warn, never error). Not being able to prove a directory
        // is unreferenced is also the wrong moment to delete it, so an
        // unreadable count skips the removal rather than forcing it.
        let still_referenced: i64 = match conn.query_row(
            "SELECT COUNT(*) FROM writes WHERE session_dir = ?1",
            params![dir],
            |row| row.get(0),
        ) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(
                    dir = %dir,
                    error = %e,
                    "could not tell whether this write session directory is still \
                     referenced; leaving it in place (`tapectl stage clean` will \
                     reconsider it)"
                );
                continue;
            }
        };
        if still_referenced > 0 {
            continue;
        }
        match std::fs::remove_dir_all(dir) {
            Ok(()) => session_dirs_removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(dir = %dir, error = %e, "could not remove write session directory")
            }
        }
    }
    if session_dirs_removed > 0 {
        tracing::info!(
            count = session_dirs_removed,
            of = %of,
            "removed write session directories no write references any more"
        );
    }
}

/// `snapshot purge`'s facts ([`plan_purge`]): a `reclaimable` snapshot and
/// its unit's tenant.
pub(crate) struct SnapshotPurge {
    unit_name: String,
    version: i64,
    tenant_id: i64,
    snap_id: i64,
}

/// Read `snapshot purge`'s facts. Writes nothing; a snapshot that is not
/// `reclaimable` is refused, the refusal the `Err`.
pub(crate) fn plan_purge(
    conn: &Connection,
    unit_name: &str,
    version: i64,
) -> Result<SnapshotPurge> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    let (snap_id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("snapshot v{version} not found for \"{unit_name}\""))
            })
        })?;

    if status != "reclaimable" {
        return Err(TapectlError::Other(format!(
            "snapshot v{version} status is \"{status}\", must be \"reclaimable\" to purge"
        )));
    }

    Ok(SnapshotPurge {
        unit_name: unit_name.to_string(),
        version,
        tenant_id: unit.tenant_id,
        snap_id,
    })
}

/// Commit `snapshot purge`: the version's `files` rows removed and the
/// snapshot kept as `purged`, with its audit row, in one transaction.
pub(crate) fn apply_purge(conn: &Connection, purge: &SnapshotPurge) -> Result<()> {
    let (unit_name, version, tenant_id, snap_id) = (
        purge.unit_name.as_str(),
        purge.version,
        purge.tenant_id,
        purge.snap_id,
    );
    // Delete the file list atomically — keep the snapshot row as 'purged'
    before_the_commit();
    let tx = conn.unchecked_transaction()?;
    crate::db::files::delete_version(&tx, snap_id)?;
    // Item 331: the status written only over the status the plan read (it
    // refused any other than `reclaimable`); a row changed since drops the
    // transaction, the file list with it.
    restate_status(
        &tx,
        &format!("purge snapshot {unit_name} v{version}"),
        (
            StatusTable::Snapshots,
            snap_id,
            &format!("snapshot {unit_name}/v{version}"),
        ),
        "reclaimable",
        "purged",
        IfTheRowChanged::Refuse,
    )?;

    events::log_field_change(
        &tx,
        "snapshot",
        snap_id,
        &format!("{unit_name}/v{version}"),
        "purged",
        "status",
        Some("reclaimable"),
        "purged",
        Some(tenant_id),
    )?;
    tx.commit()?;
    Ok(())
}

/// `snapshot mark-reclaimable`'s facts ([`plan_mark_reclaimable`]): the
/// snapshot, its status, and what `policy::reclaimable::assess` reads of
/// its preconditions, which the CLI puts to the operator.
pub(crate) struct MarkReclaimable {
    unit_name: String,
    version: i64,
    tenant_id: i64,
    snap_id: i64,
    /// The snapshot's status before the change.
    pub(crate) status: String,
    /// Whether every precondition passes, and the fact when one fails.
    pub(crate) verdict: crate::policy::reclaimable::ReclaimVerdict,
}

/// Read `snapshot mark-reclaimable`'s facts. Writes nothing; a snapshot
/// already `reclaimable`, or `purged`, is refused, the refusal the `Err`.
pub(crate) fn plan_mark_reclaimable(
    conn: &Connection,
    config: &crate::config::Config,
    unit_name: &str,
    version: i64,
) -> Result<MarkReclaimable> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    let (snap_id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("snapshot v{version} not found for \"{unit_name}\""))
            })
        })?;

    if status == "reclaimable" {
        return Err(TapectlError::Other(format!(
            "snapshot v{version} is already reclaimable"
        )));
    }
    // Review 16 CP-3 (ruled 2026-12-22): a purged version stays purged. Its
    // file list was removed, so `reclaimable` again would give nothing back
    // and would make `catalog list` read it as an empty version.
    if status == "purged" {
        return Err(TapectlError::Other(format!(
            "snapshot v{version} of \"{unit_name}\" is purged: it was already released and its \
             file list removed, so there is nothing left to mark reclaimable"
        )));
    }

    let verdict = crate::policy::reclaimable::assess(conn, config, &unit, version)?;
    Ok(MarkReclaimable {
        unit_name: unit_name.to_string(),
        version,
        tenant_id: unit.tenant_id,
        snap_id,
        status,
        verdict,
    })
}

/// Commit `snapshot mark-reclaimable`: the status and its audit row in one
/// transaction.
pub(crate) fn apply_mark_reclaimable(conn: &Connection, reclaim: &MarkReclaimable) -> Result<()> {
    let (unit_name, version, tenant_id, snap_id, status) = (
        reclaim.unit_name.as_str(),
        reclaim.version,
        reclaim.tenant_id,
        reclaim.snap_id,
        &reclaim.status,
    );
    // A-4 (#613): the change and its audit row in one transaction.
    before_the_commit();
    let tx = conn.unchecked_transaction()?;
    // Item 331: the status written only over the status the plan read.
    restate_status(
        &tx,
        &format!("mark snapshot {unit_name} v{version} reclaimable"),
        (
            StatusTable::Snapshots,
            snap_id,
            &format!("snapshot {unit_name}/v{version}"),
        ),
        status,
        "reclaimable",
        IfTheRowChanged::Refuse,
    )?;
    events::log_field_change(
        &tx,
        "snapshot",
        snap_id,
        &format!("{unit_name}/v{version}"),
        "mark_reclaimable",
        "status",
        Some(status),
        "reclaimable",
        Some(tenant_id),
    )?;
    tx.commit()?;
    Ok(())
}
