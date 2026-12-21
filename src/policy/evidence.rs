//! ADR-0004 Tier-1 evidence-age display (issue #91).
//!
//! ADR-0004 requires that evidence *age* be **displayed** wherever a
//! destructive operation consumes copy coverage — never blocking, never
//! gating, never a flag. ADR-0008 keeps this as Tier 1: unlike Tier 2
//! (`cli::consent::confirm`), Tier 1 facts never reach a consent gate at
//! all, they are printed unconditionally alongside the impact analysis.
//!
//! This module is split into a query half ([`remaining_coverage_evidence`],
//! [`per_volume_verification`]) and a pure formatter half ([`describe`],
//! [`compact_age`]) so the wording can be unit tested without a database.

use rusqlite::{params, Connection};

use crate::error::Result;

/// Which EVIDENCE CLASS a piece of remaining coverage belongs to
/// (ADR-0006). The two are not interchangeable and the display must never
/// let them read as if they were:
///
/// - `Tape` — evidence comes from physical re-verification at contact and
///   decays with the medium. It can be refreshed: load the cartridge, run
///   `volume verify`, and the age resets.
/// - `WarehouseDeposit` — evidence is the deposit receipt plus provider
///   attestation, "aging without refresh (re-verification costs retrieval
///   and realistically never happens)". There is no verification session
///   for a deposit and there never will be, so the honest thing to state
///   is when it was deposited and that nothing has checked it since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceKind {
    Tape,
    WarehouseDeposit,
}

/// One contribution to a unit's remaining coverage, after the volume being
/// retired/consumed is excluded.
///
/// For a `Tape` row, `last_verified` is that volume's most recent PASSED
/// FULL readback (`None` = never verified) and `deposited_at` / `location`
/// are `None`. A quick confirm or quick verify is not one: it reads File 0,
/// the front index and the seal, none of the volume's data (ADR-0012
/// 2026-10-06 items 1 and 24).
///
/// For a `WarehouseDeposit` row, `last_verified` is ALWAYS `None` — by
/// design, not by accident — and `deposited_at` carries the recorded
/// deposit time. The two are deliberately separate fields: folding a
/// deposit date into `last_verified` would make a never-checked cloud
/// object render exactly like a verified cartridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageEvidence {
    pub kind: EvidenceKind,
    pub volume_label: String,
    pub last_verified: Option<String>,
    pub deposited_at: Option<String>,
    pub location: Option<String>,
    /// How many copies the unit's LEAST-covered current version has in this
    /// remaining coverage — [`crate::policy::coverage::copy_count_expr`]'s
    /// per-version minimum (ADR-0012: a unit is as covered as its
    /// least-covered live version), the number [`describe`] states as "rests
    /// on N copies" (issue #463). One figure for the whole unit, carried on
    /// each of its rows by [`remaining_coverage_evidence`] so a row set can
    /// be described without the query that made it; `None` on a row not built
    /// for that line ([`per_volume_verification`]).
    pub least_covered_copies: Option<i64>,
}

