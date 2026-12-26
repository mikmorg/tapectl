//! `unit mark-tape-only` (R3, #618; ADR-0012 items 329 and 331): a `plan`
//! that reads every fact the command decides on, its Tier-3 refusals
//! returned where they are read, and an `apply` that commits the status
//! with its audit row. The CLI (`cli::unit`) builds the Tier-2 facts
//! from the plan, asks, and keeps the prints and the `--json`.
//!
//! No lock. The Tier-3 check is read before the prompt and again inside
//! the IMMEDIATE transaction that commits (ADR-0012 item 331, "Read Tier 3
//! again"); the Tier-2 facts are read once, before the prompt.

use rusqlite::{params, Connection};

use super::commit::{
    before_the_commit, restate_status, the_floor_moved, Commit, IfTheRowChanged, StatusTable,
};

use crate::config::Config;
use crate::db::models::Unit;
use crate::db::{events, queries};
use crate::error::{Result, TapectlError};

/// Issue #153 / ADR-0012: which of a unit's `'current'` versions has the
/// FEWEST copies, and how many. `copy_count_expr` under
/// `CoverageScope::Unit { current_only: true }` already returns exactly
/// this minimum as a single number ("a unit is as covered as its
/// least-covered live version") — this answers the operator's next
/// question, staring at that number: WHICH version, out of how many.
pub(crate) struct ThinnestCurrentVersion {
    pub(crate) version: i64,
    pub(crate) copies: i64,
    pub(crate) total_current_versions: i64,
}

impl ThinnestCurrentVersion {
    /// A standalone-safe evidence line (the #91 lesson: this is printed
    /// with zero surrounding context, so it must read as true alone).
    /// Naming the VERSION — not the unit — is load-bearing: "coverage
    /// rests on 1 copy" would misread as the unit's overall coverage,
    /// when `copy_count` (the unit-wide minimum, printed alongside this)
    /// already IS that number; this line exists only to say which
    /// version it came from.
    pub(crate) fn describe(&self) -> String {
        format!(
            "version {} of {} current versions has the fewest copies: {}",
            self.version, self.total_current_versions, self.copies
        )
    }
}

