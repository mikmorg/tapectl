//! `unit remove`: a unit the catalog has no tape of, in service or not, leaves
//! it, with its snapshots, its staged slices and their files. A `plan` that reads what
//! it drops and refuses, writing nothing (the dry run is the plan alone), and
//! an `apply` that reads it all again inside the IMMEDIATE transaction that
//! deletes, commits, and unlinks after the commit. The CLI (`cli::unit`)
//! builds the Tier-2 facts, asks, and keeps the prints and the `--json`.
//!
//! The refusal is absolute (ADR-0008 Tier 3): it takes no `force`. A unit a
//! tape holds has a history the catalog is there to keep, whatever became of
//! the tape since, so it asks the `writes` rows, never whether the volume
//! still counts as a copy (`policy::coverage`). What it cannot ask is a tape
//! this catalog never heard of: one put back from a backup or a Heir Kit knows
//! nothing of a tape written since. So no message here says that no tape holds
//! the unit, only that this catalog has no record of one.
//!
//! The source folder and its `.tapectl-unit.toml` are never touched.

use std::path::PathBuf;

use rusqlite::{params, Connection};

use super::commit::{before_the_commit, Commit};
use super::snapshot::{delete_version_rows, remove_unreferenced_session_dirs, session_dirs_of};
use crate::config::Config;
use crate::db::models::Unit;
use crate::db::{events, queries};
use crate::error::{Result, TapectlError};

/// What `unit remove` drops ([`plan_remove`]).
pub(crate) struct UnitRemove {
    pub(crate) unit: Unit,
    /// Every snapshot: its version and its status, oldest first.
    pub(crate) versions: Vec<(i64, String)>,
    /// The unit's staged files that are there, each with its size.
    pub(crate) staged: Vec<(PathBuf, u64)>,
    /// [`staged_unwritten`]: the versions whose staged slices are their only
    /// copy when the source folder is gone.
    pub(crate) unwritten: Vec<i64>,
    /// `versions`' snapshot ids, in the same order.
    snapshot_ids: Vec<i64>,
}

impl UnitRemove {
    /// What the consent and a refusal at the commit call the act.
    pub(crate) fn action(&self) -> String {
        format!("remove unit \"{}\"", self.unit.name)
    }

    pub(crate) fn staged_bytes(&self) -> u64 {
        self.staged.iter().map(|(_, size)| size).sum()
    }
}

/// What [`apply_remove`] did after its commit.
pub(crate) struct Removed {
    /// Staged files it removed.
    pub(crate) files_removed: usize,
    /// Staged files it could not remove, which no catalog row names now.
    pub(crate) stranded: Vec<PathBuf>,
}

/// One thing that keeps a unit from being removed.
pub(crate) struct Holder {
    /// The phrase the refusal says.
    what: String,
    /// A write that put none of the unit's slices on tape, which `snapshot
    /// delete` takes with its version.
    nothing_on_tape: Option<NothingOnTape>,
}

struct NothingOnTape {
    version: i64,
    /// The volume whose session is still open: `volume abort` ends it, and
    /// `snapshot delete` refuses before that. `None` for an aborted one.
    open_on: Option<String>,
}

impl Holder {
    fn on_record(what: String) -> Self {
        Holder {
            what,
            nothing_on_tape: None,
        }
    }
}

/// The way on for a unit only such writes hold ([`NothingOnTape`]), the
/// commands in order; empty when anything else holds it, and no command here
/// may end that.
fn way_on(conn: &Connection, unit: &Unit, held: &[Holder]) -> Result<String> {
    let Some(writes) = held
        .iter()
        .map(|h| h.nothing_on_tape.as_ref())
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(String::new());
    };
    let name = crate::unit::shell_word(&unit.name);
    let mut steps: Vec<String> = Vec::new();
    for label in writes.iter().filter_map(|w| w.open_on.as_deref()) {
        steps.push(format!(
            "tapectl volume abort {}",
            crate::unit::shell_word(label)
        ));
    }
    for w in &writes {
        let staged: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
                             WHERE s.unit_id = ?1 AND s.version = ?2 AND ss.status = 'staged')",
            params![unit.id, w.version],
            |r| r.get(0),
        )?;
        steps.push(format!(
            "tapectl snapshot delete {name} --version {}{}",
            w.version,
            if staged { " --force" } else { "" }
        ));
    }
    steps.push(format!("tapectl unit remove {name}"));
    let mut seen = std::collections::HashSet::new();
    steps.retain(|s| seen.insert(s.clone()));
    Ok(format!(
        "\nNone of these writes put a slice of it on tape, so the way on is to give each up with \
         its version (an abort ends the whole session, every unit in it), then this again:\n  {}",
        steps.join("\n  ")
    ))
}

