//! Whether a unit's tenancy agrees in the three places it is recorded
//! (#383): `units.tenant_id` (the catalog, the authority — ADR-0012,
//! 2026-10-07 item 24), the `tenant` in the unit's `.tapectl-unit.toml`, and
//! each written stage set's recipient list (`stage_sets.key_fingerprints`).
//!
//! Nothing reconciled them. `tenant reassign` moves only the catalog row; the
//! tapes already written stay encrypted to the old tenant's keys (plus the
//! operator's and the escrow's, which is why tapectl's own restore and a DR
//! rebuild still work), and the dotfile kept the old name until the reassign
//! rewrote it. This module answers, advisorily, where the three disagree, and
//! names each disagreement; `audit`'s `tenancy` check is its reader. It
//! reads the recorded recipient list and the dotfile only: no tape, no key
//! material, no format change.
//!
//! **Readable by the owning tenant** means the recorded list names any key
//! the unit's current tenant holds, active or retired: a retired key still
//! opens what it was a recipient of. A list that is absent (a rebuilt row
//! whose tape carried none, or a pre-escrow row) or unreadable is not a
//! tenancy disagreement: `escrow_coverage` already names it, in words that
//! say what to do about it, and this check does not report it twice.
//!
//! **A tenant the catalog holds no key for is not judged either**, as
//! `policy::escrow` answers "unknown" rather than "gap" when it could not
//! have known. `catalog rebuild` files units under tenants it creates with
//! no `encryption_keys` rows (the tape carries recipients, not whose they
//! are), while each stage set comes back with its recipient list: "the
//! catalog lists none of this tenant's keys" is then not "this tenant cannot
//! open the copy", and naming every copy in the archive as one to re-stage
//! would be the wrong action, and an expensive one. `key import` of the
//! tenant's public key is what makes its copies judgeable. A tenant holding
//! only some of its keys (a partial import) is still judged, and `audit`'s
//! action names `key import` first.
//!
//! The volume filter is [`crate::policy::coverage::in_service`] and
//! `encrypted = 1`, as for escrow coverage's reporting scopes
//! (`policy::escrow`): the question is about bytes tapectl still accounts
//! for, and a stage set written in the clear is `encryption`'s finding.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{params, Connection};

use crate::db::models::Unit;
use crate::error::Result;

/// One place a unit's tenancy disagrees with the catalog's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disagreement {
    /// The unit's dotfile names another tenant than the catalog does.
    Dotfile {
        /// The dotfile's path.
        path: String,
        /// The tenant the dotfile names.
        dotfile_tenant: String,
    },
    /// A written stage set none of the owning tenant's keys can open.
    StageSet {
        stage_set_id: i64,
        version: i64,
        volume_label: String,
    },
}

/// Does the recorded recipient list `fingerprints` (a JSON array of age
/// recipients, as `stage create` writes it) name any of `tenant_keys`?
/// `None` when the list is absent or unreadable, or when `tenant_keys` is
/// empty (the catalog holds no key for the tenant: a rebuilt one before
/// `key import`): not this check's to judge (see the module header).
pub fn readable_by(fingerprints: Option<&str>, tenant_keys: &[String]) -> Option<bool> {
    if tenant_keys.is_empty() {
        return None;
    }
    let keys: Vec<String> = serde_json::from_str(fingerprints?).ok()?;
    Some(keys.iter().any(|k| tenant_keys.contains(k)))
}

