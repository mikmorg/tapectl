//! The `snapshot mark-reclaimable` precondition set, extracted so that
//! the destructive gate and the advisory `report reclaimable` surface
//! can never disagree about which snapshots are releasable.
//!
//! Issue #90 (as re-scoped): the arithmetic in `report
//! compaction-candidates` was never wrong — `reclaimable` is the sole,
//! manual demotion (CONTEXT.md **Current**), so every `current` snapshot
//! is genuinely live until an operator releases it. What is missing is
//! *discoverability*: superseded versions pile up silently because
//! nothing ever prompts the operator to release them.
//!
//! `report reclaimable` is that prompt. For it to be safe it must list
//! exactly what `snapshot mark-reclaimable` would accept — a report that
//! advertises a release the gate then refuses is the same
//! two-paths-disagree failure class this codebase has already hit in
//! #33, #36, #48, #49 and #89. So the preconditions live here, once, and
//! both callers go through [`assess`].

use rusqlite::{params, Connection, OptionalExtension};

use crate::config::Config;
use crate::db::marks::UnsettledImports;
use crate::db::models::Unit;
use crate::error::Result;

/// The outcome of the precondition set for one snapshot.
///
/// Consent is deliberately not modelled: the report must describe the
/// ordinary path, or it would list cases that need `--force` (advance
/// ADR-0008 Tier-2 consent) as releasable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReclaimVerdict {
    /// Every precondition passes; `snapshot mark-reclaimable` will accept.
    Releasable {
        superseding_version: i64,
        freeable_bytes: i64,
    },
    /// A precondition fails. `reason` is the fact the gate puts to the
    /// operator at its consent prompt (issue #348: `snapshot
    /// mark-reclaimable` asks through `cli::consent::confirm`, which says
    /// how to confirm — the reason itself is only the shortfall).
    ///
    /// `freeable_bytes` is carried here too, and is the same number the
    /// `Releasable` arm would report. A blocked candidate is the one an
    /// operator most needs the figure for: it is what clearing the
    /// blocker would buy back. Reporting a hard 0 on these rows would
    /// say the opposite.
    Blocked {
        superseding_version: Option<i64>,
        freeable_bytes: i64,
        reason: String,
    },
}

/// One supersedable snapshot: a `current` snapshot of `unit_name` that a
/// higher-versioned `current` snapshot of the same unit supersedes.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub unit_name: String,
    pub version: i64,
    pub verdict: ReclaimVerdict,
}

/// Assess whether `version` of `unit` may be marked reclaimable without
/// consent.
///
/// The message text of every [`ReclaimVerdict::Blocked`] is the gate's
/// own fact, verbatim: `snapshot_mark_reclaimable` puts it to the operator
/// at the consent gate, and the report prints it as the blocker. One
/// string, one meaning, in both places.
///
/// `policy::resolve` is called here rather than passed in — it reads the
/// unit's dotfile from disk, so a caller resolving separately could
/// diverge from the gate on exactly the axis this function exists to
/// pin down.
pub fn assess(
    conn: &Connection,
    config: &Config,
    unit: &Unit,
    version: i64,
) -> Result<ReclaimVerdict> {
    // The candidate's own bytes, resolved once for every return path.
    // No row is not an error: `assess` is public API, and a version that
    // does not exist is not an error condition it should invent -- it has
    // nothing to free. (The gate rejects a missing version with its own
    // message before ever calling here, and `candidates` only ever passes
    // rows it just read.) Any other failure is the catalog's, and is
    // returned as one (T14).
    let freeable = match conn
        .query_row(
            "SELECT id FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, version],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        Some(snap_id) => freeable_bytes(conn, snap_id)?,
        None => 0,
    };

    // Precondition 1: A superseding snapshot must exist and be current
    let superseding: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, version FROM snapshots
             WHERE unit_id = ?1 AND version > ?2 AND status = 'current'
             ORDER BY version DESC LIMIT 1",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let superseding = match superseding {
        Some(s) => s,
        None => {
            return Ok(ReclaimVerdict::Blocked {
                superseding_version: None,
                freeable_bytes: freeable,
                reason: format!("no superseding current snapshot exists for v{version}"),
            })
        }
    };
    let import = unsettled_import(conn)?;
    superseding_verdict(conn, config, unit, superseding, freeable, import.as_ref())
}

fn unsettled_import(conn: &Connection) -> Result<Option<UnsettledImports>> {
    Ok(UnsettledImports::of(&crate::db::marks::open(conn, None)?))
}

/// Preconditions 2 and on, for a release whose superseding snapshot is
/// `superseding` (`(id, version)`): whether that snapshot is covered as the
/// unit's policy requires. Nothing here depends on the version being
/// released — only on the unit and the snapshot that supersedes it — so
/// [`candidates`] asks once per unit, not once per superseded snapshot
/// (issue #417). `freeable` is carried into the verdict as given. `import`
/// is the import not settled, read once by the caller: with one, copies that
/// meet the policy may be on tapes given up since the backup was made, which
/// is a blocker beside whatever the policy finds short.
fn superseding_verdict(
    conn: &Connection,
    config: &Config,
    unit: &Unit,
    superseding: (i64, i64),
    freeable: i64,
    import: Option<&UnsettledImports>,
) -> Result<ReclaimVerdict> {
    let by_policy = verdict_by_policy(conn, config, unit, superseding, freeable)?;
    let doubt = match import {
        Some(import) => superseding_in_doubt(conn, unit, superseding.1, import)?,
        None => None,
    };
    Ok(match (by_policy, doubt) {
        (verdict, None) => verdict,
        (ReclaimVerdict::Releasable { .. }, Some(reason)) => ReclaimVerdict::Blocked {
            superseding_version: Some(superseding.1),
            freeable_bytes: freeable,
            reason,
        },
        (
            ReclaimVerdict::Blocked {
                superseding_version,
                freeable_bytes,
                reason,
            },
            Some(doubt),
        ) => ReclaimVerdict::Blocked {
            superseding_version,
            freeable_bytes,
            reason: format!("{reason}; and {doubt}"),
        },
    })
}