/// The shared query behind [`remaining_coverage_evidence`] and
/// [`per_volume_verification`]: one row per volume holding a completed
/// write for `unit_id`, or a `range` of one (#478, ADR-0012 item 127: a
/// range's slices are on the volume and count slice by slice), with that
/// volume's most recent PASSED FULL readback, dated by its start
/// ([`full_readback_date`]; `None` = never verified; a quick one does not
/// count). Without `range` a volume holding only ranges had no row, and
/// `catalog locate` read its Verified column as never.
///
/// `only_eligible` selects which of the two callers' questions this
/// answers:
/// - `true` — "what coverage still counts toward ADR-0004?"
///   ([`remaining_coverage_evidence`]) — gated through
///   [`crate::policy::coverage::eligible`], per that module's doc for
///   plain inner joins with no `GROUP BY`.
/// - `false` — "when was every volume holding a copy last checked,
///   regardless of whether it still counts?" ([`per_volume_verification`])
///   — no eligibility gate, so a retired/quarantined/erased volume still
///   gets a row instead of silently losing its evidence.
///
/// `exclude_volume_id` matches [`remaining_coverage_evidence`]'s own
/// parameter (`Some` excludes the volume being retired/consumed by
/// identity; `None` excludes nothing).
///
/// `current_only` scopes the rows to the unit's CURRENT snapshots
/// (`snapshots.status = 'current'`, the scope `copy_count_expr` counts in),
/// leaving out a volume that holds only a version the operator has released
/// (`reclaimable`/`purged`). It is what keeps the Tier-1 line true when read
/// alone (issue #463): "rests on 3 copies; weakest is A" must not count or
/// name a volume whose only claim is a version nobody is relying on. The
/// two callers differ on purpose, as they do on `only_eligible`:
/// [`remaining_coverage_evidence`] asks what coverage the unit's live
/// versions still have, while [`per_volume_verification`] feeds `catalog
/// locate`, which shows every volume that physically holds anything of the
/// unit, a released version included.
///
/// `outcome = 'passed'` and `verify_type = 'full'` live in the `LEFT
/// JOIN`'s `ON` clause, not a `WHERE` — a `WHERE` filter on a LEFT-JOINed
/// column would silently turn
/// this back into an inner join and a volume with zero passed sessions
/// would vanish instead of rendering as "never verified". This is the
/// exact trap `cli::audit`'s `verify_age` query falls into (issue #91).
fn tape_rows(
    conn: &Connection,
    unit_id: i64,
    only_eligible: bool,
    current_only: bool,
    exclude_volume_id: Option<i64>,
) -> Result<Vec<CoverageEvidence>> {
    let exclude_clause = match exclude_volume_id {
        Some(_) => "AND w.volume_id != ?2",
        None => "",
    };
    let eligible_clause = if only_eligible {
        format!("AND {}", crate::policy::coverage::eligible("v"))
    } else {
        String::new()
    };
    let current_clause = if current_only {
        "AND s.status = 'current'"
    } else {
        ""
    };
    let sql = format!(
        "SELECT v.label, MAX({dated}) as last_verified
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN volumes v ON v.id = w.volume_id
         LEFT JOIN verification_sessions vs
                ON vs.volume_id = v.id AND vs.outcome = 'passed'
               AND vs.verify_type = 'full'
         WHERE s.unit_id = ?1 AND {holds_w}
           {current_clause}
           {exclude_clause}
           {eligible_clause}
         GROUP BY v.id, v.label
         ORDER BY v.label",
        dated = full_readback_date("vs"),
        holds_w = crate::policy::coverage::holds_slices("w")
    );
    let mut stmt = conn.prepare(&sql)?;
    let tape_row = |row: &rusqlite::Row| -> rusqlite::Result<CoverageEvidence> {
        Ok(CoverageEvidence {
            kind: EvidenceKind::Tape,
            volume_label: row.get(0)?,
            last_verified: row.get(1)?,
            deposited_at: None,
            location: None,
            least_covered_copies: None,
        })
    };
    match exclude_volume_id {
        Some(exclude_id) => Ok(stmt
            .query_map(params![unit_id, exclude_id], tape_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?),
        None => Ok(stmt
            .query_map(params![unit_id], tape_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?),
    }
}

/// Per-volume verification evidence for EVERY volume holding a completed
/// write for `unit_id` (or a `range` of one, #478), regardless of the
/// volume's CURRENT lifecycle status — `catalog locate`'s source (issue
/// #196).
///
/// Deliberately NOT [`remaining_coverage_evidence`]: that function answers
/// "what coverage still counts toward ADR-0004 right now", and gates every
/// row through [`crate::policy::coverage::eligible`] (`status = 'sealed'`)
/// accordingly. `catalog locate` shows every volume that physically holds
/// a copy on purpose — retired/quarantined/erased included (issue #57,
/// `cli::catalog::LocationRow`) — and evidence age is a historical fact
/// about the MEDIUM ("when was this tape last checked"), not a claim about
/// whether it still counts as a copy today; `locate`'s own Status and
/// Serviceable columns already say that. Applying `coverage::eligible`
/// here would make exactly the volumes `locate` most needs to explain — a
/// quarantined tape an operator might still be about to walk to the shelf
/// for — silently lose their evidence instead of showing it.
///
/// Only tape rows: every row `locate` shows comes from a completed or
/// `range` `writes` row, so it is always `EvidenceKind::Tape`. A volume's
/// warehouse deposits (ADR-0006) are a different evidence class with their
/// own column in `locate` already — see that module's doc — and must
/// never be folded into a verification age here, so this function does not
/// query them.
pub fn per_volume_verification(conn: &Connection, unit_id: i64) -> Result<Vec<CoverageEvidence>> {
    tape_rows(conn, unit_id, false, false, None)
}

/// The column a FULL readback's freshness is judged by, for the
/// `verification_sessions` row aliased `session_alias`: its `started_at`
/// (ADR-0012 2026-10-07 item 30). A readback that continues an interrupted
/// one records, as its start, the oldest `checked_at` among the files it
/// skipped (item 1, `volume::session::STARTED_AT_FROM_CHECKPOINTS`), so its
/// start is when its oldest file was last read; its `completed_at` is only
/// when it finished, and dating by that would overstate what was read when.
///
/// The one spelling every freshness reader uses — `audit`'s `verify_age`,
/// the Tier-1 evidence here ([`remaining_coverage_evidence`],
/// [`per_volume_verification`]), `report verify-status`'s order and `volume
/// list`'s VERIFIED. Each still reads full readbacks only: a quick one reads
/// none of a volume's bytes, so it is no evidence at any date.
pub fn full_readback_date(session_alias: &str) -> String {
    format!("{session_alias}.started_at")
}

/// A volume past its verify interval ([`volumes_past_verify_interval`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverdueVolume {
    pub label: String,
    /// Its cartridge's barcode, when one is recorded.
    pub barcode: Option<String>,
    /// Its location's name, when one is recorded.
    pub place: Option<String>,
    /// Its newest passed full readback, dated by its start
    /// ([`full_readback_date`]), as stored.
    pub last_full: String,
    /// The shortest `verify_interval_days` of the units on it.
    pub interval_days: i64,
    /// Whole days since `last_full`; `None` when that date does not parse.
    pub age_days: Option<i64>,
}

/// `audit`'s per-volume clock (`volume_verify_age`), read by `audit` and by
/// `status`'s "due a verify" alike (one rule, hoisted at 1.9.0's Wave 6): each
/// volume that counts as a copy ([`crate::policy::coverage::eligible`]) and
/// holds a completed write or a range, its newest passed full readback dated
/// by its start, against the shortest `verify_interval_days` of the units on
/// it (an archive set's, else `defaults_interval`). Past it by whole days, or
/// with a date that does not parse, it is overdue; a volume no unit gives a
/// clock is never overdue. A volume with NO passed full readback is
/// [`sealed_without_full_verify`]'s, not this. Ordered by label.
pub fn volumes_past_verify_interval(
    conn: &Connection,
    defaults_interval: Option<i64>,
) -> Result<Vec<OverdueVolume>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT v.label, c.barcode, l.name,
                MAX({dated}) AS last_full,
                (SELECT MIN(COALESCE(a.verify_interval_days, ?1))
                   FROM writes w2
                   JOIN snapshots s2 ON s2.id = w2.snapshot_id
                   JOIN units u2 ON u2.id = s2.unit_id
                   LEFT JOIN archive_sets a ON a.id = u2.archive_set_id
                  WHERE w2.volume_id = v.id
                    AND {holds_w2}) AS interval_days
           FROM volumes v
           JOIN verification_sessions vs
             ON vs.volume_id = v.id AND vs.outcome = 'passed' AND vs.verify_type = 'full'
           LEFT JOIN cartridge_volumes cv ON cv.volume_id = v.id
           LEFT JOIN cartridges c ON c.id = cv.cartridge_id
           LEFT JOIN locations l ON l.id = v.location_id
          WHERE {eligible}
            AND EXISTS (SELECT 1 FROM writes w
                         WHERE w.volume_id = v.id AND {holds_w})
          GROUP BY v.id
          ORDER BY v.label",
        dated = full_readback_date("vs"),
        eligible = crate::policy::coverage::eligible("v"),
        holds_w2 = crate::policy::coverage::holds_slices("w2"),
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let rows = stmt
        .query_map(params![defaults_interval], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let now = chrono::Utc::now().naive_utc();
    let mut out = Vec::new();
    for (label, barcode, place, last_full, interval) in rows {
        let Some(interval_days) = interval else {
            continue; // no unit on it gives the volume a clock
        };
        // Whole days, strictly more than the interval (the per-unit
        // `verify_age`'s rule); a date that does not parse is overdue.
        let age_days = chrono::NaiveDateTime::parse_from_str(&last_full, "%Y-%m-%d %H:%M:%S")
            .ok()
            .map(|dt| (now - dt).num_days());
        if age_days.is_some_and(|age| age <= interval_days) {
            continue;
        }
        out.push(OverdueVolume {
            label,
            barcode,
            place,
            last_full,
            interval_days,
            age_days,
        });
    }
    Ok(out)
}

/// The labels of every volume that counts as a copy
/// ([`crate::policy::coverage::eligible`]) but has no PASSED FULL readback
/// recorded — no `verification_sessions` row with `verify_type = 'full'`
/// and `outcome = 'passed'` — in label order, optionally only `label`.
///
/// ADR-0012, 2026-10-06 item 1 (issue #387): a write's confirm is quick by
/// default, and a passing quick confirm seals. Such a volume has had its
/// map read back, never its bytes, so the one host→medium end-to-end check
/// (tri-layer L3) has not run on it. `audit` (`no_full_verify`) and
/// `report verify-status` both name these through this one query, and a
/// clean `volume verify` (full) takes a volume off the list. A quick
/// verify does not: it reads the same two files the quick confirm did.
pub fn sealed_without_full_verify(conn: &Connection, label: Option<&str>) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT v.label FROM volumes v
         WHERE {eligible}
           AND (?1 IS NULL OR v.label = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM verification_sessions vs
               WHERE vs.volume_id = v.id AND vs.verify_type = 'full'
                 AND vs.outcome = 'passed')
         ORDER BY v.label",
        eligible = crate::policy::coverage::eligible("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let labels = stmt
        .query_map(params![label], |r| r.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(labels)
}

/// A volume whose newest full readback failed ([`newest_full_verify_failed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedFullVerify {
    pub label: String,
    pub started_at: String,
    pub slices_checked: i64,
    pub slices_failed: i64,
}

/// Every volume that counts as a copy ([`crate::policy::coverage::eligible`])
/// whose newest FULL readback that reached a verdict, `passed` or `failed`,
/// by `started_at` then id, `failed`, in label order. Review 15 Q5 (B7-2,
/// ADR-0012 item 365): a failure that did not prove the medium bad leaves the
/// volume a copy (no quarantine, the 2026-09-17 correction), and every other
/// freshness reader takes the newest PASS, so an older pass kept the volume
/// fresh. `audit` (`last_verify_failed`) names these. One statement however
/// many volumes there are (the budget pin in `tests/catalog_budget.rs`).
pub fn newest_full_verify_failed(conn: &Connection) -> Result<Vec<FailedFullVerify>> {
    let sql = format!(
        "SELECT v.label, vs.started_at, vs.slices_checked, vs.slices_failed
         FROM volumes v
         JOIN verification_sessions vs ON vs.id = (
             SELECT x.id FROM verification_sessions x
             WHERE x.volume_id = v.id AND x.verify_type = 'full'
               AND x.outcome IN ('passed', 'failed')
             ORDER BY x.started_at DESC, x.id DESC LIMIT 1)
         WHERE {eligible} AND vs.outcome = 'failed'
         ORDER BY v.label",
        eligible = crate::policy::coverage::eligible("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(FailedFullVerify {
                label: r.get(0)?,
                started_at: r.get(1)?,
                slices_checked: r.get(2)?,
                slices_failed: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Per-volume remaining-coverage evidence for `unit_id`, optionally
/// excluding `exclude_volume_id` (the volume being retired/consumed) by
/// identity.
///
/// `exclude_volume_id`:
/// - `Some(vol_id)` — the caller is retiring/consuming `vol_id` and wants
///   the coverage that would REMAIN after it (`compact_finish`,
///   `retire_impacts`).
/// - `None` — there is no volume to exclude; the caller wants ALL eligible
///   coverage for the unit (`unit_mark_tape_only`, which asks "what
///   coverage exists at all?", not "what would remain"). This is a real
///   SQL branch, not a sentinel volume id that happens to match nothing —
///   see issue #99.
///
/// Divergences from `cli::audit`'s `verify_age` query (deliberate, see
/// module doc and issue #91's trap list):
/// - one row **per eligible volume**, not a unit-level `MAX` — the point is
///   attribution ("rests on L6-0003"), not just an age;
/// - `verification_sessions` is **LEFT JOIN**ed (with the `outcome =
///   'passed'` filter living in the join's `ON` clause, not `WHERE`) so an
///   eligible volume with zero passed sessions still appears, rendering as
///   "never verified" rather than vanishing — a `WHERE` filter on a
///   LEFT-JOINed column would silently turn this back into an inner join;
/// - [`crate::policy::coverage::eligible`] is applied to the `volumes`
///   alias directly in the join condition, per that module's doc for plain
///   inner joins with no `GROUP BY`;
/// - the volume being excluded, when present, is excluded by identity
///   (`w.volume_id != ?`), matching `retire_impacts`.
///
/// **Current versions only (issue #463).** Both halves — the tape rows and
/// the deposits — are scoped to the unit's `'current'` snapshots, so the
/// line they feed (`cli::consent::confirm` prints it alone) never counts or
/// names a volume whose only claim on the unit is a version the operator
/// released. A row is a volume or a deposit, so a unit with several current
/// versions (the ordinary state until older ones are released) has rows for
/// the union of the volumes carrying any of them; the count the line states
/// is the per-version minimum `copy_count_expr` takes, carried on every row
/// as [`CoverageEvidence::least_covered_copies`].
///
/// The eligibility gate and the query shape itself now live in the shared
/// [`tape_rows`] helper (issue #196 added a second caller,
/// [`per_volume_verification`], that needs the same LEFT JOIN shape
/// without the eligibility gate) — this function is a thin wrapper that
/// keeps its exact prior behavior: `only_eligible: true`.
pub fn remaining_coverage_evidence(
    conn: &Connection,
    unit_id: i64,
    exclude_volume_id: Option<i64>,
) -> Result<Vec<CoverageEvidence>> {
    let mut rows: Vec<CoverageEvidence> = tape_rows(conn, unit_id, true, true, exclude_volume_id)?;

    // ADR-0006 warehouse deposits (issue #73). A separate query rather than
    // a UNION with the query above: the two halves select different
    // columns and carry genuinely different evidence, and the point of the
    // whole module is that they stay distinguishable all the way to the
    // printed line. Scope and exclusion match the tape half exactly --
    // including that the deposit's SOURCE VOLUME must still pass
    // `coverage::eligible`, the same gate `coverage::copy_count_expr`
    // applies, so the two can never disagree about what coverage exists.
    let deposit_exclude = match exclude_volume_id {
        Some(_) => "AND w.volume_id != ?2",
        None => "",
    };
    let deposit_sql = format!(
        "SELECT v.label, l.name, d.deposited_at
         FROM volume_deposits d
         JOIN volumes v ON v.id = d.volume_id
         JOIN locations l ON l.id = d.location_id
         WHERE {} AND d.volume_id IN (
             SELECT w.volume_id
             FROM writes w
             JOIN stage_sets ss ON ss.id = w.stage_set_id
             JOIN snapshots s ON s.id = ss.snapshot_id
             WHERE s.unit_id = ?1 AND {holds_w}
               AND s.status = 'current' {deposit_exclude}
         )
         ORDER BY v.label, l.name",
        crate::policy::coverage::eligible("v"),
        holds_w = crate::policy::coverage::holds_slices("w")
    );
    let mut deposit_stmt = conn.prepare(&deposit_sql)?;
    let deposit_row = |row: &rusqlite::Row| -> rusqlite::Result<CoverageEvidence> {
        Ok(CoverageEvidence {
            kind: EvidenceKind::WarehouseDeposit,
            volume_label: row.get(0)?,
            last_verified: None,
            location: row.get(1)?,
            deposited_at: row.get(2)?,
            least_covered_copies: None,
        })
    };
    let deposits: Vec<CoverageEvidence> = match exclude_volume_id {
        Some(exclude_id) => deposit_stmt
            .query_map(params![unit_id, exclude_id], deposit_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?,
        None => deposit_stmt
            .query_map(params![unit_id], deposit_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };
    rows.extend(deposits);
    let least = least_covered_copies(conn, unit_id, exclude_volume_id)?;
    for row in &mut rows {
        row.least_covered_copies = Some(least);
    }
    Ok(rows)
}

/// The copy count of `unit_id`'s least-covered CURRENT version once
/// `exclude_volume_id` (when given) is set aside: [`copy_count_expr`]'s own
/// answer, so the Tier-1 line states the number the policy and the Tier-3
/// floor use (issue #463), not the union of volumes holding any current
/// version that the rows themselves add up to.
///
/// [`copy_count_expr`]: crate::policy::coverage::copy_count_expr
fn least_covered_copies(
    conn: &Connection,
    unit_id: i64,
    exclude_volume_id: Option<i64>,
) -> Result<i64> {
    use crate::policy::coverage::{copy_count_expr, CoverageQuery, CoverageScope};
    let query = CoverageQuery {
        scope: CoverageScope::Unit {
            id_expr: "?1",
            current_only: true,
        },
        exclude_volume: exclude_volume_id.map(|_| "?2"),
    };
    let sql = format!("SELECT {}", copy_count_expr(&query));
    Ok(match exclude_volume_id {
        Some(exclude_id) => conn.query_row(&sql, params![unit_id, exclude_id], |r| r.get(0))?,
        None => conn.query_row(&sql, params![unit_id], |r| r.get(0))?,
    })
}

/// The relative weakness of one piece of evidence, used to pick the
/// weakest volume to name in [`describe`]. Never-verified is weakest;
/// otherwise older is weaker than newer. An unparseable stamp is treated as
/// weaker than any parseable age (it is a data-quality problem the operator
/// should see), but distinct from never-verified so it never gets misread
/// as "never".
enum Weakness {
    Never,
    Unparseable,
    Age(i64),
}

/// The age computation itself, shared by [`weakness`] (which reads it off a
/// [`CoverageEvidence`]) and [`compact_age`] (which takes the raw stamp
/// directly, for a per-copy display column that has no `CoverageEvidence`
/// to hand). One parser, one place: a second copy of the
/// `%Y-%m-%d %H:%M:%S` format string is exactly how a display surface and
/// the weakest-evidence selection could someday disagree about what "old"
/// means.
fn weakness_of(last_verified: Option<&str>, now: chrono::NaiveDateTime) -> Weakness {
    match last_verified {
        None => Weakness::Never,
        Some(raw) => match chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
            Ok(dt) => Weakness::Age((now - dt).num_days()),
            Err(_) => Weakness::Unparseable,
        },
    }
}

fn weakness(evidence: &CoverageEvidence, now: chrono::NaiveDateTime) -> Weakness {
    weakness_of(evidence.last_verified.as_deref(), now)
}

fn weakness_rank(w: &Weakness) -> i64 {
    match w {
        Weakness::Never => i64::MAX,
        Weakness::Unparseable => i64::MAX - 1,
        Weakness::Age(days) => *days,
    }
}

/// Format one ADR-0004 evidence line naming the WEAKEST piece of remaining
/// coverage for `unit_name` — never-verified ranks weakest, otherwise the
/// oldest passing verification is weakest. Returns `None` when `evidence`
/// is empty: a zero-copy unit has no evidence to describe, and that case is
/// already covered by the existing ZERO-copies line.
///
/// Takes `now` as a parameter rather than reading `Utc::now()` internally
/// so the age arithmetic is deterministically testable.
///
/// The single-copy case is worded exactly as ADR-0004 words it
/// (`rests on L6-0003, last verified N days ago`). The multi-copy case
/// MUST NOT reuse that wording: "rests on <label>" asserts sole
/// dependence, and with two copies — one verified yesterday, one never —
/// naming only the weakest would tell the operator their coverage hangs
/// on an unverified tape when it does not. That misreading is not
/// hypothetical at the one place it matters most: `cli::consent::confirm`
/// prints each fact as a STANDALONE line, with none of the surrounding
/// copy-count context that `print_retire_impact` and the `--json`
/// `evidence` array supply. So the plural case states the count first and
/// labels the named volume as the weakest of them.
///
/// **The count is the least-covered current version's (issue #463)**, carried
/// on the rows as [`CoverageEvidence::least_covered_copies`], not the number of
/// rows: v1 on A and B and v2 on C alone is three rows and one copy of v2,
/// and the line says "rests on 1 copy" with the three held across the
/// versions beside it. Rows without the figure (built by hand, as the unit
/// tests do) count themselves.
pub fn describe(
    unit_name: &str,
    evidence: &[CoverageEvidence],
    now: chrono::NaiveDateTime,
) -> Option<String> {
    if evidence.is_empty() {
        return None;
    }
    let tapes: Vec<&CoverageEvidence> = evidence
        .iter()
        .filter(|e| e.kind == EvidenceKind::Tape)
        .collect();
    let deposits: Vec<&CoverageEvidence> = evidence
        .iter()
        .filter(|e| e.kind == EvidenceKind::WarehouseDeposit)
        .collect();

    // Whom to NAME as the weakest. A warehouse deposit and a
    // never-verified tape are not on one scale (ADR-0006: different
    // evidence classes), and totally ordering them means a mixed case can
    // name the deposit and leave the never-verified TAPE unmentioned on
    // the one line `cli::consent::confirm` guarantees the operator reads.
    // So: if any tape is present, the named weakest is the weakest TAPE,
    // and the composition clause states the deposits. Only an
    // all-deposit unit names a deposit.
    let weakest_tape = tapes
        .iter()
        .max_by_key(|e| weakness_rank(&weakness(e, now)));
    let named: &CoverageEvidence = match weakest_tape {
        Some(t) => t,
        // Oldest deposit first: `deposited_at` sorts lexicographically as
        // an ISO-ish stamp, and a missing stamp sorts weakest of all.
        None => deposits
            .iter()
            .min_by_key(|e| e.deposited_at.clone().unwrap_or_default())
            .copied()?,
    };

    if evidence.len() == 1 {
        return Some(match named.kind {
            EvidenceKind::Tape => format!(
                "coverage for unit \"{unit_name}\" rests on {}, {}",
                named.volume_label,
                tape_detail(named, now)
            ),
            EvidenceKind::WarehouseDeposit => format!(
                "coverage for unit \"{unit_name}\" rests on {} — never re-verified, \
                 and warehouse copies do not refresh",
                deposit_phrase(named)
            ),
        });
    }

    // The composition clause appears ONLY when a deposit is involved. An
    // all-tape fleet's wording is untouched (ADR-0004's example, pinned by
    // `weakest_of_several_is_selected_never_ranks_weakest`).
    let composition = if deposits.is_empty() {
        String::new()
    } else {
        let d = deposits.len();
        let deposit_words = if d == 1 {
            "1 warehouse deposit".to_string()
        } else {
            format!("{d} warehouse deposits")
        };
        let tape_words = match tapes.len() {
            0 => "no tape copies".to_string(),
            1 => "1 tape".to_string(),
            n => format!("{n} tapes"),
        };
        // When a TAPE is the named weakest, the deposits are mentioned
        // only by this clause -- so the clause has to carry their
        // evidence class itself. Without it the line reads "2 copies
        // (1 tape, 1 warehouse deposit); weakest is L6-0001, last
        // verified 3 days ago", which read ALONE (the only way
        // `cli::consent::confirm` ever renders it) implies both copies
        // are as good as that 3-day-old verification. They are not: a
        // deposit is never re-verified and never will be. When a deposit
        // is itself the named weakest, `weakest_clause` already says so
        // and repeating it here would stutter.
        let caveat = match named.kind {
            EvidenceKind::Tape => " — never re-verified, and warehouse copies do not refresh",
            EvidenceKind::WarehouseDeposit => "",
        };
        format!(" ({tape_words}, {deposit_words}{caveat})")
    };

    // Issue #463: the count is the unit's least-covered current version's
    // (`copy_count_expr`'s per-version minimum), not the number of rows, which
    // is the union of the volumes carrying ANY current version. They agree for
    // a unit with one current version or equally covered ones, and then the
    // line reads as it always has. When they differ the line says both, and
    // the weakest copy it names is the weakest of all those held.
    let held = evidence.len() as i64;
    let least = evidence.iter().filter_map(|e| e.least_covered_copies).min();
    let (count_phrase, lead) = match least {
        Some(n) if n != held => (
            format!(
                "{n} {} at its least-covered current version — {held} copies are held across \
                 all its current versions",
                if n == 1 { "copy" } else { "copies" }
            ),
            "weakest of them is",
        ),
        _ => (format!("{held} copies"), "weakest is"),
    };

    let weakest_clause = match named.kind {
        EvidenceKind::Tape => format!("{lead} {}, {}", named.volume_label, tape_detail(named, now)),
        EvidenceKind::WarehouseDeposit => format!(
            "{lead} {} — never re-verified, and warehouse copies do not refresh",
            deposit_phrase(named)
        ),
    };

    Some(format!(
        "coverage for unit \"{unit_name}\" rests on {count_phrase}{composition}; {weakest_clause}"
    ))
}

/// The age half of a TAPE evidence line.
fn tape_detail(e: &CoverageEvidence, now: chrono::NaiveDateTime) -> String {
    match weakness(e, now) {
        Weakness::Never => "never verified".to_string(),
        Weakness::Age(days) => format!("last verified {days} days ago"),
        Weakness::Unparseable => format!(
            "last verified at {} (unparseable timestamp)",
            e.last_verified.as_deref().unwrap_or("?")
        ),
    }
}

/// A per-copy evidence-age string short enough for a table column
/// (`catalog locate`, issue #196) — `tape_detail`'s sentence-level wording
/// ("last verified 92 days ago") is right for a standalone line but too
/// wide to repeat once per row. Built from the exact same [`weakness_of`]
/// computation `tape_detail`/[`describe`] use, so the column can never
/// disagree with the sentence forms about what counts as "old" or "never".
///
/// Never-verified and long-ago-verified are made to LOOK different, not
/// just differ under the hood: `"never"` has no digits or unit at all,
/// where every real age reads `"<n>d ago"` — the whole point of the
/// LEFT JOIN in [`per_volume_verification`] is that a never-verified
/// volume still gets a row here instead of silently having none.
pub fn compact_age(last_verified: Option<&str>, now: chrono::NaiveDateTime) -> String {
    match weakness_of(last_verified, now) {
        Weakness::Never => "never".to_string(),
        Weakness::Age(days) => format!("{days}d ago"),
        Weakness::Unparseable => "unparseable".to_string(),
    }
}

/// A warehouse deposit named the way it must always be named: as a
/// DEPOSIT, of a specific volume, at a specific warehouse, on a specific
/// date. Never as a bare volume label — "rests on L6-0003" would send the
/// operator looking for a cartridge that is not the thing being described.
fn deposit_phrase(e: &CoverageEvidence) -> String {
    let at = match &e.location {
        Some(l) => format!(" at {l}"),
        None => String::new(),
    };
    let when = match &e.deposited_at {
        // Deposit stamps are `datetime('now')` ("YYYY-MM-DD HH:MM:SS");
        // the date alone is what the operator needs.
        Some(d) => format!(" ({})", d.split(' ').next().unwrap_or(d.as_str())),
        None => " (deposit date not recorded)".to_string(),
    };
    format!("a warehouse deposit of {}{at}{when}", e.volume_label)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str("2026-07-30 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn ev(label: &str, last_verified: Option<&str>) -> CoverageEvidence {
        CoverageEvidence {
            kind: EvidenceKind::Tape,
            volume_label: label.to_string(),
            last_verified: last_verified.map(str::to_string),
            deposited_at: None,
            location: None,
            least_covered_copies: None,
        }
    }

    /// A warehouse-deposit evidence row.
    fn dep(label: &str, location: &str, deposited_at: &str) -> CoverageEvidence {
        CoverageEvidence {
            kind: EvidenceKind::WarehouseDeposit,
            volume_label: label.to_string(),
            last_verified: None,
            deposited_at: Some(deposited_at.to_string()),
            location: Some(location.to_string()),
            least_covered_copies: None,
        }
    }

    #[test]
    fn empty_evidence_is_none() {
        assert_eq!(describe("photos", &[], now()), None);
    }

    #[test]
    fn never_verified_renders_honestly() {
        let evidence = vec![ev("L6-0003", None)];
        assert_eq!(
            describe("photos", &evidence, now()).unwrap(),
            "coverage for unit \"photos\" rests on L6-0003, never verified"
        );
    }

    #[test]
    fn old_verification_renders_days_ago() {
        let evidence = vec![ev("L6-0003", Some("2011-08-01 00:00:00"))];
        let line = describe("photos", &evidence, now()).unwrap();
        assert!(line.starts_with("coverage for unit \"photos\" rests on L6-0003, last verified "));
        assert!(line.ends_with("days ago"));
        assert!(line.contains("5477") || line.contains("548")); // sanity: large age
    }

    #[test]
    fn recent_verification_renders_small_age() {
        let evidence = vec![ev("L6-0009", Some("2026-07-28 12:00:00"))];
        assert_eq!(
            describe("photos", &evidence, now()).unwrap(),
            "coverage for unit \"photos\" rests on L6-0009, last verified 2 days ago"
        );
    }

    #[test]
    fn unparseable_timestamp_says_so_honestly() {
        let evidence = vec![ev("L6-0003", Some("not-a-timestamp"))];
        assert_eq!(
            describe("photos", &evidence, now()).unwrap(),
            "coverage for unit \"photos\" rests on L6-0003, last verified at not-a-timestamp (unparseable timestamp)"
        );
    }

    #[test]
    fn weakest_of_several_is_selected_never_ranks_weakest() {
        let evidence = vec![
            ev("L6-0001", Some("2026-07-29 12:00:00")), // 1 day
            ev("L6-0002", None),                        // never — weakest
            ev("L6-0003", Some("2020-01-01 00:00:00")), // old but not never
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert_eq!(
            line,
            "coverage for unit \"photos\" rests on 3 copies; weakest is L6-0002, never verified"
        );
    }

    #[test]
    fn weakest_of_several_without_never_picks_oldest() {
        let evidence = vec![
            ev("L6-0001", Some("2026-07-29 12:00:00")), // 1 day
            ev("L6-0003", Some("2020-01-01 00:00:00")), // oldest
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert!(line.starts_with(
            "coverage for unit \"photos\" rests on 2 copies; weakest is L6-0003, last verified "
        ));
    }

    /// The plural wording is not cosmetic. `cli::consent::confirm` prints
    /// each fact as a standalone line, so a multi-copy unit rendered with
    /// the singular "rests on <label>" would tell the operator, at the
    /// irreversible moment, that their coverage hangs on a never-verified
    /// tape when a freshly-verified copy also exists. Pin both halves: the
    /// count must be stated, and the singular sole-dependence phrasing must
    /// NOT appear.
    #[test]
    fn multi_copy_line_never_claims_sole_dependence() {
        let evidence = vec![
            ev("L6-0001", Some("2026-07-29 12:00:00")), // verified yesterday
            ev("L6-0009", None),                        // never verified — weakest
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert!(
            line.contains("rests on 2 copies"),
            "multi-copy line must state the count: {line}"
        );
        assert!(
            !line.contains("rests on L6-0009"),
            "multi-copy line must not assert sole dependence on the weakest copy: {line}"
        );
        assert!(
            line.contains("weakest is L6-0009, never verified"),
            "the weakest copy must still be named and dated: {line}"
        );
    }

    /// Fixture: one unit with completed writes on two volumes, `V1` and
    /// `V2`, with `V2` carrying a passed verification session.
    fn setup_two_volume_unit() -> (Connection, i64, i64, i64) {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
            params![tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/tmp/u1')",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
            params![snap_id],
        )
        .unwrap();
        let ss1_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
            params![snap_id],
        )
        .unwrap();
        let ss2_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('V1', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let v1_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('V2', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let v2_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![ss1_id, snap_id, v1_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![ss2_id, snap_id, v2_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, started_at, completed_at, outcome)
             VALUES (?1, '2020-01-01 00:00:00', '2020-01-01 00:00:00', 'passed')",
            params![v2_id],
        )
        .unwrap();

        (conn, unit_id, v1_id, v2_id)
    }

    /// Fixture for issue #463: unit `unit1` with v1 (`reclaimable`) written
    /// to volumes `A` and `B`, and v2 (`current`) written to `C`. Returns
    /// (conn, unit_id, id of A, id of B, id of C).
    fn setup_released_and_current_versions() -> (Connection, i64, i64, i64, i64) {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
            params![tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        let volume = |label: &str| -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
                params![label],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let (a, b, c) = (volume("A"), volume("B"), volume("C"));
        for (version, status, volumes) in [(1, "reclaimable", vec![a, b]), (2, "current", vec![c])]
        {
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, ?2, 'full', ?3, '/tmp/u1')",
                params![unit_id, version, status],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'staged', 104857600)",
                params![snap_id],
            )
            .unwrap();
            let ss_id = conn.last_insert_rowid();
            for vol in volumes {
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss_id, snap_id, vol],
                )
                .unwrap();
            }
        }
        (conn, unit_id, a, b, c)
    }

    fn labels(rows: &[CoverageEvidence]) -> Vec<&str> {
        rows.iter().map(|e| e.volume_label.as_str()).collect()
    }

    /// Issue #463: the Tier-1 line is printed alone at the moment consent is
    /// asked, so it must not count or name a volume that holds only a
    /// RELEASED version. v1 is reclaimable on A and B; v2 is current on C:
    /// the unit's live coverage rests on C and nothing else.
    #[test]
    fn remaining_coverage_ignores_a_volume_holding_only_a_released_version() {
        let (conn, unit_id, _a, _b, _c) = setup_released_and_current_versions();
        let rows = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        assert_eq!(labels(&rows), ["C"], "{rows:?}");
        let line = describe("unit1", &rows, now()).unwrap();
        assert_eq!(
            line,
            "coverage for unit \"unit1\" rests on C, never verified"
        );
    }

    /// The same filter reaches the warehouse half: a deposit of a volume that
    /// holds only a released version is not coverage either.
    #[test]
    fn remaining_coverage_ignores_a_deposit_of_a_released_only_volume() {
        let (conn, unit_id, a, _b, c) = setup_released_and_current_versions();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
            [],
        )
        .unwrap();
        let loc = conn.last_insert_rowid();
        for vol in [a, c] {
            conn.execute(
                "INSERT INTO volume_deposits (volume_id, location_id, deposited_at, receipt)
                 VALUES (?1, ?2, '2026-01-02 00:00:00', 'r')",
                params![vol, loc],
            )
            .unwrap();
        }
        let rows = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        let deposits: Vec<&str> = rows
            .iter()
            .filter(|e| e.kind == EvidenceKind::WarehouseDeposit)
            .map(|e| e.volume_label.as_str())
            .collect();
        assert_eq!(deposits, ["C"], "A's deposit backs only a released version");
        assert_eq!(rows.len(), 2, "C's tape and C's deposit: {rows:?}");
    }

    /// Positive control: a volume that holds a released version AND a current
    /// one still counts (through the current one), and excluding the only
    /// volume with a current claim leaves nothing to rest on.
    #[test]
    fn a_volume_with_a_current_claim_still_counts_and_exclusion_still_works() {
        let (conn, unit_id, _a, b, c) = setup_released_and_current_versions();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT ss.id, s.id, ?2, 'completed'
             FROM snapshots s JOIN stage_sets ss ON ss.snapshot_id = s.id
             WHERE s.unit_id = ?1 AND s.version = 2",
            params![unit_id, b],
        )
        .unwrap();
        let rows = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        assert_eq!(labels(&rows), ["B", "C"], "{rows:?}");
        let rows = remaining_coverage_evidence(&conn, unit_id, Some(c)).unwrap();
        assert_eq!(labels(&rows), ["B"], "{rows:?}");
        let rows = remaining_coverage_evidence(&conn, unit_id, Some(b)).unwrap();
        assert_eq!(labels(&rows), ["C"], "{rows:?}");
    }

    /// Issue #463: the line says how many copies the unit's LEAST-covered
    /// current version has, not how many volumes hold some current version.
    /// v1 is current on A and B and v2 is current on C alone: three rows,
    /// but the unit rests on one copy (v2's), and a line that said "rests on
    /// 3 copies" would tell the operator the opposite at the moment they
    /// consent to a retire.
    #[test]
    fn the_count_is_the_least_covered_current_versions_not_the_union_of_volumes() {
        let (conn, unit_id, _a, _b, c) = setup_released_and_current_versions();
        conn.execute(
            "UPDATE snapshots SET status = 'current' WHERE unit_id = ?1 AND version = 1",
            params![unit_id],
        )
        .unwrap();

        let rows = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        assert_eq!(labels(&rows), ["A", "B", "C"], "{rows:?}");
        assert!(
            rows.iter().all(|r| r.least_covered_copies == Some(1)),
            "{rows:?}"
        );
        let line = describe("unit1", &rows, now()).unwrap();
        assert!(
            line.contains("rests on 1 copy at its least-covered current version"),
            "{line}"
        );
        assert!(
            line.contains("3 copies are held across all its current versions"),
            "{line}"
        );
        assert!(!line.contains("rests on 3 copies"), "{line}");
        assert!(line.contains("weakest of them is"), "{line}");

        // Setting C aside leaves v2 with nothing while v1 keeps two: the
        // unit's least-covered version has no copy, and the line says so
        // (the retire family refuses this before the line is read).
        let rows = remaining_coverage_evidence(&conn, unit_id, Some(c)).unwrap();
        assert_eq!(labels(&rows), ["A", "B"], "{rows:?}");
        let line = describe("unit1", &rows, now()).unwrap();
        assert!(
            line.contains("rests on 0 copies at its least-covered current version"),
            "{line}"
        );

        // Positive control: with v1 released and v2 on two volumes, the rows
        // and the least-covered version's count agree, so the line is the
        // ordinary one with no qualification.
        let (conn, unit_id, _a, b, _c) = setup_released_and_current_versions();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT ss.id, s.id, ?2, 'completed'
             FROM snapshots s JOIN stage_sets ss ON ss.snapshot_id = s.id
             WHERE s.unit_id = ?1 AND s.version = 2",
            params![unit_id, b],
        )
        .unwrap();
        let rows = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        assert_eq!(labels(&rows), ["B", "C"], "{rows:?}");
        let line = describe("unit1", &rows, now()).unwrap();
        assert!(line.contains("rests on 2 copies; weakest is"), "{line}");
        assert!(!line.contains("least-covered"), "{line}");
    }

    /// `catalog locate` is the other reader of `tape_rows`, and it shows
    /// every volume that physically holds anything of the unit — a released
    /// version included. The filter above must not leak into it.
    #[test]
    fn per_volume_verification_still_lists_the_released_versions_volumes() {
        let (conn, unit_id, _a, _b, _c) = setup_released_and_current_versions();
        let rows = per_volume_verification(&conn, unit_id).unwrap();
        assert_eq!(labels(&rows), ["A", "B", "C"], "{rows:?}");
    }

    /// ADR-0012 2026-10-07 item 30: the Tier-1 evidence dates a full
    /// readback by its START. V1's continued full verify completed on
    /// 2026-10-01, but its `started_at` is its oldest checkpoint,
    /// 2026-06-01, and that is how old the evidence is: some of its files
    /// were last read then. A quick pass today still does not count.
    #[test]
    fn a_continued_full_readback_is_dated_from_its_oldest_checkpoint() {
        let (conn, unit_id, v1_id, _v2_id) = setup_two_volume_unit();
        conn.execute(
            "INSERT INTO verification_sessions
                 (volume_id, verify_type, started_at, completed_at, outcome)
             VALUES (?1, 'full', '2026-06-01 00:00:00', '2026-10-01 00:00:00', 'passed'),
                    (?1, 'quick', '2026-10-02 00:00:00', '2026-10-02 00:00:00', 'passed')",
            params![v1_id],
        )
        .unwrap();
        for evidence in [
            remaining_coverage_evidence(&conn, unit_id, None).unwrap(),
            per_volume_verification(&conn, unit_id).unwrap(),
        ] {
            let v1 = evidence.iter().find(|e| e.volume_label == "V1").unwrap();
            assert_eq!(
                v1.last_verified.as_deref(),
                Some("2026-06-01 00:00:00"),
                "{evidence:?}"
            );
        }
    }

    /// `Some(v1)` excludes V1's own coverage row: only V2 remains. This is
    /// the defect #91's test was written to catch -- exclusion must
    /// actually exclude, not just fail to match a sentinel (issue #99).
    #[test]
    fn some_excludes_named_volume() {
        let (conn, unit_id, v1_id, _v2_id) = setup_two_volume_unit();
        let evidence = remaining_coverage_evidence(&conn, unit_id, Some(v1_id)).unwrap();
        let labels: Vec<&str> = evidence.iter().map(|e| e.volume_label.as_str()).collect();
        assert_eq!(labels, vec!["V2"], "V1 must be absent: {labels:?}");
    }

    /// `None` excludes nothing: both eligible volumes' coverage appears.
    #[test]
    fn none_excludes_nothing() {
        let (conn, unit_id, _v1_id, _v2_id) = setup_two_volume_unit();
        let evidence = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        let mut labels: Vec<&str> = evidence.iter().map(|e| e.volume_label.as_str()).collect();
        labels.sort();
        assert_eq!(
            labels,
            vec!["V1", "V2"],
            "None must exclude nothing: {labels:?}"
        );
    }

    /// ADR-0012 2026-10-06 items 1 and 24: a quick confirm or quick verify
    /// reads none of a volume's bytes, so it is not a verification for the
    /// Tier-1 display. V1 has only a quick pass (never verified); V2 has an
    /// old full pass and a newer quick one (the full one's age stands).
    #[test]
    fn a_quick_readback_is_not_a_verification() {
        let (conn, unit_id, v1_id, v2_id) = setup_two_volume_unit();
        for vol in [v1_id, v2_id] {
            conn.execute(
                "INSERT INTO verification_sessions (volume_id, verify_type, completed_at, outcome)
                 VALUES (?1, 'quick', '2026-10-01 00:00:00', 'passed')",
                params![vol],
            )
            .unwrap();
        }
        for evidence in [
            remaining_coverage_evidence(&conn, unit_id, None).unwrap(),
            per_volume_verification(&conn, unit_id).unwrap(),
        ] {
            let by_label: std::collections::HashMap<&str, Option<&str>> = evidence
                .iter()
                .map(|e| (e.volume_label.as_str(), e.last_verified.as_deref()))
                .collect();
            assert_eq!(by_label.get("V1"), Some(&None), "{evidence:?}");
            assert_eq!(
                by_label.get("V2"),
                Some(&Some("2020-01-01 00:00:00")),
                "{evidence:?}"
            );
        }
    }

    // --- issue #196: `per_volume_verification` (catalog locate's source) ---

    /// The property `remaining_coverage_evidence` and `per_volume_verification`
    /// MUST disagree on: once a volume is quarantined (no longer
    /// `coverage::eligible`), `remaining_coverage_evidence` correctly drops
    /// it -- it no longer counts as coverage -- but `catalog locate` still
    /// lists that volume (issue #57) and must not lose its verification
    /// evidence just because the tape stopped counting as a copy.
    #[test]
    fn per_volume_verification_keeps_an_ineligible_volume_that_remaining_coverage_drops() {
        let (conn, unit_id, v1_id, _v2_id) = setup_two_volume_unit();
        // Issue #242: quarantine is a condition now, not a status move — the
        // volume stays `sealed` and only `observed_condition` records it.
        conn.execute(
            "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
            params![v1_id],
        )
        .unwrap();

        let remaining = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        let mut remaining_labels: Vec<&str> =
            remaining.iter().map(|e| e.volume_label.as_str()).collect();
        remaining_labels.sort();
        assert_eq!(
            remaining_labels,
            vec!["V2"],
            "a quarantined volume must not count toward remaining coverage: {remaining_labels:?}"
        );

        let all = per_volume_verification(&conn, unit_id).unwrap();
        let mut all_labels: Vec<&str> = all.iter().map(|e| e.volume_label.as_str()).collect();
        all_labels.sort();
        assert_eq!(
            all_labels,
            vec!["V1", "V2"],
            "locate's source must keep the quarantined volume's evidence, not drop it: {all_labels:?}"
        );

        let v1_row = all.iter().find(|e| e.volume_label == "V1").unwrap();
        assert_eq!(
            v1_row.last_verified, None,
            "V1 has zero passed verification sessions -- it must render as never-verified, not vanish"
        );
        assert_eq!(v1_row.kind, EvidenceKind::Tape);

        let v2_row = all.iter().find(|e| e.volume_label == "V2").unwrap();
        assert_eq!(v2_row.last_verified.as_deref(), Some("2020-01-01 00:00:00"));
    }

    /// The never-verified/aged distinction must survive even with no
    /// eligibility gate at all -- the LEFT JOIN's `ON`-clause placement of
    /// `outcome = 'passed'` is what keeps V1 from vanishing here, exactly
    /// as it does in `remaining_coverage_evidence`.
    #[test]
    fn per_volume_verification_never_verified_and_aged_both_appear() {
        let (conn, unit_id, _v1_id, _v2_id) = setup_two_volume_unit();
        let all = per_volume_verification(&conn, unit_id).unwrap();
        assert_eq!(all.len(), 2, "both volumes must appear: {all:?}");
        assert!(
            all.iter()
                .any(|e| e.volume_label == "V1" && e.last_verified.is_none()),
            "V1 (never verified) must appear with last_verified = None: {all:?}"
        );
        assert!(
            all.iter()
                .any(|e| e.volume_label == "V2" && e.last_verified.is_some()),
            "V2 (verified) must appear with last_verified = Some(..): {all:?}"
        );
    }

    /// #478 (found by H2): a volume holding only a `range` of the unit's
    /// set is a holder of it, so `catalog locate`'s Verified column and the
    /// Tier-1 evidence read its readback, not "never". Item 93's layout: SPAN-1
    /// holds slices 1-2 (read back in full), SPAN-2 the version whole.
    #[test]
    fn a_volume_holding_only_a_range_carries_its_readback() {
        let c = crate::policy::coverage::tests::SpanCatalog::new();
        let snap = c.version(1, "current");
        let set = c.stage_set(snap, 6);
        let t1 = c.volume("SPAN-1", None);
        let t2 = c.volume("SPAN-2", None);
        c.range(set, t1, 1, 2, 6);
        c.whole(set, 6, t2);
        c.conn
            .execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, started_at, completed_at)
                 VALUES (?1, 'full', 'passed', '2026-10-22 08:00:00', '2026-10-22 09:00:00')",
                params![t1],
            )
            .unwrap();

        let locate = per_volume_verification(&c.conn, c.unit_id).unwrap();
        let span1 = locate
            .iter()
            .find(|e| e.volume_label == "SPAN-1")
            .unwrap_or_else(|| panic!("the range holder must have a row: {locate:?}"));
        assert_eq!(span1.last_verified.as_deref(), Some("2026-10-22 08:00:00"));

        let remaining = remaining_coverage_evidence(&c.conn, c.unit_id, Some(t2)).unwrap();
        assert_eq!(
            remaining
                .iter()
                .map(|e| e.volume_label.as_str())
                .collect::<Vec<_>>(),
            ["SPAN-1"],
            "the range holder is remaining coverage: {remaining:?}"
        );
    }

    #[test]
    fn compact_age_renders_never_and_aged_distinctly() {
        assert_eq!(compact_age(None, now()), "never");
        // 2026-04-29 12:00:00 -> 2026-07-30 12:00:00 is 92 days.
        assert_eq!(compact_age(Some("2026-04-29 12:00:00"), now()), "92d ago");
        assert_ne!(
            compact_age(None, now()),
            compact_age(Some("2026-04-29 12:00:00"), now())
        );
    }

    #[test]
    fn compact_age_reports_an_unparseable_stamp_honestly() {
        assert_eq!(compact_age(Some("not-a-timestamp"), now()), "unparseable");
    }

    /// ADR-0006's evidence class, rendered so that the line is TRUE READ
    /// ALONE. `cli::consent::confirm` prints each fact as a standalone
    /// line with zero surrounding context (issue #91's second lesson), so
    /// this string must not be mistakable for a verified cartridge: it
    /// says "warehouse deposit", it names the warehouse, it gives the
    /// deposit date, and it says outright that nothing has re-verified it
    /// and nothing ever will.
    #[test]
    fn a_lone_warehouse_deposit_never_reads_as_a_verified_tape() {
        let evidence = vec![dep("L6-0003", "glacier", "2026-01-02 03:04:05")];
        let line = describe("photos", &evidence, now()).unwrap();
        assert_eq!(
            line,
            "coverage for unit \"photos\" rests on a warehouse deposit of L6-0003 at glacier \
             (2026-01-02) — never re-verified, and warehouse copies do not refresh"
        );
        assert!(
            !line.contains("last verified"),
            "a deposit has never been verified; saying otherwise is the defect: {line}"
        );
        assert!(
            !line.contains("rests on L6-0003,"),
            "must not read as a bare cartridge the operator could go fetch: {line}"
        );
    }

    /// A mixed unit must state the composition, and must name the TAPE as
    /// the weakest rather than the deposit -- otherwise a never-verified
    /// cartridge vanishes from the only line the operator is guaranteed to
    /// read, which is the exact failure
    /// `multi_copy_line_never_claims_sole_dependence` exists to prevent.
    ///
    /// The composition clause must ALSO carry the deposit's evidence class,
    /// because when a tape is named as weakest the deposit is mentioned
    /// nowhere else on the line. Read alone -- the only way
    /// `cli::consent::confirm` ever renders it -- "2 copies (1 tape, 1
    /// warehouse deposit); weakest is L6-0001, last verified 3 days ago"
    /// implies both copies are as good as that 3-day-old check. They are
    /// not, and never will be.
    #[test]
    fn a_mixed_unit_states_the_composition_and_still_names_the_tape() {
        let evidence = vec![
            ev("L6-0001", None),
            dep("L6-0001", "glacier", "2026-01-02 03:04:05"),
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert_eq!(
            line,
            "coverage for unit \"photos\" rests on 2 copies (1 tape, 1 warehouse deposit — never \
             re-verified, and warehouse copies do not refresh); weakest is L6-0001, never verified"
        );
    }

    /// The caveat is not decorative on the never-verified case alone: a
    /// unit whose tape was verified RECENTLY is exactly where a reader is
    /// most likely to assume the whole line is reassuring.
    #[test]
    fn a_mixed_unit_with_a_freshly_verified_tape_still_flags_the_deposit() {
        let evidence = vec![
            ev("L6-0001", Some("2026-07-29 12:00:00")),
            dep("L6-0001", "glacier", "2026-01-02 03:04:05"),
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert!(
            line.contains("never re-verified, and warehouse copies do not refresh"),
            "the deposit's evidence class must survive a reassuring tape age: {line}"
        );
    }

    /// ...and it must not stutter when the deposit is itself the named
    /// weakest, where `weakest_clause` already says it.
    #[test]
    fn the_deposit_caveat_is_stated_exactly_once() {
        let evidence = vec![
            dep("L6-0003", "glacier", "2026-01-02 03:04:05"),
            dep("L6-0009", "deep-archive", "2025-06-01 00:00:00"),
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert_eq!(
            line.matches("warehouse copies do not refresh").count(),
            1,
            "caveat stuttered: {line}"
        );
    }

    /// All copies in the warehouse and none on tape is the case that most
    /// needs saying out loud: ADR-0006 records that "a warehouse copy dies
    /// weeks after payment stops; tapes are the durable line".
    #[test]
    fn an_all_deposit_unit_says_there_are_no_tape_copies() {
        let evidence = vec![
            dep("L6-0003", "glacier", "2026-01-02 03:04:05"),
            dep("L6-0009", "deep-archive", "2025-06-01 00:00:00"),
        ];
        let line = describe("photos", &evidence, now()).unwrap();
        assert_eq!(
            line,
            "coverage for unit \"photos\" rests on 2 copies (no tape copies, 2 warehouse \
             deposits); weakest is a warehouse deposit of L6-0009 at deep-archive (2025-06-01) \
             — never re-verified, and warehouse copies do not refresh"
        );
    }

    /// An all-tape unit's wording must be BYTE-IDENTICAL to before this
    /// change: the composition clause is added only when a deposit exists.
    #[test]
    fn an_all_tape_unit_keeps_the_pre_existing_wording() {
        let evidence = vec![
            ev("L6-0001", Some("2026-07-29 12:00:00")),
            ev("L6-0002", None),
        ];
        assert_eq!(
            describe("photos", &evidence, now()).unwrap(),
            "coverage for unit \"photos\" rests on 2 copies; weakest is L6-0002, never verified"
        );
    }

    /// A unit whose only surviving coverage is a deposit must produce a
    /// line, not `None` -- `None` is the "no remaining coverage" signal at
    /// all three call sites, and rendering a covered unit that way is
    /// false and alarming.
    #[test]
    fn deposit_only_coverage_is_never_none() {
        let (conn, unit_id, vol) =
            crate::policy::coverage::tests::setup_unit_with_deposit("active");
        let evidence = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        let deposits_only: Vec<CoverageEvidence> = evidence
            .into_iter()
            .filter(|e| e.kind == EvidenceKind::WarehouseDeposit)
            .collect();
        assert_eq!(deposits_only.len(), 1);
        let line = describe("photos", &deposits_only, now())
            .expect("deposit-only coverage must describe itself, never render as none");
        assert!(
            line.contains("warehouse deposit of L6-0003 at glacier"),
            "{line}"
        );
        let _ = vol;
    }

    /// Exclusion still excludes, and it takes the excluded volume's
    /// deposit with it (deposits are gated on their source volume passing
    /// `coverage::eligible`, the same rule the copy counts apply).
    #[test]
    fn excluding_a_volume_also_drops_its_deposit() {
        let (conn, unit_id, vol) =
            crate::policy::coverage::tests::setup_unit_with_deposit("active");
        let evidence = remaining_coverage_evidence(&conn, unit_id, Some(vol)).unwrap();
        assert!(evidence.is_empty(), "{evidence:?}");
    }

    /// Issue #73 / ADR-0006: a recorded warehouse deposit is remaining
    /// coverage. A unit whose only surviving copy is a deposit must not
    /// render as "no remaining coverage" -- that is false, and at a
    /// destructive moment it is alarming in exactly the wrong direction.
    #[test]
    fn a_warehouse_deposit_is_remaining_coverage() {
        let (conn, unit_id, _vol) =
            crate::policy::coverage::tests::setup_unit_with_deposit("active");
        let evidence = remaining_coverage_evidence(&conn, unit_id, None).unwrap();
        assert_eq!(
            evidence.len(),
            2,
            "one sealed tape plus one recorded deposit is two pieces of evidence: {evidence:?}"
        );
    }

    /// ADR-0004's own example wording, pinned verbatim: with exactly one
    /// remaining copy the line must read as the ADR writes it.
    #[test]
    fn single_copy_matches_adr_0004_wording_exactly() {
        let evidence = vec![ev("L6-0003", Some("2011-07-30 12:00:00"))];
        let line = describe("photos", &evidence, now()).unwrap();
        assert!(
            line.starts_with("coverage for unit \"photos\" rests on L6-0003, last verified "),
            "single-copy wording must match ADR-0004's example: {line}"
        );
        assert!(
            !line.contains("copies"),
            "single-copy wording must not pluralize: {line}"
        );
    }
}