/// Every public key `tenant_id` holds, active or retired.
pub fn tenant_public_keys(conn: &Connection, tenant_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT public_key FROM encryption_keys WHERE tenant_id = ?1")?;
    let keys = stmt
        .query_map(params![tenant_id], |r| r.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(keys)
}

/// A written stage set: `(stage_set_id, version, volume_label,
/// key_fingerprints)`.
pub type WrittenSet = (i64, i64, String, Option<String>);

/// The written stage sets (completed writes on in-service volumes,
/// encrypted, and `range` writes, whose slices are on the volume too: #478)
/// of `unit_id`, or of every unit when `None`, keyed by unit, in volume
/// order: one statement whatever the unit count, so `audit` reads them once
/// for all units (`tests/catalog_budget.rs`).
pub fn written_stage_sets(
    conn: &Connection,
    unit_id: Option<i64>,
) -> Result<BTreeMap<i64, Vec<WrittenSet>>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT s.unit_id, ss.id, s.version, v.label, ss.key_fingerprints
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN volumes v ON v.id = w.volume_id
         WHERE {holds_w} AND ss.encrypted = 1 AND {}
           AND (?1 IS NULL OR s.unit_id = ?1)
         ORDER BY v.label, ss.id",
        crate::policy::coverage::in_service("v"),
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let mut out: BTreeMap<i64, Vec<WrittenSet>> = BTreeMap::new();
    for row in stmt.query_map(params![unit_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ),
        ))
    })? {
        let (unit, set) = row?;
        out.entry(unit).or_default().push(set);
    }
    Ok(out)
}

/// Whether one of the sets of [`written_stage_sets`] is sealed to
/// `public_key`, or may be: a rebuild without the operator's or the escrow
/// key leaves a set's recipients unrecorded, and that is not "no".
pub fn a_tape_may_be_sealed_to(written: &BTreeMap<i64, Vec<WrittenSet>>, public_key: &str) -> bool {
    let key = [public_key.to_string()];
    written
        .values()
        .flatten()
        .any(|(.., fps)| readable_by(fps.as_deref(), &key) != Some(false))
}

/// Those of `written` that none of `tenant_keys` can open, as
/// `(stage_set_id, version, volume_label)`.
fn unreadable(written: &[WrittenSet], tenant_keys: &[String]) -> Vec<(i64, i64, String)> {
    written
        .iter()
        .filter(|(.., fps)| readable_by(fps.as_deref(), tenant_keys) == Some(false))
        .map(|(id, version, label, _)| (*id, *version, label.clone()))
        .collect()
}

/// The written stage sets of `unit_id` (completed and `range` writes on
/// in-service volumes, encrypted) that none of `tenant_keys` can open, as
/// `(stage_set_id, version, volume_label)`, in volume order.
pub fn unreadable_stage_sets(
    conn: &Connection,
    unit_id: i64,
    tenant_keys: &[String],
) -> Result<Vec<(i64, i64, String)>> {
    let written = written_stage_sets(conn, Some(unit_id))?;
    Ok(written
        .get(&unit_id)
        .map(|w| unreadable(w, tenant_keys))
        .unwrap_or_default())
}

/// How many written copies of `from_tenant`'s units none of `to_tenant`'s
/// keys opens: what a `tenant reassign` from one to the other leaves its
/// destination unable to read (#383). `None` when the catalog holds no key
/// for `to_tenant` (a rebuilt tenant before `key import`): not judged, as
/// [`readable_by`] says.
pub fn copies_unreadable_after_reassign(
    conn: &Connection,
    from_tenant: i64,
    to_tenant: i64,
) -> Result<Option<usize>> {
    let keys = tenant_public_keys(conn, to_tenant)?;
    if keys.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare("SELECT id FROM units WHERE tenant_id = ?1")?;
    let units = stmt
        .query_map(params![from_tenant], |r| r.get::<_, i64>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut n = 0;
    for unit_id in units {
        n += unreadable_stage_sets(conn, unit_id, &keys)?.len();
    }
    Ok(Some(n))
}

/// A staged set with slices still to write (ADR-0012 item 365, Q20): what
/// `key rotate` and `tenant reassign` name, since a later write puts its
/// slices on tape encrypted to the recipients it was staged for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSet {
    pub unit: String,
    pub version: i64,
    pub stage_set_id: i64,
    /// Its `stage create` is still running.
    pub running: bool,
}