/// Each thing that keeps unit `unit_id` from being removed, one phrase each;
/// empty when `unit remove` takes it. The one predicate: `audit` names the
/// command only where this is empty.
///
/// A tape holds or held the unit when a `writes` row of any of its versions
/// says so: every status but `failed`, and a `failed` one with a slice past
/// `pending` (bytes reached the tape). A row still `planned` counts: its
/// session can be taken up. A range of a version across tapes is a `writes`
/// row too, and so is what a deposited volume holds. Beside them, a stage
/// running now, and a volume a `catalog rebuild` marked as holding a version
/// of the unit that is not the catalog's
/// ([`crate::volume::rebuild::version_conflicts_pending`]): it wrote no
/// `writes` row for it. That mark ends when a rebuild of the tape finds the
/// version the same, whose `writes` row then holds the unit, or when the
/// volume is given up.
pub(crate) fn holders(conn: &Connection, unit_id: i64) -> Result<Vec<Holder>> {
    let writes: Vec<(i64, String, String, bool)> = conn
        .prepare(
            "SELECT s.version, v.label, w.status,
                    EXISTS (SELECT 1 FROM write_positions p
                             WHERE p.write_id = w.id AND p.status <> 'pending')
               FROM writes w
               JOIN snapshots s ON s.id = w.snapshot_id
               JOIN volumes v ON v.id = w.volume_id
              WHERE s.unit_id = ?1
              ORDER BY s.version, w.id",
        )?
        .query_map(params![unit_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut held: Vec<Holder> = writes
        .into_iter()
        .filter(|(_, _, status, touched)| status != "failed" || *touched)
        .map(|(version, label, status, touched)| {
            let what = match status.as_str() {
                "completed" => "written to volume",
                "range" => "a range of its slices written to volume",
                "planned" => "planned for volume",
                "in_progress" => "a write in progress on volume",
                "interrupted" => "an interrupted write on volume",
                "aborted" => "an aborted write on volume",
                _ => "a failed write that reached volume",
            };
            let open = matches!(status.as_str(), "planned" | "interrupted");
            Holder {
                what: format!("v{version}: {what} \"{label}\""),
                nothing_on_tape: (!touched && (open || status == "aborted")).then(|| {
                    NothingOnTape {
                        version,
                        open_on: open.then(|| label.clone()),
                    }
                }),
            }
        })
        .collect();

    let uuid: String = conn.query_row("SELECT uuid FROM units WHERE id = ?1", [unit_id], |r| {
        r.get(0)
    })?;
    held.extend(
        crate::volume::rebuild::version_conflicts_pending(conn, None)?
            .into_iter()
            .filter(|c| c.unit_uuid == uuid)
            .map(|c| {
                Holder::on_record(format!(
                    "v{}: volume \"{}\" holds a version of that number that is not the \
                     catalog's; `tapectl audit` says how to read it and how that ends",
                    c.version, c.volume
                ))
            }),
    );

    let sets: Vec<(i64, i64, String)> = conn
        .prepare(
            "SELECT ss.id, s.version, ss.status FROM stage_sets ss
               JOIN snapshots s ON s.id = ss.snapshot_id
              WHERE s.unit_id = ?1 ORDER BY ss.id",
        )?
        .query_map(params![unit_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (set, version, status) in sets {
        if status == "staging" && crate::staging::lock::stage_live(conn, set) {
            held.push(Holder::on_record(format!(
                "v{version}: a stage of it is running now"
            )));
        }
    }
    Ok(held)
}

/// The versions of unit `unit_id`, oldest first, that are staged and have no
/// copy in service: with the source folder gone their slices are all there is
/// of that data, whatever a newer version's state is. A set stays `staged`
/// until `stage clean` releases it, and `volume write` writes every such set,
/// not the newest version's alone. `audit` and `unit remove` both ask this.
pub(crate) fn staged_unwritten(conn: &Connection, unit_id: i64) -> Result<Vec<i64>> {
    let copies =
        crate::policy::coverage::copy_count_expr(&crate::policy::coverage::CoverageQuery {
            scope: crate::policy::coverage::CoverageScope::Snapshot { id_expr: "s.id" },
            exclude_volume: None,
        });
    Ok(conn
        .prepare(&format!(
            "SELECT DISTINCT s.version FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
              WHERE s.unit_id = ?1 AND ss.status = 'staged' AND {copies} = 0
              ORDER BY s.version"
        ))?
        .query_map(params![unit_id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?)
}

/// Read what `unit remove` drops. Writes nothing. A unit something holds
/// ([`holders`]) is the `Err`, naming it.
pub(crate) fn plan_remove(
    conn: &Connection,
    config: &Config,
    unit_name: &str,
) -> Result<UnitRemove> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;
    let held = holders(conn, unit.id)?;
    if !held.is_empty() {
        return Err(TapectlError::Other(format!(
            "cannot remove unit \"{unit_name}\": this is only for a unit the catalog has no \
             record of on any tape, and the catalog is the record of what a tape holds. No flag overrides it, \
             and nothing was changed. What holds it:\n  {}{}",
            held.iter()
                .map(|h| h.what.as_str())
                .collect::<Vec<_>>()
                .join("\n  "),
            way_on(conn, &unit, &held)?
        )));
    }

    let snapshots: Vec<(i64, i64, String)> = conn
        .prepare("SELECT id, version, status FROM snapshots WHERE unit_id = ?1 ORDER BY version")?
        .query_map(params![unit.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let staged = staged_files(conn, config, &unit)?;
    let unwritten = staged_unwritten(conn, unit.id)?;
    let (mut snapshot_ids, mut versions) = (Vec::new(), Vec::new());
    for (id, version, status) in snapshots {
        snapshot_ids.push(id);
        versions.push((version, status));
    }
    Ok(UnitRemove {
        unit,
        versions,
        staged,
        unwritten,
        snapshot_ids,
    })
}

/// The unit's staged files, each with its size. A file of a set the catalog
/// holds `staged` that is not there, and one of any set that cannot be looked
/// at, is a refusal: its disk may only be unmounted, the slice may be the only
/// copy of the unit's data, and the removal drops the row that names it.
fn staged_files(conn: &Connection, config: &Config, unit: &Unit) -> Result<Vec<(PathBuf, u64)>> {
    let sets: Vec<(i64, i64, String)> = conn
        .prepare(
            "SELECT ss.id, s.version, ss.status FROM stage_sets ss
               JOIN snapshots s ON s.id = ss.snapshot_id
              WHERE s.unit_id = ?1 ORDER BY s.version, ss.id",
        )?
        .query_map(params![unit.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut staged: Vec<(PathBuf, u64)> = Vec::new();
    let mut missing: Vec<(i64, PathBuf)> = Vec::new();
    for (set, version, status) in sets {
        for path in crate::staging::clean::files_of_set(conn, config, set)? {
            match std::fs::metadata(&path) {
                Ok(meta) => staged.push((path, meta.len())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if status == "staged" {
                        missing.push((version, path));
                    }
                }
                Err(e) => {
                    return Err(TapectlError::Other(format!(
                        "cannot remove unit \"{}\": v{version}'s staged file {} cannot be \
                         looked at ({e}), and it may be the only copy of its data. Nothing was \
                         changed: make it readable, then run this again",
                        unit.name,
                        path.display()
                    )))
                }
            }
        }
    }
    let Some((version, first)) = missing.first() else {
        return Ok(staged);
    };
    let name = crate::unit::shell_word(&unit.name);
    let mut versions: Vec<i64> = missing.iter().map(|(v, _)| *v).collect();
    versions.dedup();
    let clean: Vec<String> = versions
        .iter()
        .map(|v| format!("\n  tapectl stage clean --unit {name} --version {v} --force"))
        .collect();
    Err(TapectlError::Other(format!(
        "cannot remove unit \"{}\": {} the catalog holds for it {} not there: {} (v{version}){}. \
         They may be the only copy of its data, and nothing was changed. If the staging disk is \
         not mounted, mount it and run this again. If the files are gone for good, give them up, \
         then run `tapectl unit remove {name}` again:{}",
        unit.name,
        crate::render::plural(missing.len() as i64, "staged file", "staged files"),
        if missing.len() == 1 { "is" } else { "are" },
        first.display(),
        if missing.len() == 1 {
            ""
        } else {
            ", the first of them"
        },
        clean.concat()
    )))
}

/// Commit `unit remove`: every row that names the unit, and its audit row,
/// in one IMMEDIATE transaction; then, after the commit, its staged files
/// and the write session directories no other row names.
///
/// The plan is read again inside the transaction: a unit written, staged or
/// snapshotted while the question waited is not what was agreed to, and the
/// refusal is [`Commit::FloorMoved`]'s, with nothing changed.
pub(crate) fn apply_remove(
    conn: &Connection,
    config: &Config,
    asked: &UnitRemove,
) -> Result<Commit<Removed>> {
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let changed = |why: String| {
        TapectlError::Other(format!(
            "cannot {}: the catalog changed since the question was answered. Nothing was \
             changed.\n{why}",
            asked.action()
        ))
    };
    let now = match plan_remove(&tx, config, &asked.unit.name) {
        Ok(now) => now,
        Err(refusal) => {
            drop(tx);
            return Ok(Commit::FloorMoved(changed(refusal.to_string())));
        }
    };
    if (now.unit.id, &now.versions, now.staged.len())
        != (asked.unit.id, &asked.versions, asked.staged.len())
    {
        drop(tx);
        return Ok(Commit::FloorMoved(changed(
            "The unit has other snapshots or staged files now: run it again to see what it \
             would drop."
                .to_string(),
        )));
    }

    let unit = &now.unit;
    let session_dirs =
        session_dirs_of(&tx, "SELECT id FROM snapshots WHERE unit_id = ?1", unit.id)?;
    // Newest first: a snapshot's base is an older one.
    for id in now.snapshot_ids.iter().rev() {
        delete_version_rows(&tx, *id)?;
    }
    // A restore's row is the history of a drive contact, and names the unit
    // in words beside this reference.
    tx.execute(
        "UPDATE restores SET unit_id = NULL WHERE unit_id = ?1",
        params![unit.id],
    )?;
    for table in ["paths", "unit_tags", "unit_path_history"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE unit_id = ?1"),
            params![unit.id],
        )?;
    }
    tx.execute("DELETE FROM units WHERE id = ?1", params![unit.id])?;
    events::log_event(
        &tx,
        "unit",
        unit.id,
        Some(&unit.name),
        "removed",
        None,
        Some(&unit.status),
        None,
        Some(
            &serde_json::json!({
                "uuid": unit.uuid,
                "path": unit.current_path,
                "versions": now.versions.iter().map(|(v, _)| v).collect::<Vec<_>>(),
                "staged_files": now.staged.len(),
            })
            .to_string(),
        ),
        Some(unit.tenant_id),
    )?;
    tx.commit()?;

    // After the commit, as `snapshot delete`: a rolled-back removal must
    // leave the files its rows name.
    let paths: Vec<PathBuf> = now.staged.into_iter().map(|(path, _)| path).collect();
    let report = crate::staging::clean::unlink_staged_files(&paths);
    remove_unreferenced_session_dirs(conn, &session_dirs, &unit.name);
    Ok(Commit::Done(Removed {
        files_removed: report.files_removed as usize,
        stranded: report.stranded,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    fn config(staging: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config
    }

    /// The tables whose rows hang from a `units` row, by the schema's own
    /// foreign keys, `units` first; so a table a migration adds is among them.
    fn below_units(conn: &Connection) -> BTreeSet<String> {
        let edges: Vec<(String, String)> = conn
            .prepare(
                "SELECT m.name, f.\"table\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f
                  WHERE m.type = 'table'",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let mut found = BTreeSet::from(["units".to_string()]);
        loop {
            let more: Vec<String> = edges
                .iter()
                .filter(|(child, parent)| found.contains(parent) && !found.contains(child))
                .map(|(child, _)| child.clone())
                .collect();
            if more.is_empty() {
                return found;
            }
            found.extend(more);
        }
    }

    fn counts(conn: &Connection) -> BTreeMap<String, i64> {
        below_units(conn)
            .into_iter()
            .map(|t| {
                let n = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                    .unwrap();
                (t, n)
            })
            .collect()
    }

    /// Unit number `n`, never on a tape, with one row or more in every table
    /// of [`below_units`], and one staged file.
    fn seed(conn: &Connection, staging: &std::path::Path, n: i64) -> PathBuf {
        let file = staging.join(format!("unit{n}.1.tar.age"));
        std::fs::write(&file, b"slice").unwrap();
        let (a, b) = (n * 10, n * 10 + 1);
        conn.execute_batch(&format!(
            "INSERT INTO units (id, uuid, name, tenant_id, status, current_path)
                  VALUES ({n}, 'uuid-{n}', 'unit{n}', 1, 'active', '/gone/unit{n}');
             INSERT INTO unit_tags (unit_id, tag_id) VALUES ({n}, 1);
             INSERT INTO unit_path_history (unit_id, path) VALUES ({n}, '/old');
             INSERT INTO paths (id, unit_id, path) VALUES ({n}, {n}, 'f');
             INSERT INTO snapshots (id, unit_id, version, status, source_path)
                  VALUES ({a}, {n}, 1, 'created', '/s');
             INSERT INTO snapshots (id, unit_id, version, status, source_path, base_snapshot_id)
                  VALUES ({b}, {n}, 2, 'staged', '/s', {a});
             INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes)
                  VALUES ({b}, {n}, 0, 1);
             INSERT INTO snapshot_left_out (snapshot_id, seq, reason, path, kind, files, bytes)
                  VALUES ({b}, 0, 'socket', 'p', 'file', 1, 0);
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size)
                  VALUES ({n}, {b}, 'staged', 1048576);
             INSERT INTO stage_slices (id, stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                       sha256_plain, sha256_encrypted, staging_path)
                  VALUES ({n}, {n}, 1, 1, 1, 'a', 'b', '{file}');
             INSERT INTO stage_files (stage_set_id, seq, kind, slice, path_id, size, sha256,
                                      start, \"end\")
                  VALUES ({n}, 0, 'f', 1, {n}, 1, zeroblob(32), 0, 1);
             INSERT INTO stage_ids (stage_set_id, kind, id, name) VALUES ({n}, 'u', 1000, 'm');
             INSERT INTO tar_create_reports (stage_set_id, unit_name, outcome, tar_command,
                                             tapectl_version)
                  VALUES ({n}, 'unit{n}', 'ok', 'tar', '2');
             INSERT INTO phase_timings (session, operation, stage_set_id, seq, phase, started_at,
                                        duration_ms, outcome)
                  VALUES ('s', 'stage create', {n}, 1, 'tar', '2026-01-01', 1, 'ok');
             INSERT INTO writes (id, stage_set_id, snapshot_id, volume_id, status)
                  VALUES ({n}, {n}, {b}, 1, 'failed');
             INSERT INTO write_positions (id, write_id, stage_slice_id, position)
                  VALUES ({n}, {n}, {n}, '5');
             INSERT INTO verification_results (session_id, write_position_id, stage_slice_id,
                                               result)
                  VALUES (1, {n}, {n}, 'skipped');
             INSERT INTO pending_rewrite_sets (rewrite_id, stage_set_id) VALUES (1, {n});
             INSERT INTO restores (unit_id, unit_name, kind, destination, started_at, finished_at,
                                   outcome, tapectl_version)
                  VALUES ({n}, 'unit{n}', 'unit', '/d', '2026-01-01', '2026-01-01', 'failed', '2');",
            file = file.display()
        ))
        .unwrap();
        file
    }

    fn catalog() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 't', 0, 'active');
             INSERT INTO tags (id, name) VALUES (1, 'tag');
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
                  VALUES (1, 'L-1', 'lto', 'lto0', 1000, 'retired');
             INSERT INTO verification_sessions (id, volume_id) VALUES (1, 1);
             INSERT INTO pending_rewrites (id, source_volume_id, destination_label, consent,
                                           finished_at, outcome)
                  VALUES (1, 1, 'L-2', 'copies_elsewhere', '2026-01-01', 'abandoned');",
        )
        .unwrap();
        conn
    }

    fn done(commit: Commit<Removed>) -> Removed {
        match commit {
            Commit::Done(removed) => removed,
            Commit::FloorMoved(e) => panic!("refused at the commit: {e}"),
        }
    }

    fn refusal(conn: &Connection, config: &Config, unit: &str) -> String {
        plan_remove(conn, config, unit)
            .err()
            .expect("a refusal")
            .to_string()
    }

    /// Every row that hangs from the unit goes, whatever table it is in, and
    /// no other unit's; the history that names it in words stays.
    #[test]
    fn no_row_of_the_unit_is_left_and_no_other_units_row_goes() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, config) = (catalog(), config(dir.path()));
        let stays = seed(&conn, dir.path(), 1);
        let one = counts(&conn);
        for (table, n) in &one {
            assert!(*n > 0, "the seed has no row in {table}: add one");
        }
        let goes = seed(&conn, dir.path(), 2);

        let plan = plan_remove(&conn, &config, "unit2").unwrap();
        assert_eq!(plan.versions.len(), 2);
        assert_eq!(plan.staged, [(goes.clone(), 5)]);
        let removed = done(apply_remove(&conn, &config, &plan).unwrap());
        assert_eq!((removed.files_removed, removed.stranded.len()), (1, 0));
        assert!(!goes.exists() && stays.exists());

        let after = counts(&conn);
        for (table, n) in &one {
            let kept = matches!(
                table.as_str(),
                "restores" | "tar_create_reports" | "phase_timings"
            );
            assert_eq!(after[table], if kept { 2 * n } else { *n }, "{table}");
        }
        let named: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM restores WHERE unit_name = 'unit2' AND unit_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(named, 1, "the restore's history keeps the unit's name");
        let report = crate::db::maintenance::db_fsck(&conn, false, false).unwrap();
        assert!(
            report.integrity_ok && report.issues.is_empty(),
            "{report:?}"
        );
        let (label, details): (String, String) = conn
            .query_row(
                "SELECT entity_label, details FROM events
                  WHERE entity_type = 'unit' AND action = 'removed'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(label, "unit2");
        assert!(details.contains("uuid-2"), "{details}");
    }

    /// A tape that holds or held the unit refuses it: every write status but
    /// `failed`, whatever became of the volume (here, retired), and a failed
    /// write with a slice past `pending`.
    #[test]
    fn a_unit_a_tape_holds_or_held_is_refused_by_the_volumes_name() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, config) = (catalog(), config(dir.path()));
        seed(&conn, dir.path(), 1);
        assert!(
            plan_remove(&conn, &config, "unit1").is_ok(),
            "control: a failed write that left nothing"
        );
        for status in [
            "planned",
            "in_progress",
            "completed",
            "aborted",
            "interrupted",
            "range",
        ] {
            conn.execute("UPDATE writes SET status = ?1", [status])
                .unwrap();
            let said = refusal(&conn, &config, "unit1");
            assert!(
                said.contains("v2: ") && said.contains("\"L-1\""),
                "{status}: {said}"
            );
        }
        conn.execute_batch(
            "UPDATE writes SET status = 'failed'; UPDATE write_positions SET status = 'written';",
        )
        .unwrap();
        let said = refusal(&conn, &config, "unit1");
        assert!(
            said.contains("a failed write that reached volume"),
            "{said}"
        );

        assert!(matches!(
            plan_remove(&conn, &config, "nobody"),
            Err(TapectlError::UnitNotFound(_))
        ));
    }

    /// A write that put nothing on tape is refused like any other, and the
    /// refusal names the commands that end it, which do: the session given up
    /// where it is still open, its version deleted, then the removal. A write
    /// that reached the tape, or anything else beside it, has none.
    #[test]
    fn a_write_that_put_nothing_on_tape_names_the_way_on() {
        const ABORT: &str = "\n  tapectl volume abort L-1";
        const DELETE: &str = "\n  tapectl snapshot delete unit1 --version 2 --force\n  \
                              tapectl unit remove unit1";
        let dir = tempfile::tempdir().unwrap();
        let (conn, config) = (catalog(), config(dir.path()));
        seed(&conn, dir.path(), 1);
        conn.execute_batch("UPDATE write_positions SET status = 'pending'")
            .unwrap();
        for (status, abort) in [("planned", true), ("interrupted", true), ("aborted", false)] {
            conn.execute("UPDATE writes SET status = ?1", [status])
                .unwrap();
            let said = refusal(&conn, &config, "unit1");
            assert!(said.ends_with(DELETE), "{status}: {said}");
            assert_eq!(said.contains(ABORT), abort, "{status}: {said}");
        }
        for (status, slice) in [("aborted", "written"), ("completed", "written")] {
            conn.execute("UPDATE writes SET status = ?1", [status])
                .unwrap();
            conn.execute("UPDATE write_positions SET status = ?1", [slice])
                .unwrap();
            let said = refusal(&conn, &config, "unit1");
            assert!(!said.contains("way on"), "{status}: {said}");
        }

        // As it says.
        conn.execute_batch(
            "UPDATE writes SET status = 'planned'; UPDATE write_positions SET status = 'pending'",
        )
        .unwrap();
        crate::volume::write::volume_abort(&conn, "L-1", true).unwrap();
        let delete = super::super::snapshot::plan_delete(&conn, "unit1", 2, true).unwrap();
        super::super::snapshot::apply_delete(&conn, delete).unwrap();
        let plan = plan_remove(&conn, &config, "unit1").unwrap();
        done(apply_remove(&conn, &config, &plan).unwrap());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM units", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    /// A volume a rebuild marked as holding other content under the unit's
    /// version holds the unit, though no `writes` row says so. The mark has
    /// two ends, so the refusal is no dead end: the volume given up (`volume
    /// retire`), after which the unit is taken; or a rebuild of the tape that
    /// finds the version the same, which records the tape's write, and that
    /// then holds the unit by itself.
    #[test]
    fn a_volume_marked_with_another_version_of_the_unit_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, config) = (catalog(), config(dir.path()));
        seed(&conn, dir.path(), 1);
        conn.execute_batch(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                  VALUES ('L-9', 'lto', 'lto0', 1000, 'sealed');",
        )
        .unwrap();
        crate::volume::rebuild::mark_for_test(&conn, "L-9", "differ");
        assert!(
            plan_remove(&conn, &config, "unit1").is_ok(),
            "control: the mark is another unit's"
        );
        conn.execute(
            "UPDATE units SET uuid = 'uuid-other' WHERE name = 'unit1'",
            [],
        )
        .unwrap();
        let said = refusal(&conn, &config, "unit1");
        assert!(
            said.contains("v3: volume \"L-9\" holds a version") && said.contains("tapectl audit"),
            "{said}"
        );
        conn.execute(
            "UPDATE volumes SET status = 'retired' WHERE label = 'L-9'",
            [],
        )
        .unwrap();
        plan_remove(&conn, &config, "unit1").unwrap();
    }

    /// A write, or another snapshot, made while the question waited: refused
    /// inside the transaction, with nothing changed.
    #[test]
    fn what_changed_while_the_question_waited_is_not_removed() {
        for (change, says) in [
            ("UPDATE writes SET status = 'completed'", "\"L-1\""),
            (
                "INSERT INTO snapshots (unit_id, version, status, source_path)
                 VALUES (1, 3, 'created', '/s')",
                "other snapshots",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("tapectl.db");
            let conn = crate::db::open(&db).unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 't', 0, 'active');
                 INSERT INTO tags (id, name) VALUES (1, 'tag');
                 INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes,
                                      status)
                      VALUES (1, 'L-1', 'lto', 'lto0', 1000, 'sealed');
                 INSERT INTO verification_sessions (id, volume_id) VALUES (1, 1);
                 INSERT INTO pending_rewrites (id, source_volume_id, destination_label, consent,
                                               finished_at, outcome)
                      VALUES (1, 1, 'L-2', 'copies_elsewhere', '2026-01-01', 'abandoned');",
            )
            .unwrap();
            let config = config(dir.path());
            let file = seed(&conn, dir.path(), 1);
            let plan = plan_remove(&conn, &config, "unit1").unwrap();
            super::super::BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    crate::db::open(&db).unwrap().execute(change, []).unwrap();
                }))
            });
            let Commit::FloorMoved(e) = apply_remove(&conn, &config, &plan).unwrap() else {
                panic!("removed over: {change}");
            };
            let said = e.to_string();
            assert!(
                said.contains("Nothing was changed") && said.contains(says),
                "{said}"
            );
            assert!(file.exists());
            let units: i64 = conn
                .query_row("SELECT COUNT(*) FROM units", [], |r| r.get(0))
                .unwrap();
            assert_eq!(units, 1);
        }
    }

    /// A staged file that is not there, or cannot be looked at, may be on a
    /// disk that is not mounted: refused by name, with both ways on. A set the
    /// catalog holds as cleaned claims no file.
    #[test]
    fn a_staged_file_that_is_not_there_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let away = dir.path().join("away");
        std::fs::create_dir(&staging).unwrap();
        let (conn, config) = (catalog(), config(&staging));
        let file = seed(&conn, &staging, 1);
        assert_eq!(
            plan_remove(&conn, &config, "unit1").unwrap().staged.len(),
            1,
            "control: the file is there"
        );

        std::fs::rename(&staging, &away).unwrap();
        let said = refusal(&conn, &config, "unit1");
        for part in [
            &format!(
                "1 staged file the catalog holds for it is not there: {}",
                file.display()
            ),
            "mount it",
            "tapectl stage clean --unit unit1 --version 2 --force",
            "`tapectl unit remove unit1`",
        ] {
            assert!(said.contains(part), "{part:?} in: {said}");
        }
        // Not a missing file: the look itself failed.
        std::fs::write(&staging, "a file where the directory was").unwrap();
        let said = refusal(&conn, &config, "unit1");
        assert!(
            said.contains("cannot be looked at (") && said.contains(&*file.to_string_lossy()),
            "{said}"
        );
        std::fs::remove_file(&staging).unwrap();

        conn.execute_batch(
            "UPDATE stage_sets SET status = 'cleaned'; UPDATE stage_slices SET staging_path = NULL;",
        )
        .unwrap();
        assert!(plan_remove(&conn, &config, "unit1")
            .unwrap()
            .staged
            .is_empty());
    }

    /// A `stage create` of the unit running now, in another process, holds it.
    #[test]
    fn a_running_stage_holds_the_unit() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tapectl.db");
        let conn = crate::db::open(&db).unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 't', 0, 'active');
             INSERT INTO units (id, uuid, name, tenant_id) VALUES (1, 'u', 'unit1', 1);
             INSERT INTO snapshots (id, unit_id, version, source_path) VALUES (1, 1, 1, '/s');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size)
                  VALUES (1, 1, 'staging', 1);",
        )
        .unwrap();
        let config = config(dir.path());
        let lock = crate::staging::lock::acquire(&db, 1).unwrap();
        let said = refusal(&conn, &config, "unit1");
        assert!(said.contains("a stage of it is running now"), "{said}");
        drop(lock);
        plan_remove(&conn, &config, "unit1").unwrap();
    }
}