/// Query, not expression string (unlike [`crate::policy::coverage`]'s
/// functions): this needs the actual per-version numbers to report which
/// version is thinnest, not just the aggregate minimum. Built on the same
/// [`crate::policy::coverage::copy_count_expr`], scoped per snapshot, so
/// it can never disagree with the unit-wide count it explains. Returns
/// `None` for a unit with no current snapshot.
pub(crate) fn thinnest_current_version(
    conn: &Connection,
    unit_id: i64,
) -> Result<Option<ThinnestCurrentVersion>> {
    let per_snapshot = crate::policy::coverage::CoverageQuery {
        scope: crate::policy::coverage::CoverageScope::Snapshot { id_expr: "pcv.id" },
        exclude_volume: None,
    };
    let copy_expr = crate::policy::coverage::copy_count_expr(&per_snapshot);
    let sql = format!(
        "SELECT pcv.version, {copy_expr} AS c
         FROM snapshots pcv
         WHERE pcv.unit_id = ?1 AND pcv.status = 'current'
         ORDER BY c ASC, pcv.version ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(i64, i64)> = stmt
        .query_map(params![unit_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let total = rows.len() as i64;
    Ok(rows
        .into_iter()
        .next()
        .map(|(version, copies)| ThinnestCurrentVersion {
            version,
            copies,
            total_current_versions: total,
        }))
}

/// `unit mark-tape-only`'s Tier-3 refusal of a unit that has a snapshot but
/// no copy on any tape (the CTO's ruling of 2026-11-24, #606 C-1): what
/// there is instead, and the write to make first, from the state the newest
/// version is in. Never `snapshot create` alone, which makes no copy.
fn no_tape_copy_refusal(
    conn: &Connection,
    unit_name: &str,
    snapshot_id: i64,
    version: i64,
    status: &str,
    released_copies: bool,
) -> Result<String> {
    let staging_held = || -> Result<bool> {
        let statuses: Vec<String> = conn
            .prepare("SELECT status FROM stage_sets WHERE snapshot_id = ?1")?
            .query_map(params![snapshot_id], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(statuses
            .iter()
            .any(|s| crate::staging::stage_set_has_live_slices(s)))
    };
    let write = "`tapectl volume write <LABEL>`";
    let restage = format!("`tapectl stage create {unit_name} --version {version}`, then {write}");
    let (state, remedy) = match status {
        "staged" if staging_held()? => (
            format!("v{version} is staged and not yet written"),
            format!("{write}, which writes the staged version"),
        ),
        "staged" => (
            format!("v{version} was staged, and its staging released unwritten"),
            restage,
        ),
        "created" => (
            format!("v{version} was snapshotted and never staged"),
            format!("`tapectl stage create {unit_name}`, then {write}"),
        ),
        // ADR-0012 item 315: the copies on tape are all of versions the
        // operator gave up. A released newest version is a dead row that
        // `snapshot create` does not reuse (it mints a fresh version even
        // when the content matches), so the write starts there.
        other if released_copies => (
            format!(
                "its only copies on tape are of versions given up (reclaimable or purged), \
                 which count for no floor (its newest version, v{version}, is {other})"
            ),
            if matches!(other, "reclaimable" | "purged") {
                format!(
                    "`tapectl snapshot create {unit_name}`, then `tapectl stage create \
                     {unit_name}`, then {write}"
                )
            } else {
                restage
            },
        ),
        other => (
            format!(
                "every copy it had is on a volume that is retired, erased or quarantined (its \
                 newest version, v{version}, is {other})"
            ),
            restage,
        ),
    };
    Ok(format!(
        "unit \"{unit_name}\" has no copy on any tape: {state}. Marking it tape-only would \
         greenlight deleting the only copy of its data, and this cannot be overridden \
         (ADR-0008 Tier 3): not by --force, not by --yes. Write it to tape first: {remedy}."
    ))
}

/// `unit mark-tape-only`'s Tier 3 (ADR-0008), its refusals the `Err`: a
/// unit never archived (no snapshot), a unit with no copy of a version in
/// service on any tape ([`no_tape_copy_refusal`]), and one whose every such
/// copy is on a volume an import not settled brought back
/// ([`RestsOnAnImport::refusal`]). Returns the newest
/// version, `(snapshot id, version, status)`. Read by the plan, before the
/// prompt, and read again by the apply inside the transaction that commits
/// the change (ADR-0012 item 331), so a copy given up while the prompt
/// waited is not marked over.
fn refuse_no_tape_copy(
    conn: &Connection,
    unit: &Unit,
    unit_name: &str,
) -> Result<(i64, i64, String)> {
    let Some((newest_id, newest_version, newest_status)) =
        crate::unit::content_match::latest_snapshot(conn, unit.id)?
    else {
        return Err(TapectlError::Other(format!(
            "unit \"{unit_name}\" has never been archived: no snapshot exists, so no tape \
             holds it. Marking it tape-only would greenlight deleting the only copy of its \
             data, and this cannot be overridden (ADR-0008 Tier 3): not by --force, not by \
             --yes. Write it to tape first: `tapectl snapshot create {unit_name} && tapectl \
             stage create {unit_name} && tapectl volume write <LABEL>`."
        )));
    };
    // A copy of any version STILL IN SERVICE (the ruling's "zero copies on
    // any tape", ADR-0012 item 310 as item 315 amends it): a volume that is
    // a copy (sealed, not retired, erased or quarantined) holding a version
    // that is not `reclaimable` or `purged` -- a released version's copies
    // count for no floor. Whether the NEWEST version is on tape is a Tier-2
    // fact below (#606 R-1), as a dirty source is: an older version on tape
    // is degraded coverage of what is on disk, not none.
    if !crate::policy::coverage::has_a_copy_of_a_version_in_service(conn, unit.id)? {
        // Only to say it truly: are the copies on tape all of versions given
        // up? The count over every version, released ones included.
        let copies_of_any_version: i64 = conn.query_row(
            &format!(
                "SELECT {}",
                crate::policy::coverage::copy_count_expr(&crate::policy::coverage::CoverageQuery {
                    scope: crate::policy::coverage::CoverageScope::Unit {
                        id_expr: "?1",
                        current_only: false,
                    },
                    exclude_volume: None,
                })
            ),
            params![unit.id],
            |row| row.get(0),
        )?;
        return Err(TapectlError::Other(no_tape_copy_refusal(
            conn,
            unit_name,
            newest_id,
            newest_version,
            &newest_status,
            copies_of_any_version > 0,
        )?));
    }
    if let Some(refusal) = RestsOnAnImport::of(conn, unit)?.refusal(unit_name) {
        return Err(TapectlError::Other(refusal));
    }
    Ok((newest_id, newest_version, newest_status))
}

/// `unit mark-tape-only`'s facts ([`plan_mark_tape_only`]), each as the
/// command read it, for the CLI to build its Tier-2 facts and its report
/// from, and the change [`apply_mark_tape_only`] commits.
pub(crate) struct MarkTapeOnly {
    pub(crate) policy: crate::policy::ResolvedPolicy,
    pub(crate) tape_only_note: String,
    pub(crate) min_copies: i64,
    pub(crate) copy_count: i64,
    pub(crate) location_count: i64,
    pub(crate) place_shortfall: Option<crate::policy::coverage::PlaceShortfall>,
    pub(crate) short_locations: Vec<crate::policy::coverage::LocationShort>,
    pub(crate) missing_locations: Vec<String>,
    pub(crate) thinnest_version: Option<ThinnestCurrentVersion>,
    pub(crate) newest_version: i64,
    pub(crate) newest_status: String,
    pub(crate) pending: Option<crate::collection::fingerprint::PendingUnit>,
    pub(crate) evidence: Vec<crate::policy::evidence::CoverageEvidence>,
    pub(crate) evidence_summary: Option<String>,
    pub(crate) newest_copies: i64,
    pub(crate) rests: RestsOnAnImport,
    pub(crate) change: TapeOnly,
}

/// What a unit's copies on tape rest on while a `db import` is not settled:
/// marking it tape-only is what permits deleting its source, so it is not
/// marked on such copies unasked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestsOnAnImport {
    /// On no volume an import not settled brought back.
    No,
    /// The import was not compared in full: which volumes came back, so
    /// whether a copy of this unit is on one, is not known.
    NotKnown { import: String },
    /// Some copies are on volumes it brought back; every version in service
    /// has another.
    SomeCopies { import: String, copies: String },
    /// A version in service has no other copy; another version has one.
    EveryCopyOfAVersion { import: String, copies: String },
    /// No version in service has any other copy: refused.
    EveryCopy { import: String, copies: String },
}

impl RestsOnAnImport {
    fn of(conn: &Connection, unit: &Unit) -> Result<RestsOnAnImport> {
        let marks = crate::db::marks::open(conn, None)?;
        let Some(open) = crate::db::marks::UnsettledImports::of(&marks) else {
            return Ok(RestsOnAnImport::No);
        };
        let import = format!("{}. To settle it: {}", open.fact(), open.way_on());
        let found = crate::policy::coverage::copies_in_doubt(conn, unit.id)?;
        let on = |v: &crate::policy::coverage::CopiesInDoubt| {
            format!(
                "v{} on {}",
                v.version,
                crate::destructive::impacts::named_in_doubt(&v.volumes)
            )
        };
        let list = |every_copy: bool| {
            found
                .iter()
                .filter(|v| v.every_copy == every_copy)
                .map(on)
                .collect::<Vec<_>>()
                .join("; ")
        };
        Ok(if found.iter().any(|v| v.every_copy) {
            let copies = list(true);
            if crate::policy::coverage::has_a_sound_copy_of_a_version_in_service(conn, unit.id)? {
                RestsOnAnImport::EveryCopyOfAVersion { import, copies }
            } else {
                RestsOnAnImport::EveryCopy { import, copies }
            }
        } else if !found.is_empty() {
            RestsOnAnImport::SomeCopies {
                import,
                copies: list(false),
            }
        } else if open.not_compared() {
            RestsOnAnImport::NotKnown { import }
        } else {
            RestsOnAnImport::No
        })
    }

    /// The refusal no flag answers, where every copy of the unit rests on
    /// the import: the source this marking lets go may be all there is of it
    /// (the owner's ruling of 2026-12-25, ADR-0012 item 371).
    fn refusal(&self, unit_name: &str) -> Option<String> {
        let RestsOnAnImport::EveryCopy { import, copies } = self else {
            return None;
        };
        Some(format!(
            "every copy of unit \"{unit_name}\" is on a volume an import not settled brought \
             back, and may not be there: {copies}. Marking it tape-only would greenlight \
             deleting its source, which may be the only copy, and this cannot be overridden \
             (ADR-0008 Tier 3): not by --force, not by --yes. {import}"
        ))
    }

    /// What the consent states of the readings that do not refuse.
    pub(crate) fn facts(&self) -> Vec<String> {
        match self {
            RestsOnAnImport::No => Vec::new(),
            RestsOnAnImport::NotKnown { import } => vec![import.clone()],
            RestsOnAnImport::SomeCopies { import, copies } => vec![
                import.clone(),
                format!("copies of this unit that may not be there: {copies}"),
            ],
            RestsOnAnImport::EveryCopyOfAVersion { import, copies }
            | RestsOnAnImport::EveryCopy { import, copies } => vec![
                import.clone(),
                format!(
                    "every copy this catalog knows of a version may not be there: {copies}. \
                     Nothing else on tape holds that version"
                ),
            ],
        }
    }
}

/// The unit [`apply_mark_tape_only`] marks.
pub(crate) struct TapeOnly {
    unit: Unit,
    unit_name: String,
}

impl TapeOnly {
    /// The unit's status as the plan read it, before the change.
    pub(crate) fn status(&self) -> &str {
        &self.unit.status
    }

    /// What the consent and a refusal at the commit call the act.
    pub(crate) fn action(&self) -> String {
        format!("mark unit \"{}\" tape-only", self.unit_name)
    }
}

/// Read `unit mark-tape-only`'s facts, in the order the command always
/// read them. Writes nothing. The Tier-3 refusals (never archived; no copy
/// of a version in service on any tape) are the `Err`, returned where they
/// are read, before the source directory is scanned.
pub(crate) fn plan_mark_tape_only(
    conn: &Connection,
    config: &Config,
    unit_name: &str,
) -> Result<MarkTapeOnly> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // Issue #348: the unit's RESOLVED policy (dotfile > archive set >
    // defaults), the same `policy::resolve` `audit` checks against — not
    // `[defaults]` read directly, which let a unit in an archive set asking
    // for 3 copies be marked tape-only with 2. A policy that cannot be
    // resolved refuses here (the error names the layer that broke): a
    // delete-greenlighting gate must not guess at a policy.
    let policy = crate::policy::resolve(conn, config, &unit)?;
    // ADR-0012 2026-10-12 items 43 and 46: every COPY floor below is the one
    // the unit will be held to once it IS tape-only, so each goes through
    // the one tape-only rule (`policy::coverage::copy_floor`,
    // `location_target`) asked for status `tape_only` — not
    // `unit.status`, which is still what it was. A unit is not marked
    // tape-only, freeing its source, with fewer copies than tape-only policy
    // demands without the consent below naming the shortfall (item 47: a
    // Tier-2 gate, not an absolute one). `tape_only_note` names the
    // multiplier in the copy fact.
    let tape_only_note = crate::policy::coverage::tape_only_note(config, "tape_only");
    let min_copies =
        crate::policy::coverage::copy_floor(config, policy.copy_floor_base(), "tape_only");
    // The distinct-place floor has no per-unit or per-archive-set layer: it
    // exists only in `[defaults]`, and `policy::coverage::location_floor`
    // reads it from there, for the status the unit is about to have. The
    // per-location targets below (the resolved `copies_at` map) are the
    // per-unit location policy. The
    // floor counts distinct places, which the multiplier never raises (item
    // 46): at the defaults a tape-only unit needs 4 copies in 2 places, not
    // 4 in 4. Issue #425: the predicate is the one `audit`'s `location_count`
    // and `snapshot mark-reclaimable` ask too, so a tape-only unit is held to
    // the floor after the marking exactly as at it.

    // Count copies and locations. ADR-0004: a write's own `status =
    // 'completed'` only proves the volume was sealed AT WRITE TIME —
    // `volumes.status` keeps moving afterwards (retired/quarantined/
    // erased/missing), so eligibility must be re-checked at USE time via
    // the shared predicate (issue #89).
    //
    // Issue #73: both counts now come from the shared deposit-aware
    // expressions, so a recorded warehouse deposit counts as a copy and as
    // a location here exactly as it does in `audit` and the reports. This
    // also retires this site's private `COUNT(DISTINCT w.id)` shape — it
    // counted WRITES, so a unit staged twice onto one cartridge read as
    // two copies and this gate was quietly more permissive than every
    // other one. Copies are distinct volumes everywhere now.
    let unit_scope = crate::policy::coverage::CoverageQuery::current_unit("?1");
    let sql = format!(
        "SELECT {}",
        crate::policy::coverage::copy_count_expr(&unit_scope)
    );
    let copy_count: i64 = conn.query_row(&sql, params![unit.id], |row| row.get(0))?;
    // The count is shown whatever the floor (`locations` below), so it is
    // asked for itself and then judged by the one comparison
    // `short_of_location_floor` makes — as `tape_only`, the status the unit
    // is about to have.
    let location_count = crate::policy::coverage::places_held(
        conn,
        crate::policy::coverage::NamedScope::Unit(unit.id),
    )?;
    let place_shortfall =
        crate::policy::coverage::PlaceShortfall::judge(config, "tape_only", location_count);

    // Issue #348: the locations checked BY NAME, through the one predicate
    // `audit`'s `location_presence` also uses — and, the unit being about to
    // be tape-only, with each target multiplied (ADR-0012 2026-10-07 item
    // 34). #493 (items 149, 156): the locations and their counts are the
    // resolved `copies_at` map, an archive set's `required_locations` folded
    // in at one copy each, so a dotfile's map is judged here as `audit`
    // judges it.
    let short_locations = crate::policy::coverage::short_of_copies_at(
        conn,
        config,
        crate::policy::coverage::NamedScope::Unit(unit.id),
        &policy,
        "tape_only",
        None,
    )?;
    let missing_locations = crate::policy::coverage::locations_without_a_copy(&short_locations);

    // Issue #153 / ADR-0012: `copy_count` above is already the MINIMUM
    // across the unit's current versions -- this names WHICH version that
    // minimum belongs to, so the operator isn't left staring at a single
    // number for a unit that may carry several.
    let thinnest_version = thinnest_current_version(conn, unit.id)?;

    // TIER 3 (ADR-0008): zero coverage is ABSOLUTE. Checked BEFORE the
    // consent gate, and deliberately outside it.
    //
    // A unit no tape holds has no claim to be stale. Marking it tape-only is
    // not a riskier version of a thin safety margin — it is incoherent, and
    // it greenlights deleting the only copy of data that exists nowhere
    // else. ADR-0008 draws exactly this line: `--force` means "I accept a
    // degraded but non-zero margin", never "I accept total loss". The CTO's
    // ruling of 2026-11-24 (#606 C-1) draws it at the tape, not at the
    // snapshot row: a unit with a snapshot but no copy on any tape (staged
    // and never written, snapshotted and never staged, or every copy on a
    // volume retired, erased or quarantined) is refused here too, and the
    // remedy named is always a write, never `snapshot create` alone, which
    // used to lift the refusal with no tape copy made.
    //
    // The copy-count check below cannot stand in for this. It catches a
    // never-archived unit only INCIDENTALLY (zero completed writes fails
    // `copy_count < min_copies`), and the resolved `min_copies` is
    // operator-configurable — at 0 that comparison passes vacuously.
    //
    // Issue #462: "never archived" is a fact about the CATALOG — the unit has
    // no snapshot row — and is decided from it, not from the directory walk
    // below. `fingerprint::classify` returns `Ok(None)` for a unit with no
    // `current_path` or whose directory is not there (vanished, or on an
    // unmounted filesystem), so reading `PendingReason::New` off it skipped
    // this refusal for exactly the unit that would then read as tape-only
    // with no tape copy once the disk came back.
    let (newest_id, newest_version, newest_status) = refuse_no_tape_copy(conn, &unit, unit_name)?;

    // Reuses `fingerprint::classify` — the same scan backing `unit info
    // --dirty` and `report dirty` — so these can never disagree about
    // whether a unit is dirty. Passing `config.defaults.global_excludes`
    // keeps this in lockstep with the other two callers (issue #49). Run
    // only now: a unit with no snapshot has been refused above, so the scan
    // here is for DIRTY (a snapshot exists and the directory has moved on),
    // and a unit that has a snapshot is never `New`.
    let pending =
        crate::collection::fingerprint::classify(conn, &unit, &config.defaults.global_excludes)?;

    // ADR-0004 Tier 1: evidence age for the coverage this unit is about to
    // rely on. Display-only: never gates, never changes the tier logic,
    // never affects the exit code. Computed before the consent gate so it
    // is among the facts shown at the moment consent is asked — marking
    // tape-only is exactly when local data may be deleted.
    let evidence = crate::policy::evidence::remaining_coverage_evidence(conn, unit.id, None)?;
    let now = chrono::Utc::now().naive_utc();
    let evidence_summary = crate::policy::evidence::describe(unit_name, &evidence, now);

    // #606 R-1: the newest version on no tape. The copy count above is over
    // `current` versions only, and the scan above reads a source that equals
    // its newest snapshot as clean whatever that snapshot's status, so a
    // newest version staged and not yet written (or released, or with every
    // copy gone) left an older version's copies to meet the floor while the
    // content on disk now was on no tape. Judged from the catalog, not the
    // walk (#462): the newest version's own copies, and its status.
    let newest_copies: i64 = conn.query_row(
        &format!(
            "SELECT {}",
            crate::policy::coverage::copy_count_expr(&crate::policy::coverage::CoverageQuery {
                scope: crate::policy::coverage::CoverageScope::Snapshot { id_expr: "?1" },
                exclude_volume: None,
            })
        ),
        params![newest_id],
        |row| row.get(0),
    )?;
    Ok(MarkTapeOnly {
        policy,
        tape_only_note,
        min_copies,
        copy_count,
        location_count,
        place_shortfall,
        short_locations,
        missing_locations,
        thinnest_version,
        newest_version,
        newest_status,
        pending,
        evidence,
        evidence_summary,
        newest_copies,
        rests: RestsOnAnImport::of(conn, &unit)?,
        change: TapeOnly {
            unit,
            unit_name: unit_name.to_string(),
        },
    })
}

/// Commit `unit mark-tape-only`: Tier 3 read again inside the IMMEDIATE
/// transaction ([`refuse_no_tape_copy`], ADR-0012 item 331), then the
/// status and its audit row.
pub(crate) fn apply_mark_tape_only(conn: &Connection, change: &TapeOnly) -> Result<Commit<()>> {
    let (unit, unit_name) = (&change.unit, change.unit_name.as_str());
    // The status and its audit row are one transaction (#606 R-6), as the
    // other state changes in this file are: an event that cannot be written
    // (a busy database, which invites a retry) leaves the status as it was,
    // never `tape_only` with no row saying from what.
    //
    // Item 331: IMMEDIATE, and Tier 3 read again inside it before anything
    // is written, as the retire family reads its floor (item 323): the
    // prompt can wait while another command retires, erases or quarantines
    // the unit's last copy on tape. Its Tier-2 facts stay read once.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    if let Err(floor) = refuse_no_tape_copy(&tx, unit, unit_name) {
        drop(tx);
        return Ok(Commit::FloorMoved(the_floor_moved(
            &change.action(),
            &floor,
        )));
    }
    // Item 331, "Restate every write": the status written only over the
    // status the plan read.
    restate_status(
        &tx,
        &change.action(),
        (
            StatusTable::Units,
            unit.id,
            &format!("unit \"{unit_name}\""),
        ),
        &unit.status,
        "tape_only",
        IfTheRowChanged::Refuse,
    )?;
    events::log_field_change(
        &tx,
        "unit",
        unit.id,
        unit_name,
        "mark_tape_only",
        "status",
        Some(&unit.status),
        "tape_only",
        Some(unit.tenant_id),
    )?;
    tx.commit()?;
    Ok(Commit::Done(()))
}