/// The encrypted stage sets of `tenant_id`'s units (every tenant's when
/// `None`) that are staging, or staged with a slice not yet released, with
/// their recipient lists. One that is staging counts from its first moment
/// (C-3): its row holds its recipients, and its slices are still to come. A
/// staging that died is `failed` from the next open on
/// (`db::recover_orphaned_sessions`).
fn staged_sets_of(
    conn: &Connection,
    tenant_id: Option<i64>,
) -> Result<Vec<(StagedSet, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT u.name, sn.version, ss.id, ss.key_fingerprints, ss.status = 'staging'
         FROM stage_sets ss
         JOIN snapshots sn ON sn.id = ss.snapshot_id
         JOIN units u ON u.id = sn.unit_id
         WHERE (?1 IS NULL OR u.tenant_id = ?1)
           AND ss.encrypted = 1
           AND (ss.status = 'staging'
                OR (ss.status = 'staged'
                    AND EXISTS (SELECT 1 FROM stage_slices sl
                                WHERE sl.stage_set_id = ss.id AND sl.released_at IS NULL)))
         ORDER BY u.name, sn.version, ss.id",
    )?;
    let rows = stmt
        .query_map(params![tenant_id], |r| {
            Ok((
                StagedSet {
                    unit: r.get(0)?,
                    version: r.get(1)?,
                    stage_set_id: r.get(2)?,
                    running: r.get(4)?,
                },
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// `key rotate` (ADR-0012 item 365, Q20, review 15 B6-3): the staged sets
/// whose recipients include one of `keys`, the keys being retired, of any
/// tenant's units (the operator's keys are every set's recipients).
/// Rotating does not re-encrypt them: written later, their slices still
/// open with those keys.
pub fn staged_sets_sealed_to(conn: &Connection, keys: &[String]) -> Result<Vec<StagedSet>> {
    Ok(staged_sets_of(conn, None)?
        .into_iter()
        .filter(|(_, fps)| {
            fps.as_deref()
                .and_then(|f| serde_json::from_str::<Vec<String>>(f).ok())
                .is_some_and(|list| list.iter().any(|k| keys.contains(k)))
        })
        .map(|(set, _)| set)
        .collect())
}

/// `tenant reassign` (ADR-0012 item 365, Q20, review 15 B8-2): the staged
/// sets of `from_tenant`'s units none of `to_tenant`'s keys opens, as
/// [`copies_unreadable_after_reassign`] judges written copies; `None` when
/// the catalog holds no key for `to_tenant` (not judged).
pub fn staged_sets_unreadable_after_reassign(
    conn: &Connection,
    from_tenant: i64,
    to_tenant: i64,
) -> Result<Option<Vec<StagedSet>>> {
    let keys = tenant_public_keys(conn, to_tenant)?;
    if keys.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        staged_sets_of(conn, Some(from_tenant))?
            .into_iter()
            .filter(|(_, fps)| readable_by(fps.as_deref(), &keys) == Some(false))
            .map(|(set, _)| set)
            .collect(),
    ))
}

/// The JSON of [`StagedSet`]s: `affected_staged_sets` in `key rotate` and
/// `tenant reassign` (ADR-0012 item 365, Q20).
pub fn staged_sets_json(sets: &[StagedSet]) -> serde_json::Value {
    serde_json::Value::Array(
        sets.iter()
            .map(|s| {
                serde_json::json!({"unit": s.unit, "version": s.version,
                                   "stage_set_id": s.stage_set_id})
            })
            .collect(),
    )
}

/// Why the version of a staged set may not be staged again, or `None` where
/// its source is as `stage create` would want it: looked at in the folder the
/// version records, by metadata alone. A folder or a file that cannot be
/// looked at is a reason too, since what hangs on the answer is deleting the
/// slices there are. [`super::only_copy`] asks it of every other command that
/// deletes a staged slice.
pub(crate) fn why_not_staged_again(conn: &Connection, set: &StagedSet) -> Result<Option<String>> {
    let (status, snapshot_id, source): (String, i64, String) = conn.query_row(
        "SELECT u.status, sn.id, sn.source_path
         FROM stage_sets ss
         JOIN snapshots sn ON sn.id = ss.snapshot_id
         JOIN units u ON u.id = sn.unit_id
         WHERE ss.id = ?1",
        params![set.stage_set_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if status == "tape_only" {
        return Ok(Some(
            "the unit is tape-only, so its source may be gone".to_string(),
        ));
    }
    if !Path::new(&source).is_dir() {
        return Ok(Some(format!(
            "its source folder is not there to read: {source}"
        )));
    }
    if status != "active" {
        return Ok(Some(format!("the unit is marked {status}")));
    }
    let word = crate::unit::shell_word(&set.unit);
    let changed = crate::staging::validate::first_change(conn, snapshot_id, &source)?;
    Ok(changed.map(|what| {
        format!(
            "its source is no longer as v{} recorded it ({what}). `tapectl snapshot create \
             {word}`, then `tapectl stage create {word}`, stages what is there now",
            set.version
        )
    }))
}

/// The text lines naming [`StagedSet`]s and what to do about each: `why`
/// says what the old recipients are. Where the version can be staged again,
/// the two commands that seal it to the recipients a write would use now.
/// Where it may not be, its slices may be the only copy: they are to be
/// written as they are, never cleaned. One still being staged is said apart:
/// it has to finish first. It reads the sources, so call it outside any
/// transaction.
pub fn staged_sets_lines(conn: &Connection, sets: &[StagedSet], why: &str) -> Result<Vec<String>> {
    let mut again: [Vec<&StagedSet>; 2] = Default::default();
    let mut keep: [Vec<(&StagedSet, String)>; 2] = Default::default();
    for s in sets {
        match why_not_staged_again(conn, s)? {
            None => again[usize::from(s.running)].push(s),
            Some(reason) => keep[usize::from(s.running)].push((s, reason)),
        }
    }
    let [staged, running] = again;
    let them = |sets: &[&StagedSet]| if sets.len() == 1 { "it" } else { "them" };
    let count = |n: usize| crate::render::plural(n as i64, "set", "sets");
    let restage = |s: &&StagedSet| {
        let (word, v) = (crate::unit::shell_word(&s.unit), s.version);
        format!(
            "  {} v{v}: `tapectl stage clean --unit {word} --version {v} --force`, then \
             `tapectl stage create {word} --version {v}`",
            s.unit
        )
    };
    let mut lines = Vec::new();
    if !staged.is_empty() {
        lines.push(format!(
            "{} still staged {why}; a write puts {} on tape as staged. To re-stage one to the \
             recipients a write would use now:",
            count(staged.len()),
            them(&staged)
        ));
        lines.extend(staged.iter().map(restage));
    }
    if !running.is_empty() {
        lines.push(format!(
            "{} being staged now, {why}; a write puts {} on tape as staged. Let the staging \
             finish, then re-stage one to the recipients a write would use now:",
            count(running.len()),
            them(&running)
        ));
        lines.extend(running.iter().map(restage));
    }
    for (kept, state, first) in [
        (&keep[0], "still staged", ""),
        (
            &keep[1],
            "being staged now,",
            "let the staging finish, then ",
        ),
    ] {
        if kept.is_empty() {
            continue;
        }
        let (its, version, it, was) = match kept.len() {
            1 => ("its", "version", "it", "it was"),
            _ => ("their", "versions", "them", "they were"),
        };
        lines.push(format!(
            "{} {state} {why}, and {its} {version} may not be stageable again, so {its} slices \
             may be the only copy. Do not clean {it}: {first}write {it} to tape as staged \
             (`tapectl volume write <LABEL>`); the keys {was} staged for still open {it}:",
            count(kept.len())
        ));
        lines.extend(
            kept.iter()
                .map(|(s, reason)| format!("  {} v{}: {reason}", s.unit, s.version)),
        );
    }
    Ok(lines)
}

/// The tenant the unit's dotfile names, with the dotfile's path, when the
/// unit has a directory and a dotfile that reads. A unit with no dotfile
/// (`dotfiles = false` collections) or an unreadable one has nothing to
/// compare here; an unreadable dotfile is named by the commands that read
/// it.
fn dotfile_tenant(unit: &Unit) -> Option<(String, String)> {
    let dir = unit.current_path.as_deref()?;
    let path = Path::new(dir).join(crate::unit::dotfile::UNIT_DOTFILE);
    if !path.is_file() {
        return None;
    }
    let df = crate::unit::dotfile::read_dotfile(&path).ok()?;
    Some((path.display().to_string(), df.tenant))
}

/// Every tenant's name and public keys, by id: what [`disagreements`]
/// judges against, read once for a whole audit rather than per unit (two
/// statements, whatever the unit count; `tests/catalog_budget.rs`).
pub fn tenant_directory(conn: &Connection) -> Result<BTreeMap<i64, (String, Vec<String>)>> {
    let mut out: BTreeMap<i64, (String, Vec<String>)> = BTreeMap::new();
    let mut stmt = conn.prepare("SELECT id, name FROM tenants")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (id, name) = row?;
        out.insert(id, (name, Vec::new()));
    }
    let mut stmt = conn
        .prepare("SELECT tenant_id, public_key FROM encryption_keys WHERE tenant_id IS NOT NULL")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (id, key) = row?;
        if let Some((_, keys)) = out.get_mut(&id) {
            keys.push(key);
        }
    }
    Ok(out)
}

/// Every place `unit`'s tenancy disagrees with `units.tenant_id`: its
/// dotfile (an `active` unit only: the directory of a `tape_only` or
/// `missing` unit is not the unit's to read), then each written stage set
/// the owning tenant cannot open. `tenant_name` and `keys` are the owning
/// tenant's, from [`tenant_directory`]; `written` is the unit's own entry
/// from [`written_stage_sets`]. Neither is read here, so an audit judges
/// every unit from two whole-catalog reads.
pub fn disagreements(
    unit: &Unit,
    tenant_name: &str,
    keys: &[String],
    written: &[WrittenSet],
) -> Vec<Disagreement> {
    let mut out = Vec::new();
    if unit.status == "active" {
        if let Some((path, dotfile_tenant)) = dotfile_tenant(unit) {
            if dotfile_tenant != *tenant_name {
                out.push(Disagreement::Dotfile {
                    path,
                    dotfile_tenant,
                });
            }
        }
    }
    for (stage_set_id, version, volume_label) in unreadable(written, keys) {
        out.push(Disagreement::StageSet {
            stage_set_id,
            version,
            volume_label,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge(conn: &Connection, unit: &Unit) -> Vec<Disagreement> {
        let tenants = tenant_directory(conn).unwrap();
        let (name, keys) = &tenants[&unit.tenant_id];
        let written = written_stage_sets(conn, None).unwrap();
        let mine = written.get(&unit.id).map(Vec::as_slice).unwrap_or_default();
        disagreements(unit, name, keys, mine)
    }

    #[test]
    fn a_list_naming_any_tenant_key_is_readable() {
        let keys = vec!["age1old".to_string(), "age1new".to_string()];
        assert_eq!(
            readable_by(Some(r#"["age1op","age1old","age1escrow"]"#), &keys),
            Some(true)
        );
        assert_eq!(
            readable_by(Some(r#"["age1op","age1other","age1escrow"]"#), &keys),
            Some(false)
        );
        assert_eq!(readable_by(None, &keys), None, "absent: not judged");
        assert_eq!(readable_by(Some("not json"), &keys), None);
        assert_eq!(
            readable_by(Some(r#"["age1old"]"#), &[]),
            None,
            "a tenant the catalog holds no key for (a rebuilt catalog): not judged"
        );
    }

    /// ADR-0012 item 365 (Q20, review 15 B6-3, B8-2): the staged sets with
    /// slices still to write, of a tenant's units, that name a key (`key
    /// rotate`'s retired keys), and those none of another tenant's keys
    /// opens (`tenant reassign`'s destination). A set whose slices were all
    /// released, a written copy's set and a cleaned one are not listed.
    #[test]
    fn the_staged_sets_a_rotate_or_a_reassign_leaves_behind_are_listed() {
        let conn = crate::db::open_memory().unwrap();
        for (name, key) in [("acme", "age1acme"), ("other", "age1other"), ("bare", "")] {
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![name],
            )
            .unwrap();
            if !key.is_empty() {
                conn.execute(
                    "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key)
                     VALUES (last_insert_rowid(), ?1, ?1, ?2)",
                    params![name, key],
                )
                .unwrap();
            }
        }
        let id = |name: &str| -> i64 {
            conn.query_row(
                "SELECT id FROM tenants WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap()
        };
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, status) VALUES ('u', 'photos', ?1, 'active')",
            params![id("acme")],
        )
        .unwrap();
        let unit = conn.last_insert_rowid();
        let set = |version: i64, status: &str, list: &str, released: bool| -> i64 {
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, ?2, 'full', 'current', '/src')",
                params![unit, version],
            )
            .unwrap();
            let snap = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
                 VALUES (?1, ?2, 524288, 1, ?3)",
                params![snap, status, list],
            )
            .unwrap();
            let ss = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                    sha256_plain, sha256_encrypted, released_at)
                 VALUES (?1, 1, 1, 1, 'p', 'e', CASE WHEN ?2 THEN datetime('now') END)",
                params![ss, released],
            )
            .unwrap();
            ss
        };
        let v1 = set(1, "staged", r#"["age1acme","age1op"]"#, false);
        let _released = set(2, "staged", r#"["age1acme","age1op"]"#, true);
        let _cleaned = set(3, "cleaned", r#"["age1acme","age1op"]"#, false);
        let v4 = set(4, "staged", r#"["age1acme","age1other","age1op"]"#, false);

        let rotated = staged_sets_sealed_to(&conn, &["age1acme".to_string()]).unwrap();
        assert_eq!(
            rotated,
            [
                StagedSet {
                    unit: "photos".into(),
                    version: 1,
                    stage_set_id: v1,
                    running: false,
                },
                StagedSet {
                    unit: "photos".into(),
                    version: 4,
                    stage_set_id: v4,
                    running: false,
                },
            ]
        );
        assert!(staged_sets_sealed_to(&conn, &["age1gone".to_string()])
            .unwrap()
            .is_empty());

        let reassigned =
            staged_sets_unreadable_after_reassign(&conn, id("acme"), id("other")).unwrap();
        assert_eq!(
            reassigned,
            Some(vec![StagedSet {
                unit: "photos".into(),
                version: 1,
                stage_set_id: v1,
                running: false,
            }]),
            "only the set none of other's keys opens"
        );
        assert_eq!(
            staged_sets_unreadable_after_reassign(&conn, id("acme"), id("bare")).unwrap(),
            None,
            "a destination the catalog holds no key for is not judged"
        );
    }

    /// What a reassign from `acme` to `other` leaves `other` unable to
    /// open: the sealed copy encrypted to acme's key only.
    #[test]
    fn a_reassign_counts_the_copies_the_destination_cannot_open() {
        let conn = crate::db::open_memory().unwrap();
        for (name, key) in [("acme", "age1acme"), ("other", "age1other")] {
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![name],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key)
                 VALUES (last_insert_rowid(), ?1, ?1, ?2)",
                params![name, key],
            )
            .unwrap();
        }
        let id = |name: &str| -> i64 {
            conn.query_row(
                "SELECT id FROM tenants WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap()
        };
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, status) VALUES ('u', 'one', ?1, 'active')",
            params![id("acme")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (last_insert_rowid(), 1, 'full', 'current', '/src')",
            [],
        )
        .unwrap();
        let snap = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('V1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let vol = conn.last_insert_rowid();
        let write = |list: &str| {
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
                 VALUES (?1, 'staged', 524288, 1, ?2)",
                params![snap, list],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (last_insert_rowid(), ?1, ?2, 'completed')",
                params![snap, vol],
            )
            .unwrap();
        };
        write(r#"["age1acme","age1op"]"#);
        assert_eq!(
            copies_unreadable_after_reassign(&conn, id("acme"), id("other")).unwrap(),
            Some(1)
        );
        assert_eq!(
            copies_unreadable_after_reassign(&conn, id("acme"), id("acme")).unwrap(),
            Some(0)
        );
        write(r#"["age1acme","age1other","age1op"]"#);
        assert_eq!(
            copies_unreadable_after_reassign(&conn, id("acme"), id("other")).unwrap(),
            Some(1),
            "only the copy encrypted without other's key"
        );

        // #478: a range of a spannable set is on its volume too, encrypted
        // to its set's list, so it counts as a written copy here.
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
             VALUES (?1, 'staged', 524288, 1, '[\"age1acme\",\"age1op\"]')",
            params![snap],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (last_insert_rowid(), ?1, ?2, 'range')",
            params![snap, vol],
        )
        .unwrap();
        assert_eq!(
            copies_unreadable_after_reassign(&conn, id("acme"), id("other")).unwrap(),
            Some(2),
            "a range other cannot open is a copy it cannot open"
        );

        // A destination the catalog holds no key for (a rebuilt tenant
        // before `key import`) is not judged: not "0", not "every copy".
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('keyless', 0, 'active')",
            [],
        )
        .unwrap();
        assert_eq!(
            copies_unreadable_after_reassign(&conn, id("acme"), id("keyless")).unwrap(),
            None
        );
    }

    /// An active unit whose dotfile names another tenant than the catalog
    /// is a disagreement; once the dotfile is corrected it is not, and a
    /// `missing` unit's directory is never read.
    #[test]
    fn a_dotfile_naming_another_tenant_disagrees() {
        let conn = crate::db::open_memory().unwrap();
        for name in ["alice", "bob"] {
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![name],
            )
            .unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('u-1', 'one', (SELECT id FROM tenants WHERE name = 'bob'), ?1, 'active')",
            params![dir],
        )
        .unwrap();
        let mut df = crate::unit::dotfile::UnitDotfile {
            uuid: "u-1".into(),
            name: "one".into(),
            created: "2026-01-01T00:00:00Z".into(),
            tags: vec![],
            tenant: "alice".into(),
            archive_set: None,
            checksum_mode: None,
            compression: None,
            compression_level: None,
            slice_size: None,
            warehouse_copies: None,
            copies_at: None,
            exclude_patterns: vec![],
        };
        let path = tmp.path().join(crate::unit::dotfile::UNIT_DOTFILE);
        crate::unit::dotfile::write_dotfile(&path, &df).unwrap();
        let unit = crate::db::queries::get_unit_by_name(&conn, "one")
            .unwrap()
            .unwrap();

        assert_eq!(
            judge(&conn, &unit),
            vec![Disagreement::Dotfile {
                path: path.display().to_string(),
                dotfile_tenant: "alice".into(),
            }]
        );

        let missing = Unit {
            status: "missing".into(),
            ..unit.clone()
        };
        assert!(judge(&conn, &missing).is_empty());

        df.tenant = "bob".into();
        crate::unit::dotfile::write_dotfile(&path, &df).unwrap();
        assert!(judge(&conn, &unit).is_empty());
    }
}