/// Why the superseding `version` may have no real copy while `import` is not
/// settled, with the way on, or `None`: when each of its copies is on a
/// volume that import brought back into service (coverage's own fact), or
/// when which volumes came back is not known.
fn superseding_in_doubt(
    conn: &Connection,
    unit: &Unit,
    version: i64,
    import: &UnsettledImports,
) -> Result<Option<String>> {
    let resting = super::coverage::copies_in_doubt(conn, unit.id)?
        .into_iter()
        .find(|c| c.version == version && c.every_copy);
    if let Some(c) = resting {
        let read = c
            .volumes
            .iter()
            .map(|(label, _)| {
                format!(
                    "tapectl volume verify {} --device <DEVICE>",
                    crate::unit::shell_word(label)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(Some(format!(
            "superseding v{version} has no copy but on what an import not settled brought back \
             into service: {}. Read it from there ({read}), then: tapectl db settle-import",
            crate::destructive::named_in_doubt(&c.volumes)
        )));
    }
    Ok(import.not_compared().then(|| {
        format!(
            "{}: the copies of superseding v{version} may be among them. Read those tapes \
             (tapectl catalog locate {} names them; tapectl volume verify <LABEL> --device \
             <DEVICE>), then: tapectl db settle-import",
            import.fact(),
            crate::unit::shell_word(&unit.name)
        )
    }))
}

/// [`superseding_verdict`] by the unit's policy alone.
fn verdict_by_policy(
    conn: &Connection,
    config: &Config,
    unit: &Unit,
    superseding: (i64, i64),
    freeable: i64,
) -> Result<ReclaimVerdict> {
    // Precondition 2: Superseding snapshot meets policy
    let resolved = super::resolve(conn, config, unit)?;
    // Precondition 3: tape-only units get multiplied COPY requirements —
    // the copy count and the copies at each named location, through the one
    // rule in `policy::coverage` (ADR-0012 2026-10-07 items 15 and 34,
    // 2026-10-12 items 43 and 46), which `audit` and `unit mark-tape-only`
    // ask too. `tape_only_note` names the CONFIGURED multiplier in the
    // refusal text (issue #215 finding 1: it once hardcoded "2x").
    //
    // Item 46: the multiplier never raises a count of distinct places. Until
    // it, this gate also asked a tape-only unit's superseding version for
    // (distinct named locations x multiplier) distinct places; that check
    // was removed, not merely unmultiplied — once every name holds its
    // copies (the check below), the distinct-place count is at least the
    // number of names, so an unmultiplied count OF NAMES could never bind.
    // `[defaults] min_locations` is a different number and does bind (issue
    // #425): it applies with no names at all, or one, so it is asked last,
    // as set, through the one predicate `audit`'s `location_count` and `unit
    // mark-tape-only` ask too.
    let required_copies =
        super::coverage::copy_floor(config, resolved.copy_floor_base(), &unit.status);
    let tape_only_note = super::coverage::tape_only_note(config, &unit.status);

    // ADR-0004 (issue #89): this query previously had no JOIN to
    // volumes at all, so it counted every completed write regardless
    // of whether the volume holding it had since been quarantined,
    // retired, erased, or reported missing. The shared eligibility
    // predicate re-qualifies at use time instead of trusting
    // write-time status forever.
    let scoped = super::coverage::CoverageQuery {
        scope: super::coverage::CoverageScope::Snapshot { id_expr: "?1" },
        exclude_volume: None,
    };
    let sql = format!("SELECT {}", super::coverage::copy_count_expr(&scoped));
    let copy_count: i64 = conn.query_row(&sql, params![superseding.0], |row| row.get(0))?;

    if copy_count < required_copies {
        return Ok(ReclaimVerdict::Blocked {
            superseding_version: Some(superseding.1),
            freeable_bytes: freeable,
            reason: format!(
                "superseding v{} has {copy_count} copies, needs {required_copies}{tape_only_note}",
                superseding.1,
            ),
        });
    }

    // Issue #348: the policy names LOCATIONS, and each must hold its copies
    // of the superseding version — checked through the one per-location
    // predicate `audit` and `unit mark-tape-only` share, in its one-version
    // form (the version being released must not count). Checked by count
    // alone, copies at `home` and `garage` met `["home","offsite"]` and the
    // older version was released with nothing offsite.
    // #493 (ADR-0012 items 149, 156): the locations and their counts are the
    // resolved `copies_at` map, an archive set's `required_locations` folded
    // in at one copy each, so a dotfile's map is judged here exactly as
    // `audit`'s `location_presence` judges it. ADR-0012 2026-10-07 items 15
    // and 34: for a tape-only unit each target is multiplied
    // (`coverage::location_target`). One copy at `offsite` meets
    // `["offsite"]` for an active unit, not at 2x.
    let short = super::coverage::short_of_copies_at(
        conn,
        config,
        super::coverage::NamedScope::Snapshot(superseding.0),
        &resolved,
        &unit.status,
        None,
    )?;
    let missing = super::coverage::locations_without_a_copy(&short);
    if !missing.is_empty() {
        return Ok(ReclaimVerdict::Blocked {
            superseding_version: Some(superseding.1),
            freeable_bytes: freeable,
            reason: format!(
                "superseding v{} has no copy at required {} {} (policy requires {})",
                superseding.1,
                if missing.len() == 1 {
                    "location"
                } else {
                    "locations"
                },
                missing.join(", "),
                super::coverage::describe_targets(&resolved.copies_at),
            ),
        });
    }
    if !short.is_empty() {
        return Ok(ReclaimVerdict::Blocked {
            superseding_version: Some(superseding.1),
            freeable_bytes: freeable,
            reason: format!(
                "superseding v{} has {}{tape_only_note}",
                superseding.1,
                super::coverage::describe_short_locations(&short),
            ),
        });
    }

    // Issue #425 (ADR-0012 2026-10-12 items 46 and 47): `[defaults]
    // min_locations`, the distinct-place floor of a tape-only unit, asked of
    // the SUPERSEDING version alone — the version that must carry the unit
    // once the released one is gone. Until now only `unit mark-tape-only`
    // read it, so the older version was released while the version superseding
    // it sat entirely in one place, as long as the copy and per-name floors
    // were met. Asked after the more specific named-location blockers, and
    // never multiplied. The shortfall is a Tier-2 fact like every other
    // blocker here (`snapshot mark-reclaimable` puts it to the consent gate).
    if let Some(short) = super::coverage::short_of_location_floor(
        conn,
        config,
        super::coverage::NamedScope::Snapshot(superseding.0),
        &unit.status,
    )? {
        return Ok(ReclaimVerdict::Blocked {
            superseding_version: Some(superseding.1),
            freeable_bytes: freeable,
            reason: format!("superseding v{} has {}", superseding.1, short.describe()),
        });
    }

    Ok(ReclaimVerdict::Releasable {
        superseding_version: superseding.1,
        freeable_bytes: freeable,
    })
}

/// Enumerate every supersedable snapshot across all units: for each unit
/// with two or more `current` snapshots, the highest version is the
/// keeper and every lower-versioned `current` snapshot is a candidate.
///
/// Nothing here demotes anything — `reclaimable` stays the operator's
/// sole, manual demotion (CONTEXT.md **Current**). This only reports.
pub fn candidates(conn: &Connection, config: &Config) -> Result<Vec<Candidate>> {
    // Issue #417: one statement for every candidate — its unit, its own
    // freeable bytes ([`freeable_bytes`]'s figure) and the snapshot that
    // supersedes it, which for every candidate of a unit is that unit's
    // highest `current` snapshot (precondition 1's query, answered for all
    // of them at once). Then the policy half of [`assess`] once per unit:
    // it depends on the unit and that snapshot, never on the version being
    // released. Before, every candidate cost a unit lookup and all of
    // `assess` (a dozen statements and a dotfile read).
    let sql = format!(
        "SELECT u.id, u.uuid, u.name, u.tenant_id, u.archive_set_id, u.current_path,
                u.checksum_mode, u.encrypt, u.status, u.created_at, u.last_scanned, u.notes,
                s.version, top.id, top.version, {}, u.copies_at_frozen
         FROM units u
         JOIN snapshots s ON s.unit_id = u.id AND s.status = 'current'
         JOIN snapshots top ON top.unit_id = u.id AND top.status = 'current'
              AND top.version = (SELECT MAX(s2.version) FROM snapshots s2
                                 WHERE s2.unit_id = u.id AND s2.status = 'current')
         WHERE s.version < top.version
         ORDER BY u.name, s.version",
        freeable_bytes_expr("s.id")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(Unit, i64, (i64, i64), i64)> = stmt
        .query_map([], |row| {
            Ok((
                Unit {
                    id: row.get(0)?,
                    uuid: row.get(1)?,
                    name: row.get(2)?,
                    tenant_id: row.get(3)?,
                    archive_set_id: row.get(4)?,
                    current_path: row.get(5)?,
                    checksum_mode: row.get(6)?,
                    encrypt: row.get(7)?,
                    status: row.get(8)?,
                    created_at: row.get(9)?,
                    last_scanned: row.get(10)?,
                    notes: row.get(11)?,
                    copies_at_frozen: row.get(16)?,
                },
                row.get(12)?,
                (row.get(13)?, row.get(14)?),
                row.get(15)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let import = match rows.is_empty() {
        true => None,
        false => unsettled_import(conn)?,
    };
    let mut out = Vec::with_capacity(rows.len());
    // The unit whose verdict was last asked, and that verdict. Rows come
    // ordered by unit name, so each unit's candidates are adjacent.
    let mut asked: Option<(i64, ReclaimVerdict)> = None;
    for (unit, version, superseding, freeable) in rows {
        let verdict = match &asked {
            Some((id, v)) if *id == unit.id => v.clone(),
            _ => {
                let v = superseding_verdict(conn, config, &unit, superseding, 0, import.as_ref())?;
                asked = Some((unit.id, v.clone()));
                v
            }
        };
        let verdict = match verdict {
            ReclaimVerdict::Releasable {
                superseding_version,
                ..
            } => ReclaimVerdict::Releasable {
                superseding_version,
                freeable_bytes: freeable,
            },
            ReclaimVerdict::Blocked {
                superseding_version,
                reason,
                ..
            } => ReclaimVerdict::Blocked {
                superseding_version,
                freeable_bytes: freeable,
                reason,
            },
        };
        out.push(Candidate {
            unit_name: unit.name,
            version,
            verdict,
        });
    }
    Ok(out)
}

/// Bytes that releasing `snapshot_id` would free: the sum of its
/// `stage_slices.encrypted_bytes`.
///
/// Deliberately NOT the `report compaction-candidates` join shape. That
/// one reaches `stage_slices` *through* `writes`, which is right when
/// grouping per volume but would multiply a per-snapshot figure by the
/// snapshot's copy count. Here `writes` appears only inside an EXISTS
/// guard, which cannot fan out. The guard itself is not optional: an
/// unwritten (staging/failed/cleaned) stage_set occupies no tape, so
/// counting it would advertise space that does not exist. The volume
/// behind that write is re-qualified with the shared ADR-0004 predicate
/// for the same reason the copy count is: a retired or erased volume's
/// space is not the operator's to reclaim here.
fn freeable_bytes(conn: &Connection, snapshot_id: i64) -> Result<i64> {
    let sql = format!("SELECT {}", freeable_bytes_expr("?1"));
    let bytes: i64 = conn.query_row(&sql, params![snapshot_id], |row| row.get(0))?;
    Ok(bytes)
}

/// [`freeable_bytes`] as a scalar subquery over the snapshot whose id is
/// `snapshot_id_expr` — one expression, so [`candidates`]' single statement
/// and [`assess`]'s per-snapshot lookup cannot drift apart.
fn freeable_bytes_expr(snapshot_id_expr: &str) -> String {
    format!(
        "(SELECT COALESCE(SUM(sl.encrypted_bytes), 0)
          FROM stage_sets ss
          JOIN stage_slices sl ON sl.stage_set_id = ss.id
          WHERE ss.snapshot_id = {snapshot_id_expr}
            AND EXISTS (SELECT 1 FROM writes w
                        JOIN volumes v ON v.id = w.volume_id
                        WHERE w.stage_set_id = ss.id AND w.status = 'completed'
                          AND {}))",
        super::coverage::eligible("v")
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// tenant + unit (`unit_status`) + `versions` snapshots, all
    /// 'current', each with one 'staged' stage_set carrying a single
    /// 1000-byte slice. The HIGHEST version is additionally written to
    /// two volumes: `{name}-SEALED` (always `sealed`) and `{name}-OTHER`
    /// (status = `second_volume_status`, the ADR-0004 dimension under
    /// test). Lower versions get one completed write each to
    /// `{name}-SEALED` so their bytes are on media and countable.
    pub(crate) fn setup(
        name: &str,
        versions: i64,
        second_volume_status: &str,
        unit_status: &str,
    ) -> (Connection, Unit) {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, ?4)",
            params![format!("uuid-{name}"), name, tid, unit_status],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();

        conn.execute(
            &format!(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('{name}-SEALED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')"
            ),
            [],
        )
        .unwrap();
        let vol1_id = conn.last_insert_rowid();
        // Issue #242: 'quarantined' is a condition now, not a status --
        // translate it onto `observed_condition`, leaving `status` at
        // 'sealed' (the value a real write-path quarantine would leave a
        // volume that had already sealed, exactly the shape this fixture
        // exists to test).
        let (status_value, condition_value) = if second_volume_status == "quarantined" {
            ("sealed", "quarantined")
        } else {
            (second_volume_status, "ok")
        };
        conn.execute(
            &format!(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status, observed_condition)
                 VALUES ('{name}-OTHER', 'lto', 'lto0', 'LTO-6', 2500000000000, '{status_value}', '{condition_value}')"
            ),
            [],
        )
        .unwrap();
        let vol2_id = conn.last_insert_rowid();

        for v in 1..=versions {
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, ?2, 'full', 'current', '/src')",
                params![unit_id, v],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'staged', 524288)",
                params![snap_id],
            )
            .unwrap();
            let ss_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_slices
                    (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                     sha256_plain, sha256_encrypted)
                 VALUES (?1, 1, 900, 1000, 'p', 'e')",
                params![ss_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss_id, snap_id, vol1_id],
            )
            .unwrap();
            if v == versions {
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss_id, snap_id, vol2_id],
                )
                .unwrap();
            }
        }

        let unit = crate::db::queries::get_unit_by_name(&conn, name)
            .unwrap()
            .unwrap();
        (conn, unit)
    }

    /// (a) One `current` snapshot: nothing is superseded, so nothing is
    /// a candidate. Age alone demotes nothing (CONTEXT.md **Current**).
    #[test]
    fn a_single_current_snapshot_yields_no_candidates() {
        let (conn, _unit) = setup("sup-single", 1, "sealed", "active");
        let found = candidates(&conn, &Config::default()).unwrap();
        assert!(found.is_empty(), "{found:?}");
    }

    /// (b) Two `current` snapshots, superseding one on two sealed
    /// volumes: releasable, and `freeable_bytes` is the candidate's own
    /// slice bytes (1000), not the unit's or the superseding one's.
    #[test]
    fn b_two_current_snapshots_with_enough_copies_are_releasable() {
        let (conn, unit) = setup("sup-ok", 2, "sealed", "active");
        let verdict = assess(&conn, &Config::default(), &unit, 1).unwrap();
        assert_eq!(
            verdict,
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            }
        );

        let found = candidates(&conn, &Config::default()).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].unit_name, "sup-ok");
        assert_eq!(found[0].version, 1);
    }

    /// T14 (review round 1, ADR-0012 item 347 Q14): a catalog error in the
    /// snapshot lookups is that error, never the verdict "no superseding
    /// current snapshot exists", which `report reclaimable` would print as
    /// the blocker. The table is renamed out from under the lookups, so
    /// each fails with "no such table". Positive control: the same catalog
    /// before the rename answers.
    #[test]
    fn t14_a_catalog_error_is_not_read_as_no_superseding_snapshot() {
        let (conn, unit) = setup("sup-err", 2, "sealed", "active");
        assert!(matches!(
            assess(&conn, &Config::default(), &unit, 1).unwrap(),
            ReclaimVerdict::Releasable { .. }
        ));
        conn.execute_batch("ALTER TABLE snapshots RENAME TO snapshots_gone")
            .unwrap();
        let got = assess(&conn, &Config::default(), &unit, 1);
        assert!(
            matches!(&got, Err(crate::error::TapectlError::Database(_))),
            "{got:?}"
        );
    }

    /// Issue #417: `report reclaimable` asked the whole of `assess` — a
    /// unit lookup and a dozen statements — for every superseded snapshot.
    /// The statements `candidates` prepares are counted through SQLite's
    /// authorizer (one `SELECT` action per SELECT prepared) for a unit with
    /// 3 versions and one with 9: they must not grow with the snapshots.
    /// And every candidate's verdict must still be exactly `assess`'s, the
    /// gate's own (both a releasable unit and a blocked one).
    #[test]
    fn candidates_ask_per_unit_not_per_snapshot_and_agree_with_assess() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = |conn: &mut Connection| -> (usize, Vec<Candidate>) {
            let n = Arc::new(AtomicUsize::new(0));
            let counter = n.clone();
            conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                if matches!(ctx.action, rusqlite::hooks::AuthAction::Select) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
            let found = candidates(conn, &Config::default()).unwrap();
            conn.authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
            (n.load(Ordering::SeqCst), found)
        };

        for second in ["sealed", "quarantined"] {
            let (mut few_conn, few_unit) = setup("sup-few", 3, second, "active");
            let (mut many_conn, many_unit) = setup("sup-many", 9, second, "active");
            let (few, few_found) = count(&mut few_conn);
            let (many, many_found) = count(&mut many_conn);
            assert_eq!(few_found.len(), 2);
            assert_eq!(many_found.len(), 8);
            assert!(few > 0, "positive control: the authorizer counts SELECTs");
            assert_eq!(
                few, many,
                "{second}: candidates must prepare the same statements for 2 superseded \
                 snapshots as for 8"
            );
            for (conn, unit, found) in [
                (&few_conn, &few_unit, &few_found),
                (&many_conn, &many_unit, &many_found),
            ] {
                for c in found {
                    assert_eq!(
                        c.verdict,
                        assess(conn, &Config::default(), unit, c.version).unwrap(),
                        "{second}: v{} must be judged exactly as the gate judges it",
                        c.version
                    );
                }
            }
        }
    }

    /// An import not settled that brought back `returned`.
    pub(crate) fn import_that_returned(conn: &Connection, returned: &[&str], compared: bool) {
        let returned = returned
            .iter()
            .map(|label| crate::db::marks::ReturnedVolume {
                volume_id: conn
                    .query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| {
                        r.get(0)
                    })
                    .unwrap(),
                label: label.to_string(),
                was: "retired".into(),
            })
            .collect();
        let record = crate::db::marks::ImportRecord {
            compared,
            detail: "kept".into(),
            newest_record: None,
            replaced_newest_record: None,
            returned,
        };
        crate::db::marks::record_import(conn, "S1", "/b/old.db", &record).unwrap();
    }

    /// The verdict's reason, held to be the same from the gate's reading and
    /// the report's; `None` for a releasable one.
    fn blocker(conn: &Connection, unit: &Unit) -> Option<String> {
        let verdict = assess(conn, &Config::default(), unit, 1).unwrap();
        let found = candidates(conn, &Config::default()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].verdict, verdict);
        match verdict {
            ReclaimVerdict::Releasable { .. } => None,
            ReclaimVerdict::Blocked { reason, .. } => Some(reason),
        }
    }

    /// A superseding version whose every copy came back with an import not
    /// settled may have none: blocked, the import the reason, until it is
    /// settled. One sound copy is enough, as at every other floor.
    #[test]
    fn a_superseding_version_an_import_brought_back_is_no_ground_to_release() {
        let (conn, unit) = setup("sup-back", 2, "sealed", "active");
        import_that_returned(&conn, &["sup-back-SEALED", "sup-back-OTHER"], true);
        let reason = blocker(&conn, &unit).expect("every copy is in doubt");
        assert_eq!(
            reason,
            "superseding v2 has no copy but on what an import not settled brought back into \
             service: volume \"sup-back-OTHER\" (retired in the catalog the import replaced), \
             volume \"sup-back-SEALED\" (retired in the catalog the import replaced). Read it \
             from there (tapectl volume verify sup-back-OTHER --device <DEVICE>, tapectl volume \
             verify sup-back-SEALED --device <DEVICE>), then: tapectl db settle-import"
        );
        crate::db::marks::settle_imports(&conn).unwrap();
        assert_eq!(blocker(&conn, &unit), None, "settled");

        let (conn, unit) = setup("sup-one", 2, "sealed", "active");
        import_that_returned(&conn, &["sup-one-OTHER"], true);
        assert_eq!(blocker(&conn, &unit), None, "one sound copy");
    }

    /// An import that could not say which volumes came back leaves every
    /// copy in doubt; and a shortfall of the policy is said beside it.
    #[test]
    fn an_import_not_compared_leaves_the_superseding_version_in_doubt() {
        let (conn, unit) = setup("sup-nc", 2, "sealed", "active");
        import_that_returned(&conn, &[], false);
        let reason = blocker(&conn, &unit).expect("not known");
        for part in [
            "from /b/old.db and the import is not settled",
            "what it brought back into service may be no copy any more",
            "the copies of superseding v2 may be among them",
            "tapectl catalog locate sup-nc",
            "tapectl db settle-import",
        ] {
            assert!(reason.contains(part), "{part}: {reason}");
        }

        let (conn, unit) = setup("sup-short", 2, "retired", "active");
        import_that_returned(&conn, &["sup-short-SEALED"], true);
        let reason = blocker(&conn, &unit).unwrap();
        assert!(
            reason.starts_with(
                "superseding v2 has 1 copies, needs 2; and superseding v2 has no copy but on"
            ),
            "{reason}"
        );
    }

    /// (c) The #89 / ADR-0004 interaction: the superseding snapshot's
    /// second volume is quarantined, so only ONE copy is eligible. This
    /// must go through `coverage::eligible`, not count raw completed
    /// writes — otherwise the report would promise a release the gate
    /// refuses.
    fn blocked_by_ineligible_second_volume(status: &str) {
        let name = format!("sup-{status}");
        let (conn, unit) = setup(&name, 2, status, "active");
        let verdict = assess(&conn, &Config::default(), &unit, 1).unwrap();
        match verdict {
            ReclaimVerdict::Blocked {
                superseding_version,
                freeable_bytes,
                reason,
            } => {
                assert_eq!(superseding_version, Some(2));
                assert_eq!(
                    freeable_bytes, 1000,
                    "a blocked candidate must still report what clearing the blocker would buy"
                );
                assert!(
                    reason.contains("superseding v2 has 1 copies, needs 2"),
                    "status {status}: {reason}"
                );
                assert!(
                    !reason.contains("--force"),
                    "the reason is the fact; the consent gate says how to confirm: {reason}"
                );
            }
            other => panic!("status {status}: expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn c_quarantined_superseding_volume_blocks_on_copy_shortfall() {
        blocked_by_ineligible_second_volume("quarantined");
    }

    #[test]
    fn c_retired_superseding_volume_blocks_on_copy_shortfall() {
        blocked_by_ineligible_second_volume("retired");
    }

    /// (d) A `tape_only` unit multiplies the requirement, so the two
    /// sealed copies that satisfy an active unit no longer suffice.
    #[test]
    fn d_tape_only_units_double_the_copy_requirement() {
        let (conn, unit) = setup("sup-tapeonly", 2, "sealed", "tape_only");
        let config = Config::default();
        let verdict = assess(&conn, &config, &unit, 1).unwrap();
        match verdict {
            ReclaimVerdict::Blocked { reason, .. } => {
                let needed = 2 * config.compaction.tape_only_safety_multiplier as i64;
                assert!(
                    reason.contains(&format!("has 2 copies, needs {needed}")),
                    "{reason}"
                );
                assert!(reason.contains("(tape-only 2x)"), "{reason}");
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    /// Issue #215 finding 1: the "(tape-only Nx)" fragment in the refusal
    /// text must name the CONFIGURED multiplier, not a hardcoded literal
    /// "2x" — an operator who set `tape_only_safety_multiplier = 3` must
    /// read "3x" in the message that names the multiplied requirement, not
    /// a "2x" that was never actually applied.
    #[test]
    fn d_tape_only_message_names_the_configured_multiplier_not_a_hardcoded_2x() {
        let (conn, unit) = setup("sup-tapeonly3", 2, "sealed", "tape_only");
        let mut config = Config::default();
        config.compaction.tape_only_safety_multiplier = 3;
        let verdict = assess(&conn, &config, &unit, 1).unwrap();
        match verdict {
            ReclaimVerdict::Blocked { reason, .. } => {
                assert!(
                    reason.contains("has 2 copies, needs 6"),
                    "expected the requirement multiplied by 3 (needs 6), got: {reason}"
                );
                assert!(
                    reason.contains("(tape-only 3x)"),
                    "must name the configured multiplier (3x): {reason}"
                );
                assert!(
                    !reason.contains("(tape-only 2x)"),
                    "must not name a hardcoded 2x once the multiplier is configured \
                     differently: {reason}"
                );
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    /// No superseding snapshot at all is Blocked with no version.
    #[test]
    fn the_highest_current_version_has_no_superseding_snapshot() {
        let (conn, unit) = setup("sup-top", 2, "sealed", "active");
        let verdict = assess(&conn, &Config::default(), &unit, 2).unwrap();
        assert_eq!(
            verdict,
            ReclaimVerdict::Blocked {
                superseding_version: None,
                freeable_bytes: 1000,
                reason: "no superseding current snapshot exists for v2".to_string(),
            }
        );
    }

    /// Freeing is per-snapshot even when a snapshot has been staged more
    /// than once (schema allows many stage_sets per snapshot): the sum
    /// must not fan out over `writes`, or two copies of one slice would
    /// read as twice the space.
    #[test]
    fn freeable_bytes_does_not_multiply_by_copy_count() {
        // The superseding snapshot (v2) has TWO completed writes of the
        // same stage_set; its freeable figure must still be 1000.
        let (conn, _unit) = setup("sup-fanout", 2, "sealed", "active");
        let snap2: i64 = conn
            .query_row("SELECT id FROM snapshots WHERE version = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(freeable_bytes(&conn, snap2).unwrap(), 1000);
    }

    /// Issue #73 / ADR-0006: the reclaim gate's copy precondition must
    /// count a recorded warehouse deposit. Negative control: the
    /// superseding snapshot's second volume is retired, so the tape half
    /// alone is ONE copy and the gate blocks; recording a deposit of the
    /// surviving sealed volume makes it two and the gate releases.
    #[test]
    fn a_warehouse_deposit_satisfies_the_copy_precondition() {
        let (conn, unit) = setup("sup-deposit-copies", 2, "retired", "active");
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
            [],
        )
        .unwrap();
        let loc = conn.last_insert_rowid();
        let vol: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = 'sup-deposit-copies-SEALED'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO volume_deposits (volume_id, location_id) VALUES (?1, ?2)",
            params![vol, loc],
        )
        .unwrap();

        let verdict = assess(&conn, &Config::default(), &unit, 1).unwrap();
        assert_eq!(
            verdict,
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            },
            "a recorded warehouse deposit is the second copy"
        );
    }

    /// Issue #73 / ADR-0006: the reclaim gate's LOCATION precondition (the
    /// named `required_locations` predicate) must count a warehouse deposit
    /// as a copy at its place. Both tape volumes sit at `home`, so the tape
    /// half alone holds nothing at `glacier`.
    #[test]
    fn a_warehouse_deposit_satisfies_the_location_precondition() {
        let (conn, _unit) = setup("sup-deposit-locs", 2, "sealed", "active");
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home', 'shelf')",
            [],
        )
        .unwrap();
        let home = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
            [],
        )
        .unwrap();
        let glacier = conn.last_insert_rowid();
        conn.execute(
            "UPDATE volumes SET location_id = ?1 WHERE label LIKE 'sup-deposit-locs-%'",
            params![home],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO archive_sets (name, required_locations)
             VALUES ('two-places', '[\"home\",\"glacier\"]')",
            [],
        )
        .unwrap();
        let as_id = conn.last_insert_rowid();
        conn.execute(
            "UPDATE units SET archive_set_id = ?1 WHERE name = 'sup-deposit-locs'",
            params![as_id],
        )
        .unwrap();
        let unit = crate::db::queries::get_unit_by_name(&conn, "sup-deposit-locs")
            .unwrap()
            .unwrap();

        // Without the deposit this blocks: no copy at required location glacier.
        let vol: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = 'sup-deposit-locs-SEALED'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO volume_deposits (volume_id, location_id) VALUES (?1, ?2)",
            params![vol, glacier],
        )
        .unwrap();

        let verdict = assess(&conn, &Config::default(), &unit, 1).unwrap();
        assert_eq!(
            verdict,
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            },
            "glacier is a second distinct location"
        );
    }

    /// Shelve `{name}-SEALED` at `sealed_at` and `{name}-OTHER` at
    /// `other_at`, and bind the unit to an archive set requiring
    /// `required` (a JSON array). Returns the re-read unit.
    fn place_and_require(
        conn: &Connection,
        name: &str,
        sealed_at: &str,
        other_at: &str,
        required: &str,
    ) -> Unit {
        for (suffix, loc) in [("SEALED", sealed_at), ("OTHER", other_at)] {
            conn.execute(
                "INSERT OR IGNORE INTO locations (name, kind) VALUES (?1, 'shelf')",
                params![loc],
            )
            .unwrap();
            conn.execute(
                "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = ?1)
                 WHERE label = ?2",
                params![loc, format!("{name}-{suffix}")],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO archive_sets (name, required_locations) VALUES ('named', ?1)",
            params![required],
        )
        .unwrap();
        conn.execute(
            "UPDATE units SET archive_set_id = (SELECT id FROM archive_sets WHERE name = 'named')
             WHERE name = ?1",
            params![name],
        )
        .unwrap();
        crate::db::queries::get_unit_by_name(conn, name)
            .unwrap()
            .unwrap()
    }

    /// Issue #348's defect class on the delete path: `required_locations`
    /// was checked by COUNT only, so the superseding version's copies at
    /// `home` and `garage` — two places — satisfied `["home","offsite"]`,
    /// and the older version was released with no copy offsite at all.
    /// Now each NAME must hold a copy of the superseding version, through
    /// the predicate `audit` and `unit mark-tape-only` use.
    #[test]
    fn required_locations_are_checked_by_name_not_by_count() {
        let (conn, _unit) = setup("sup-named", 2, "sealed", "active");
        let unit = place_and_require(
            &conn,
            "sup-named",
            "home",
            "garage",
            r#"["home","offsite"]"#,
        );
        match assess(&conn, &Config::default(), &unit, 1).unwrap() {
            ReclaimVerdict::Blocked {
                superseding_version,
                reason,
                ..
            } => {
                assert_eq!(superseding_version, Some(2));
                assert!(
                    reason.contains(
                        "superseding v2 has no copy at required location offsite \
                         (policy requires home, offsite)"
                    ),
                    "{reason}"
                );
            }
            other => panic!("home + garage must not satisfy [home, offsite]: {other:?}"),
        }
    }

    /// #493 (ADR-0012 items 149 and 156): the superseding version is judged
    /// on the unit's resolved `copies_at` map, as `audit` judges it. The
    /// archive set requires `["home","offsite"]` and the copies are at `home`
    /// and `garage`; a dotfile map (frozen in the catalog: the unit has no
    /// path) of `garage = 1, home = 1` replaces the set's names, and they meet
    /// it. A map naming `offsite` twice is short there by its own count, and
    /// `home = 2` on an active unit names its target with no tape-only note.
    #[test]
    fn the_superseding_version_is_judged_on_the_resolved_copies_at_map() {
        let (conn, _unit) = setup("sup-map", 2, "sealed", "active");
        place_and_require(&conn, "sup-map", "home", "garage", r#"["home","offsite"]"#);
        conn.execute(
            "INSERT OR IGNORE INTO locations (name, kind) VALUES ('offsite', 'shelf')",
            [],
        )
        .unwrap();
        let with_map = |json: &str| {
            conn.execute(
                "UPDATE units SET copies_at_frozen = ?1 WHERE name = 'sup-map'",
                [json],
            )
            .unwrap();
            let unit = crate::db::queries::get_unit_by_name(&conn, "sup-map")
                .unwrap()
                .unwrap();
            assess(&conn, &Config::default(), &unit, 1).unwrap()
        };
        let reason = |verdict: ReclaimVerdict| match verdict {
            ReclaimVerdict::Blocked { reason, .. } => reason,
            other => panic!("expected Blocked: {other:?}"),
        };

        assert_eq!(
            with_map(r#"{"garage":1,"home":1}"#),
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            },
            "the dotfile's map replaces the set's offsite"
        );
        assert_eq!(
            reason(with_map(r#"{"home":1,"offsite":1}"#)),
            "superseding v2 has no copy at required location offsite \
             (policy requires home, offsite)",
            "the positive control: the set's own names, as a map"
        );
        assert_eq!(
            reason(with_map(r#"{"offsite":2}"#)),
            "superseding v2 has no copy at required location offsite \
             (policy requires 2 at offsite)"
        );
        assert_eq!(
            reason(with_map(r#"{"home":2}"#)),
            "superseding v2 has 1 copy at required location home, needs 2"
        );
    }

    /// ADR-0012, 2026-10-07 amendment, item 15: for a tape-only unit the
    /// multiplier applies to each NAMED required location too, as it does to
    /// the copy count (never to the distinct-place count, 2026-10-12 item
    /// 46). `["offsite"]` at 2x asks for two copies of the superseding
    /// version at `offsite`. Here it has one there and one at `home`: two
    /// copies (min_copies 1, x2) and `offsite` present — every check but
    /// this one is met.
    #[test]
    fn tape_only_multiplies_the_copies_each_named_location_must_hold() {
        let (conn, _unit) = setup("sup-named-tape", 2, "sealed", "tape_only");
        let unit = place_and_require(&conn, "sup-named-tape", "offsite", "home", r#"["offsite"]"#);
        let mut config = Config::default();
        config.defaults.min_copies = 1;
        match assess(&conn, &config, &unit, 1).unwrap() {
            ReclaimVerdict::Blocked {
                superseding_version,
                reason,
                ..
            } => {
                assert_eq!(superseding_version, Some(2));
                assert!(
                    reason.contains(
                        "superseding v2 has 1 copy at required location offsite, needs 2 \
                         (tape-only 2x)"
                    ),
                    "{reason}"
                );
            }
            other => panic!("one copy at offsite must not meet [offsite] at 2x: {other:?}"),
        }

        // The configured multiplier, not a literal 2 (#215's lesson). Since
        // #493 (ADR-0012 item 149) `["offsite"]` is one copy in the map, so
        // the copy floor is max(0, 1) x 3 = 3: a warehouse deposit of the tape
        // at `home` is a third copy, not one at `offsite`, so the copy floor
        // is met and the named location is what blocks.
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volume_deposits (volume_id, location_id)
             SELECT v.id, l.id FROM volumes v, locations l
             WHERE v.location_id = (SELECT id FROM locations WHERE name = 'home')
               AND l.name = 'glacier'",
            [],
        )
        .unwrap();
        config.compaction.tape_only_safety_multiplier = 3;
        config.defaults.min_copies = 0;
        match assess(&conn, &config, &unit, 1).unwrap() {
            ReclaimVerdict::Blocked { reason, .. } => assert!(
                reason.contains("has 1 copy at required location offsite, needs 3 (tape-only 3x)"),
                "{reason}"
            ),
            other => panic!("expected Blocked at 3x: {other:?}"),
        }
    }

    /// The positive half of item 15: two copies of the superseding version at
    /// `offsite` and a third at `home` meet `["offsite"]` at 2x — the per-name
    /// count is a count of copies there, tape and warehouse alike.
    #[test]
    fn tape_only_named_location_is_met_by_multiplied_copies_there() {
        let (conn, _unit) = setup("sup-named-tape-ok", 2, "sealed", "tape_only");
        let unit = place_and_require(
            &conn,
            "sup-named-tape-ok",
            "offsite",
            "offsite",
            r#"["offsite"]"#,
        );
        // A warehouse deposit of one of the offsite tapes, at `home`: a third
        // copy, and not one at `offsite`.
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volume_deposits (volume_id, location_id)
             SELECT v.id, l.id FROM volumes v, locations l
             WHERE v.label = 'sup-named-tape-ok-SEALED' AND l.name = 'home'",
            [],
        )
        .unwrap();
        let mut config = Config::default();
        config.defaults.min_copies = 1;
        assert_eq!(
            assess(&conn, &config, &unit, 1).unwrap(),
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            }
        );

        // ADR-0012 2026-10-12 item 46: the same shape with the deposit AT
        // offsite instead of home is two tapes and a deposit there — three
        // copies at offsite, in one place. The multiplier raises copy floors
        // only (1 x 2 copies, 2 at `offsite`), never the count of distinct
        // places, so one place meets the one name and the release stands.
        // (Until item 46 the place count was multiplied to 2 and blocked.)
        // `min_locations` is set to 1 to isolate that question: at the
        // default 2 these three copies in one place are short of the
        // `[defaults]` place floor, which issue #425 made this gate ask (see
        // `tape_only_four_copies_in_one_place_is_blocked_by_the_place_floor`).
        config.defaults.min_locations = 1;
        conn.execute(
            "UPDATE volume_deposits SET location_id = (SELECT id FROM locations WHERE name = 'offsite')",
            [],
        )
        .unwrap();
        assert_eq!(
            assess(&conn, &config, &unit, 1).unwrap(),
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            },
            "the distinct-place count is not multiplied"
        );
    }

    /// One more sealed volume `label` at location `loc` (created if new),
    /// holding the HIGHEST version of [`setup`]'s unit `name`.
    pub(crate) fn add_copy_of_top(conn: &Connection, name: &str, label: &str, loc: &str) {
        conn.execute(
            "INSERT OR IGNORE INTO locations (name, kind) VALUES (?1, 'shelf')",
            params![loc],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status, location_id)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                     (SELECT id FROM locations WHERE name = ?2))",
            params![label, loc],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT ss.id, s.id, ?1, 'completed'
             FROM snapshots s JOIN stage_sets ss ON ss.snapshot_id = s.id
             JOIN units u ON u.id = s.unit_id
             WHERE u.name = ?2
               AND s.version = (SELECT MAX(version) FROM snapshots WHERE unit_id = u.id)",
            params![conn.last_insert_rowid(), name],
        )
        .unwrap();
    }

    /// ADR-0012 2026-10-12 item 46 at the DEFAULTS (min_copies 2, 2x), with
    /// `required_locations = ["home","offsite"]`: a tape-only unit's
    /// superseding version needs 4 copies and 2 at each name, in the two
    /// named places — not 4 places. Three copies (2 at home, 1 at offsite)
    /// is short of copies; a fourth at offsite releases it.
    #[test]
    fn tape_only_four_copies_in_two_places_is_releasable_at_the_defaults() {
        let name = "sup-four-in-two";
        let (conn, _unit) = setup(name, 2, "sealed", "tape_only");
        let unit = place_and_require(&conn, name, "home", "offsite", r#"["home","offsite"]"#);
        add_copy_of_top(&conn, name, "sup-four-in-two-HOME2", "home");
        let config = Config::default();

        match assess(&conn, &config, &unit, 1).unwrap() {
            ReclaimVerdict::Blocked { reason, .. } => assert!(
                reason.contains("superseding v2 has 3 copies, needs 4 (tape-only 2x)"),
                "{reason}"
            ),
            other => panic!("3 copies is short of 2 x 2: {other:?}"),
        }

        add_copy_of_top(&conn, name, "sup-four-in-two-OFFSITE2", "offsite");
        assert_eq!(
            assess(&conn, &config, &unit, 1).unwrap(),
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            },
            "4 copies in 2 places, 2 at each name, meets a tape-only unit's floors"
        );
    }

    /// Issue #425 (ADR-0012 2026-10-12 items 46 and 47) at the DEFAULTS:
    /// `[defaults] min_locations` was read only by `unit mark-tape-only`, so
    /// `snapshot mark-reclaimable` released the older version of a tape-only
    /// unit while the version superseding it sat entirely in one place, as
    /// long as the copy floor was met. 4 copies in 1 place meets 2 x 2
    /// copies and is short of 2 places; moving one to another place meets it.
    /// The verdict is `candidates`' too (`report reclaimable`).
    #[test]
    fn tape_only_four_copies_in_one_place_is_blocked_by_the_place_floor() {
        let name = "sup-four-in-one";
        let (conn, unit) = setup(name, 2, "sealed", "tape_only");
        // `setup`'s volumes are unplaced; shelve them, and two more copies
        // of the superseding version, all at `home`.
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'home')",
            [],
        )
        .unwrap();
        add_copy_of_top(&conn, name, "sup-four-in-one-HOME3", "home");
        add_copy_of_top(&conn, name, "sup-four-in-one-HOME4", "home");
        let config = Config::default();
        assert_eq!(config.defaults.min_locations, 2);

        let blocked = ReclaimVerdict::Blocked {
            superseding_version: Some(2),
            freeable_bytes: 1000,
            reason: "superseding v2 has copies in 1 location, needs 2 \
                     ([defaults] min_locations)"
                .to_string(),
        };
        assert_eq!(assess(&conn, &config, &unit, 1).unwrap(), blocked);
        let found = candidates(&conn, &config).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].verdict, blocked,
            "`report reclaimable` must advertise exactly what the gate refuses"
        );

        // Not multiplied: at 3x the copy floor is 6 (the unit holds 4), and
        // the place floor stays 2 — the copy shortfall is what is reported.
        let mut config3 = Config::default();
        config3.compaction.tape_only_safety_multiplier = 3;
        match assess(&conn, &config3, &unit, 1).unwrap() {
            ReclaimVerdict::Blocked { reason, .. } => {
                assert!(reason.contains("has 4 copies, needs 6"), "{reason}")
            }
            other => panic!("expected the copy shortfall first at 3x: {other:?}"),
        }

        // Positive control: one copy shelved elsewhere is 4 copies in 2
        // places, and the release stands.
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('offsite', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'offsite')
             WHERE label = 'sup-four-in-one-HOME4'",
            [],
        )
        .unwrap();
        let releasable = ReclaimVerdict::Releasable {
            superseding_version: 2,
            freeable_bytes: 1000,
        };
        assert_eq!(assess(&conn, &config, &unit, 1).unwrap(), releasable);
        assert_eq!(candidates(&conn, &config).unwrap()[0].verdict, releasable);
    }

    /// The place floor is a tape-only floor (`policy::coverage::
    /// location_floor`): the same catalog under an ACTIVE unit — copies
    /// enough, all in one place — still releases. This is also what keeps a
    /// catalog that never ran `location add` (every volume unplaced, 0
    /// places) from blocking every release.
    #[test]
    fn an_active_unit_is_not_held_to_the_place_floor() {
        let name = "sup-active-one-place";
        let (conn, unit) = setup(name, 2, "sealed", "active");
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'home')",
            [],
        )
        .unwrap();
        assert_eq!(
            assess(&conn, &Config::default(), &unit, 1).unwrap(),
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            }
        );
    }

    /// The question is asked of the SUPERSEDING version alone: v1 (the one
    /// being released) sits only at `home`, and v2 at `home` and `offsite`.
    /// The unit-wide form intersects over every current version, v1
    /// included, and would report `offsite` missing — holding back exactly
    /// the release the policy allows.
    #[test]
    fn the_version_being_released_does_not_hold_its_own_release_back() {
        let (conn, _unit) = setup("sup-named-ok", 2, "sealed", "active");
        let unit = place_and_require(
            &conn,
            "sup-named-ok",
            "home",
            "offsite",
            r#"["home","offsite"]"#,
        );
        assert_eq!(
            assess(&conn, &Config::default(), &unit, 1).unwrap(),
            ReclaimVerdict::Releasable {
                superseding_version: 2,
                freeable_bytes: 1000,
            }
        );
    }
}
