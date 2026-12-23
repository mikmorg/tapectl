use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, params_from_iter, Connection};
use tracing::warn;

use crate::config::Config;
use crate::db::events;
use crate::error::Result;

/// Which stage_sets a [`clean_staging`] call is allowed to consider (issue
/// #248). This is a SELECTION, never a policy decision: it says which
/// stage_sets the eligibility rule inside `clean_staging` gets to look at,
/// not whether any of them may actually be released — that stays entirely
/// with the caller (`cli::staging::clean`'s min_copies gate;
/// `staging::release::release_if_covered`, the gate `collection run`,
/// `volume write` and `volume resume` share), exactly as ADR-0012's #244 amendment requires ("`clean_staging` stays
/// policy-free; the gate goes in the CLI caller").
#[derive(Debug, Clone, Copy)]
pub enum CleanScope<'a> {
    /// Every stage_set in the database — `tapectl stage clean`'s
    /// original, archive-wide behaviour. The CLI still uses this scope, but
    /// (since issue #262) only when its min_copies check finds nothing
    /// under-copied; when something is, it uses `Units` below instead.
    Whole,
    /// Restricts the `'staged'` branch to stage_sets whose snapshot belongs
    /// to one of these unit ids — `collection::batch::execute_batch`'s
    /// scope (a batch's release must never reach past its own units into a
    /// different batch's still-staged data) and `cli::staging::clean`'s scope
    /// since issue #262 (release covered units, retain under-copied ones).
    /// An empty slice matches no `'staged'` set; it does not widen back to
    /// `Whole`.
    ///
    /// The `'failed'` branch is NEVER restricted by this, regardless of the
    /// unit ids given here or whether the slice is empty — issue #262's
    /// ruling: a `'failed'` set carries no copy requirement at all, so no
    /// unit-scoped selection can rationally narrow it, and retaining one
    /// under a scope about copies would be exactly the collateral damage
    /// issue #262 exists to remove. (#248's original implementation scoped
    /// `'failed'` here too, contradicting `clean_staging`'s own doc below
    /// that it is swept unconditionally — #262 is what made the code match
    /// the doc.)
    Units(&'a [i64]),
    /// Restricts the `'staged'` branch to the single stage_set whose
    /// snapshot belongs to `unit_id` AND is at `version` — issue #278's
    /// narrowing, one level tighter than `Units`. `cli::audit`'s
    /// auto-emitted remedy (`restage_action`) uses this so a pasted
    /// `--force` recipe for one under-written version of a unit can never
    /// reach a DIFFERENT, still-unwritten version of that SAME unit (the
    /// defect #278 exists to fix: `Units(&[unit_id])` matches every
    /// `'staged'` set for the unit regardless of version). `cli::staging`'s
    /// `--unit <name> --version <N>` flag pair builds this directly.
    ///
    /// There is no "empty slice" case here the way there is for `Units` —
    /// a single `(unit_id, version)` pair either matches the one stage_set
    /// at that version or matches nothing at all (an unknown or
    /// never-staged version). Either way this scope only ever NARROWS: it
    /// can never widen back to `Whole` or to `Units`'s broader
    /// whole-unit match.
    ///
    /// The `'failed'` branch is, exactly as for `Units`, NEVER restricted
    /// by this — the same issue #262 ruling: a `'failed'` set carries no
    /// copy requirement for any scope, unit- or version-shaped, to
    /// protect.
    UnitVersion { unit_id: i64, version: i64 },
    /// Exactly these stage sets, each still one whose only unfinished
    /// writes are `aborted` or `failed` ([`dead_rows_only_sql`], asked
    /// again inside the release's transaction): the default release's
    /// whole-set release of a covered unit's set that such rows alone
    /// pin (review 15 Q1, B2-1, ADR-0012 item 365). Given with `force`,
    /// since the non-force rule is exactly what those rows fail; the
    /// caller has already left out a set `volume resume` could still
    /// re-confirm ([`reconfirmable_aborted_on`]). An empty slice matches
    /// no `'staged'` set. The `'failed'` branch is, as for every scope,
    /// never restricted.
    Sets(&'a [i64]),
    /// [`Self::Whole`] less the sets a session or a span still needs:
    /// one with an `interrupted` write (`volume resume` revalidates
    /// against its slices) and one a span in progress continues from
    /// ([`crate::policy::coverage::span_in_progress_sql`]). An unscoped
    /// `stage clean --force` (review 15 Q16, B2-2 and UX1-8, ADR-0012 item
    /// 365): `--unit` naming them releases them. [`kept_from_whole_force`]
    /// names what it keeps.
    WholeKeepingResumable,
}

/// The SQL boolean [`CleanScope::WholeKeepingResumable`] keeps by.
fn resumable_sql(id_expr: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM writes rw
                   WHERE rw.stage_set_id = {id_expr} AND rw.status = 'interrupted')
          OR {span})",
        span = crate::policy::coverage::span_in_progress_sql(id_expr),
    )
}

/// One staged set an unscoped `stage clean --force` keeps
/// ([`CleanScope::WholeKeepingResumable`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptResumable {
    pub stage_set_id: i64,
    pub unit: String,
    pub version: i64,
    /// The volume of its `interrupted` write, when it has one; `None` for a
    /// span in progress.
    pub interrupted_on: Option<String>,
}

/// The staged sets an unscoped `stage clean --force` keeps, in set order,
/// read before it runs: what its text names, each with the scoped command
/// that releases it. One statement.
pub fn kept_from_whole_force(conn: &Connection) -> Result<Vec<KeptResumable>> {
    let sql = format!(
        "SELECT ss.id, u.name, sn.version,
                (SELECT v.label FROM writes w JOIN volumes v ON v.id = w.volume_id
                  WHERE w.stage_set_id = ss.id AND w.status = 'interrupted'
                  ORDER BY w.id LIMIT 1)
           FROM stage_sets ss
           JOIN snapshots sn ON sn.id = ss.snapshot_id
           JOIN units u ON u.id = sn.unit_id
          WHERE ss.status = 'staged' AND {}
          ORDER BY ss.id",
        resumable_sql("ss.id")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(KeptResumable {
                stage_set_id: r.get(0)?,
                unit: r.get(1)?,
                version: r.get(2)?,
                interrupted_on: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A SQL boolean: the stage set `id_expr` has a `completed` write, holds
/// no `range`, and every write of it that is not `completed` is `aborted`
/// or `failed` (at least one is): it is pinned only by rows no write will
/// finish (review 15 Q1, B2-1, ADR-0012 item 365). Whether `volume resume`
/// could still re-confirm one of its `aborted` sessions is the caller's
/// question ([`reconfirmable_aborted_on`]).
pub(crate) fn dead_rows_only_sql(id_expr: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM writes w
                  WHERE w.stage_set_id = {id_expr} AND w.status = 'completed')
         AND EXISTS (SELECT 1 FROM writes w
                      WHERE w.stage_set_id = {id_expr} AND w.status IN ('aborted', 'failed'))
         AND NOT EXISTS (SELECT 1 FROM writes w
                          WHERE w.stage_set_id = {id_expr}
                            AND w.status NOT IN ('completed', 'aborted', 'failed'))
         AND NOT {range}",
        range = crate::policy::coverage::holds_a_range(id_expr),
    )
}

/// The exact non-force `'staged'` eligibility condition [`clean_staging`]
/// enforces, as a reusable SQL boolean expression (issue #96's
/// single-derivation rule, restated for issue #279): at least one `writes`
/// row of the stage_set named by `id_expr` is `'completed'`, every other is
/// `'completed'` or `'range'` ([`writes_finished_sql`]), and it holds no
/// `'range'` row at all (a set with one is released slice by slice, below).
/// `id_expr` is the caller's own
/// qualified column or placeholder (`stage_sets.id`, `ss.id`, `?1`) so this
/// drops into any query's WHERE clause without forcing a particular alias.
///
/// **A set the tape was planned to take and did not has no row** (ADR-0012
/// item 288; before it a `'cut'` row said so): it stays staged -- the next
/// ordinary `volume write` writes it from exactly these slices -- and once
/// one of its rows is `'completed'` it is released by the same rule as any
/// other. Requiring a `'completed'` row (rather than any row) changes nothing
/// for a set whose every row is completed: there, "every row completed"
/// already implies one is.
///
/// `clean_staging`'s own non-force SQL below builds its query from this
/// fragment. `cli::staging::staged_release_candidate_units` must state the
/// same rule; this is `pub(crate)` so that query can be built from it too.
/// [`release_blocker`] answers the same question per stage set, with the
/// reason.
///
/// **A `'range'` row is terminal** (1.7.0, issue #478; ADR-0012 items 121
/// and 129; `layout-session.md` "Per-slice release"): like a `'completed'`
/// row it never holds the staging as an unfinished write would
/// ([`writes_finished_sql`]), and its slices count.
/// But a set holding one has its slices on different volumes, so it is never
/// released whole here: it is released slice by slice
/// ([`slice_release_candidate_predicate_sql`], [`release_covered_slices`]).
/// So this whole-set rule excludes it, and for a set with no `'range'` row
/// it is 1.6.0's rule exactly.
pub(crate) fn release_candidate_predicate_sql(id_expr: &str) -> String {
    format!(
        "EXISTS (
             SELECT 1 FROM writes w
             WHERE w.stage_set_id = {id_expr} AND w.status = 'completed'
         )
         AND {finished}
         AND NOT {range}",
        finished = writes_finished_sql(id_expr),
        range = crate::policy::coverage::holds_a_range(id_expr),
    )
}

/// The per-slice counterpart of [`release_candidate_predicate_sql`] (1.7.0,
/// issue #478; ADR-0012 item 129): the stage set `id_expr` holds a range,
/// and none of its writes holds its staging as an unfinished write would.
/// Which of its slices are released is [`release_covered_slices`]' question,
/// slice by slice; this only says the set's writes no longer stand in the
/// way.
pub(crate) fn slice_release_candidate_predicate_sql(id_expr: &str) -> String {
    format!(
        "{range} AND {finished}",
        range = crate::policy::coverage::holds_a_range(id_expr),
        finished = writes_finished_sql(id_expr),
    )
}

/// A SQL boolean: no `writes` row of the stage set `id_expr` holds its
/// staging as an unfinished write would. `'completed'` and `'range'` rows
/// are finished and count (ADR-0012 items 121 and 129); every other status is a write that is live, resumable, or
/// abandoned, which keeps the staging until `--force`.
fn writes_finished_sql(id_expr: &str) -> String {
    format!(
        "NOT EXISTS (
             SELECT 1 FROM writes w
             WHERE w.stage_set_id = {id_expr}
               AND {lacks_w}
         )",
        lacks_w = crate::policy::coverage::lacks_slices("w")
    )
}

/// Why a bare `stage clean` would leave one live stage_set alone — the
/// REASON, not just the fact (issue #292).
///
/// [`release_candidate_predicate_sql`] answers a boolean that is correct
/// for CLEANING and too coarse for ADVICE: it reads `false` for a stage_set
/// with no `writes` row, for one whose session is running right now, for
/// one that was interrupted, and for one that was deliberately abandoned.
/// Those four want four different next acts, and issue #279's refusal
/// recommended `--force` for all of them. For `Interrupted` that is the
/// wrong advice in the most expensive direction: `tapectl volume resume`
/// continues a session from its frozen staging files, so releasing them is
/// exactly what makes the interrupted write unrecoverable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseBlocker {
    /// Nothing blocks it: at least one `writes` row is `'completed'` or
    /// `'range'` and every other is one of those. A bare clean
    /// releases it unless the unit is below its policy's `min_copies` -- or,
    /// for a set holding a range, releases each slice that has its copies
    /// ([`Self::SlicesShort`] names the ones that do not).
    None,
    /// The stage set holds a range (1.7.0, issue #478; ADR-0012 items 127
    /// and 129): its slices are on different volumes, so its staging is
    /// released slice by slice, each once its copies meet the set's copy
    /// floor, and `slices` (slice numbers, ascending) are the staged ones
    /// still short. They are what continues the span: an ordinary `volume
    /// write` onto another cartridge writes them. Its writes block nothing
    /// (a `'range'` row is terminal), so [`release_blocker`], which reads
    /// only the writes, never returns this: the floor is policy, and
    /// `staging::release::release_blocker_judged` adds it.
    SlicesShort { slices: Vec<i64> },
    /// No `writes` row at all — staged and never written. A bare clean does
    /// not see it; only `--force` releases it.
    NeverWritten,
    /// A write session is live RIGHT NOW (`'planned'` or `'in_progress'`)
    /// and is reading these slices.
    WriteInFlight { volume_label: Option<String> },
    /// A session stopped partway and `tapectl volume resume` can still
    /// adopt it (`rehydrate` selects `'interrupted'` rows). Its slices are
    /// the input to that recovery.
    Interrupted { volume_label: Option<String> },
    /// A session was deliberately abandoned (`'aborted'`) or failed
    /// outright (`'failed'`). Its row is terminal, so a bare clean never
    /// releases these slices — not even after they are written to another
    /// volume, since that adds a `'completed'` row without removing this
    /// one. `--force` releases them.
    ///
    /// `reconfirm_on` (issue #325) names a volume whose `'aborted'` session
    /// `tapectl volume resume` would re-confirm once a clean full verify is
    /// recorded (ADR-0012's 2026-09-23 amendment, issue #280; the predicate
    /// is `session::aborted_session_reconfirmable_after_verify`). That
    /// re-confirm revalidates against these frozen staged files and, when
    /// it passes, moves the row to `'completed'` — so for such a volume
    /// `--force` is not free: it forfeits the re-confirmation, exactly as
    /// `volume abort`'s sealed-session text says.
    Abandoned { reconfirm_on: Option<String> },
}

/// Which blocker applies to `stage_set_id`.
///
/// **Ordered by urgency, because one stage_set can carry several `writes`
/// rows** — bin-packing puts a set on more than one volume, and those rows
/// can disagree. A live session outranks a recoverable one, which outranks
/// an abandoned one: the worst thing to be wrong about is telling someone
/// to delete slices something is still using.
///
/// A `'range'` row (1.7.0, issue #478; ADR-0012 items 121 and 129) is
/// terminal, as [`release_candidate_predicate_sql`] reads it: beside
/// `'completed'` rows, or alone, it blocks nothing. Whether the slices of a
/// set holding one have their copies is policy, so it is not this
/// function's to say ([`ReleaseBlocker::SlicesShort`]).
pub(crate) fn release_blocker(conn: &Connection, stage_set_id: i64) -> Result<ReleaseBlocker> {
    let statuses: Vec<String> = conn
        .prepare("SELECT status FROM writes WHERE stage_set_id = ?1")?
        .query_map(params![stage_set_id], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if statuses.is_empty() {
        return Ok(ReleaseBlocker::NeverWritten);
    }
    if statuses
        .iter()
        .all(|s| crate::policy::coverage::status_holds_slices(s))
    {
        return Ok(ReleaseBlocker::None);
    }

    // `volume_label_for` is best-effort: a row whose volume vanished still
    // yields the right VARIANT, just without a label to name. The variant
    // decides the advice; the label only makes the command copy-pastable.
    let label_for = |want: &str| -> Result<Option<String>> {
        Ok(conn
            .query_row(
                "SELECT v.label FROM writes w JOIN volumes v ON v.id = w.volume_id
                 WHERE w.stage_set_id = ?1 AND w.status = ?2 LIMIT 1",
                params![stage_set_id, want],
                |row| row.get(0),
            )
            .ok())
    };

    for live in ["in_progress", "planned"] {
        if statuses.iter().any(|s| s == live) {
            return Ok(ReleaseBlocker::WriteInFlight {
                volume_label: label_for(live)?,
            });
        }
    }
    if statuses.iter().any(|s| s == "interrupted") {
        return Ok(ReleaseBlocker::Interrupted {
            volume_label: label_for("interrupted")?,
        });
    }
    // Issue #325: an `'aborted'` row on a sealed volume may still be
    // re-confirmed by `volume resume`; name that volume so the refusal can
    // say what releasing these slices would cost. `'failed'` rows are never
    // adopted (`InterruptedSession::adopt_aborted` loads only `'aborted'`).
    Ok(ReleaseBlocker::Abandoned {
        reconfirm_on: reconfirmable_aborted_on(conn, stage_set_id)?,
    })
}

// A test's step between what `clean_staging` chose to release and its
// release (issue #540): another process planning a write there must never
// have its set released under it.
#[cfg(test)]
thread_local! {
    static IN_THE_WINDOW: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn in_the_window() {
    IN_THE_WINDOW.with(|hook| {
        if let Some(step) = hook.borrow_mut().as_mut() {
            step();
        }
    });
}

#[cfg(not(test))]
fn in_the_window() {}

/// Clean staged files from disk and update DB.
///
/// Cleans two kinds of stage_sets:
///
/// - `'staged'` sets where EVERY planned copy has sealed (safe default), or
///   all `'staged'` sets regardless if `force` is true.
/// - `'failed'` sets (issue #98) — unconditionally, `force` or not. A
///   `'failed'` set never reached `'staged'`, so it by construction has no
///   `writes` row referencing it; there is no "wait for every planned copy"
///   invariant to protect, unlike the `'staged'` guard below.
///
/// The `'staged'` default guard requires (a) at least one `writes` row for
/// the stage_set is `'completed'` (it was actually written whole somewhere),
/// AND (b) no `writes` row for it is unfinished: every one is `'completed'`
/// (a `'range'` row is finished too, but a set holding one is not released
/// whole: see [`release_candidate_predicate_sql`] and [`writes_finished_sql`]). This is
/// stricter than "at least one completed write": a stage_set batched onto
/// two cartridges (2 copies) with one sealed and the other still
/// `'planned'`/`'in_progress'`/`'interrupted'` — or terminally `'aborted'`/
/// `'failed'`, meaning that copy never happened — must NOT be cleaned,
/// because that non-terminal-success session's rewrite source is exactly
/// these staged files (`docs/design/v2-open-questions.md` §3.5: "GC refuses
/// to delete anything referenced by a `writes` row not in a terminal-success
/// state"; §11: "release staging only after *every planned copy* is
/// sealed"). `--force` is the deliberate operator override for a stage_set
/// stuck behind a copy that will never complete (e.g. the operator
/// re-planned onto a different volume entirely) — it is unaffected by this
/// change and has no bearing on `'failed'` sets, which are always eligible.
///
/// A `'staged'` set that holds a `'range'` row (1.7.0, issue #478) is not
/// released here without `force`: its slices are on different volumes, so
/// it is released slice by slice ([`release_covered_slices`], ADR-0012 item
/// 129). `force` releases it whole, as any other.
///
/// Two different discovery strategies for orphaned files, matching
/// `staging::cleanup_failed_stage_set` (issue #54) exactly:
///
/// - `.age` files: strictly by `stage_slices.stage_set_id` DB rows — never a
///   prefix glob.
/// - Files named for the set that no `staging_path` names, by
///   dot-terminated filesystem prefix (`staging::archive_base_prefix`,
///   scanned under `config.staging.directory`): a `'failed'` set's
///   half-written `.tar.age` (issue #402: the crash came before the row);
///   and, for any released set, a `.tar.age` an older, interrupted clean
///   nulled the path of without unlinking (issue #402).
///
/// Ordering is load-bearing: `stage_slices.staging_path` is the ONLY handle
/// on a staged `.age` file, so every DB change (nulling `staging_path`,
/// marking the stage_set `'cleaned'`) is collected and committed BEFORE any
/// file is unlinked. Unlinking first would strand a live snapshot pointing
/// at nothing if the process died between the unlink and the DB update.
/// Do NOT invert this.
///
/// **The cost of that ordering, stated honestly (issue #108).** An earlier
/// version of this comment justified the ordering as "better than leaving an
/// orphaned file behind for a later `stage clean` to pick up". That was
/// false, and the falsehood mattered: a later clean **cannot** pick it up.
/// `.age` discovery is strictly `staging_path IS NOT NULL`, which is the
/// column this function has just nulled, and `find_prefix_orphans` runs
/// only for the sets this call releases — once a set is `'cleaned'`, no
/// later clean selects it. So a file whose unlink fails is invisible to
/// every future cleanup path, **forever**, and only a human can remove it.
///
/// The ordering is still right — a row pointing at a file that is gone is
/// worse than a file no row points at — so the fix is not to reorder but to
/// make the stranding *visible at the moment it happens*. Every failed unlink
/// is recorded in [`CleanReport::stranded`] with its path, and the CLI prints
/// those paths and says plainly that they are permanent. A bare error count
/// (what this used to report) tells an operator that something is wrong but
/// not which file, which for a one-shot, never-repeated notice is the same as
/// telling them nothing.
///
/// A filesystem sweep to rediscover such files was considered and rejected as
/// disproportionate: #95 established that an orphan with no referencing row
/// cannot be deleted without `--force` anyway (a live `build()` is
/// indistinguishable from crash garbage), so a sweep would produce a report
/// rather than a cleanup — which is what naming the path here already does,
/// without a new scan that could race a writer. A process killed between
/// the commit and the unlinks prints nothing, though; for that, a later
/// `stage clean` removes the `.tar.age` files under a `cleaned` set's own
/// prefix that no row names (`reclaim_cleaned_sets_ciphertext`, review 15
/// Q3, ADR-0012 item 365): no writer can race a set already released.
///
/// `scope` narrows *which* `'staged'` stage_sets the eligibility rule above
/// is even allowed to consider — it is a SELECTION, not a policy decision
/// (issue #248). Whether a given `'staged'` stage_set may be released is
/// still decided entirely by the eligibility rule above (`force`, `writes`
/// status) plus whatever gate the caller ran before ever calling this
/// function (`cli::staging::clean`'s min_copies split since issue #262:
/// release covered units, retain under-copied ones; `staging::release::
/// release_if_covered` for a batch or a write) — `clean_staging` itself
/// stays exactly as policy-free as ADR-0012's #244 amendment requires.
/// `CleanScope::Whole` reproduces this function's original, unscoped
/// behaviour verbatim (`tapectl stage clean`'s archive-wide sweep when
/// nothing is under-copied). `CleanScope::Units` additionally requires the
/// stage_set's snapshot to belong to one of the given unit ids —
/// `execute_batch`'s scope, so one batch's release can never reach into a
/// different batch's still-staged data; and `cli::staging::clean`'s scope for
/// the units its min_copies check found covered. `CleanScope::UnitVersion`
/// narrows one step further, to a single unit id AND a single snapshot
/// version — `cli::audit`'s auto-emitted `--force` recipe (issue #278) and
/// `cli::staging::clean`'s `--unit <name> --version <N>` pair.
///
/// **The `'failed'` branch is exempt from `scope` entirely (issue #262).**
/// A `'failed'` set never reached `'staged'`, so it carries no `writes` row
/// and no copy requirement for any unit-scoped selection to protect —
/// `scope` only ever narrows the `'staged'` branch below, on both the
/// `force` and non-`force` SQL.
pub fn clean_staging(
    conn: &Connection,
    config: &Config,
    force: bool,
    scope: CleanScope,
) -> Result<CleanReport> {
    let mut report = CleanReport::default();

    // NOTE: unlike the pre-#262 version of this function, an empty
    // `CleanScope::Units(&[])` does NOT early-return here. It still runs
    // the query below, because the `'failed'` branch must be swept
    // regardless of scope (see `CleanScope::Units`'s doc) -- an empty unit
    // list only means "match no `'staged'` set", never "match nothing at
    // all". `CleanScope::UnitVersion` has no such empty case -- it is
    // always exactly one (unit_id, version) pair.
    //
    // `bind_params` carries whatever scalars `scope_predicate` below needs
    // bound, in the exact order its placeholders appear -- `Units` binds
    // zero or more unit ids, `UnitVersion` binds exactly two (unit_id,
    // version).
    let scope_join = match scope {
        CleanScope::Whole | CleanScope::Sets(_) | CleanScope::WholeKeepingResumable => "",
        CleanScope::Units(_) | CleanScope::UnitVersion { .. } => {
            "JOIN snapshots __scope_sn ON __scope_sn.id = stage_sets.snapshot_id"
        }
    };
    // Applies ONLY inside the `'staged'` arm of `candidate_sql` below --
    // never to the `'failed'` arm, which `CleanScope` promises is always
    // unconditional. `"AND 0"` for an empty `Units` slice is deliberately
    // spelled out rather than emitting `IN ()`: SQLite treats an empty `IN
    // ()` as always-false too, but that is not guaranteed portable and a
    // literal `AND 0` needs no placeholder count to line up with
    // `bind_params` (empty here, so `params_from_iter` binds zero
    // parameters).
    let (scope_predicate, bind_params): (String, Vec<i64>) = match scope {
        CleanScope::Whole => (String::new(), Vec::new()),
        CleanScope::Units([]) => ("AND 0".to_string(), Vec::new()),
        CleanScope::Units(ids) => (
            format!(
                "AND __scope_sn.unit_id IN ({})",
                ids.iter().map(|_| "?").collect::<Vec<_>>().join(",")
            ),
            ids.to_vec(),
        ),
        CleanScope::UnitVersion { unit_id, version } => (
            "AND __scope_sn.unit_id = ? AND __scope_sn.version = ?".to_string(),
            vec![unit_id, version],
        ),
        CleanScope::WholeKeepingResumable => (
            format!("AND NOT {}", resumable_sql("stage_sets.id")),
            Vec::new(),
        ),
        CleanScope::Sets([]) => ("AND 0".to_string(), Vec::new()),
        CleanScope::Sets(ids) => (
            format!(
                "AND stage_sets.id IN ({}) AND {}",
                ids.iter().map(|_| "?").collect::<Vec<_>>().join(","),
                dead_rows_only_sql("stage_sets.id")
            ),
            ids.to_vec(),
        ),
    };

    let candidate_sql = if force {
        format!(
            "SELECT stage_sets.id, stage_sets.status FROM stage_sets {scope_join}
             WHERE stage_sets.status = 'failed'
                OR (stage_sets.status = 'staged' {scope_predicate})"
        )
    } else {
        format!(
            "SELECT stage_sets.id, stage_sets.status FROM stage_sets {scope_join}
             WHERE stage_sets.status = 'failed'
                OR (stage_sets.status = 'staged'
                    AND {}
                    {scope_predicate})",
            release_candidate_predicate_sql("stage_sets.id")
        )
    };

    struct SetPlan {
        stage_set_id: i64,
        age_files: Vec<(i64, String)>,
        plaintext_orphans: Vec<PathBuf>,
    }

    let staging_dir = Path::new(&config.staging.directory);

    // Commit the DB change FIRST — null every collected staging_path and
    // move the stage_set to 'cleaned' — before any file is unlinked below.
    //
    // Issue #402: as ONE immediate transaction, retried on a busy catalog.
    // Statement by statement, a crash or a SQLITE_BUSY past the 5 s
    // timeout left a set 'staged' with only some of its paths nulled, and
    // the next `volume write` sealed that partial unit as a full copy. Now
    // a set is either wholly released or untouched. (A catalog half-cleaned
    // by an older build is refused by `volume write` — see
    // `volume::write::check_staged_slices`.)
    //
    // Issue #540: the choice of sets, and `drop_held`'s two facts, are made
    // INSIDE that transaction. Chosen before it, a write planned onto a set
    // in between (its `planned` row, its volume's lock) had the set marked
    // `cleaned` and its slices removed under it: the immediate transaction
    // holds the catalog's write lock, so no write can be planned between the
    // choice and the release. A retry on a busy catalog chooses again, so
    // only what the attempt that commits chose is released and counted.
    let (held, plans) = crate::db::busy::retry(
        crate::db::busy::BusyPolicy::DEFAULT,
        "the staging release",
        || {
            let tx = crate::db::busy::immediate_tx(conn)?;
            let candidates: Vec<(i64, String)> = {
                let mut stmt = tx.prepare(&candidate_sql)?;
                let rows = stmt
                    .query_map(params_from_iter(bind_params.iter()), |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let mut held = CleanReport::default();
            let candidates = drop_held(&tx, candidates, &mut held)?;
            in_the_window();
            if candidates.is_empty() {
                return Ok((held, Vec::new()));
            }

            let mut plans = Vec::with_capacity(candidates.len());
            for (stage_set_id, _status) in &candidates {
                let age_files: Vec<(i64, String)> = {
                    let mut stmt = tx.prepare(
                        "SELECT id, staging_path FROM stage_slices
                         WHERE stage_set_id = ?1 AND staging_path IS NOT NULL",
                    )?;
                    let rows = stmt
                        .query_map(params![stage_set_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows
                };

                // Files named for this set that no `staging_path` names
                // (issue #402): a 'failed' set's half-written `.tar.age`
                // (the crash came before its row); and, for either
                // status, a `.age` whose path an older, interrupted clean
                // nulled without unlinking it. The prefix carries the stage
                // set id, which `stage create` takes above every id a file
                // in staging is already named for (review 16 CP-1), so
                // nothing live and nothing of another catalog's making can
                // match it, and the set is released below either way. A set
                // a rebuild made took its id with no such look and never
                // wrote under its name: nothing is matched by its prefix.
                let plaintext_orphans: Vec<PathBuf> =
                    find_prefix_orphans(&tx, staging_dir, *stage_set_id)?
                        .into_iter()
                        .filter(|p| !age_files.iter().any(|(_, a)| Path::new(a) == p))
                        .collect();

                plans.push(SetPlan {
                    stage_set_id: *stage_set_id,
                    age_files,
                    plaintext_orphans,
                });
            }

            for plan in &plans {
                for (slice_id, _) in &plan.age_files {
                    tx.execute(
                        "UPDATE stage_slices SET staging_path = NULL WHERE id = ?1",
                        params![slice_id],
                    )?;
                }

                let old_status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM stage_sets WHERE id = ?1",
                        params![plan.stage_set_id],
                        |row| row.get(0),
                    )
                    .ok();
                tx.execute(
                    "UPDATE stage_sets SET status = 'cleaned', cleaned_at = datetime('now')
                     WHERE id = ?1",
                    params![plan.stage_set_id],
                )?;
                events::log_field_change(
                    &tx,
                    "stage_set",
                    plan.stage_set_id,
                    &format!("stage_set_{}", plan.stage_set_id),
                    "status_change",
                    "status",
                    old_status.as_deref(),
                    "cleaned",
                    None,
                )?;
            }
            tx.commit()?;
            Ok((held, plans))
        },
    )?;
    report.held_by_live_session = held.held_by_live_session;
    report.held_by_pending_rewrite = held.held_by_pending_rewrite;
    report.sets_cleaned += plans.len();

    // THEN unlink — the DB no longer points at any of these paths.
    for plan in &plans {
        for (_, staging_path) in &plan.age_files {
            remove_and_account(Path::new(staging_path), &mut report);
        }
        for path in &plan.plaintext_orphans {
            remove_and_account(path, &mut report);
        }
    }

    Ok(report)
}

/// `candidates` less the stage sets something holds whatever a release
/// would otherwise decide, each held one named in `report` -- the two facts
/// every release path keeps, the whole-set one of [`clean_staging`] and the
/// per-slice one of [`release_covered_slices`] alike.
///
/// - Issue #376: a stage set that a live session is writing (or resuming,
///   or confirming) to some volume is never released, `force` or not — its
///   staged slices are what that session reads next. The session's volume
///   lock is the fact (ADR-0008 Tier 3), not a policy judgement, so this
///   stays within the policy-free rule. Held sets are skipped and named in
///   the report; every other candidate is still cleaned.
/// - Issue #483 (ADR-0012 2026-10-19 item 106): a stage set a pending
///   `volume rewrite` holds is never released, `force` or not. The window
///   from the rewrite's erase until its new volume has passed a full
///   readback is one in which these staged slices may be the ONLY copy of a
///   unit; the hold is a fact about that window (the catalog's record of the
///   rewrite and the absence of a fully read back copy elsewhere), not a
///   policy judgement, so it sits beside the live-session check and inside
///   the policy-free rule. Every release path funnels through here —
///   `stage clean`, `release_if_covered` (so `volume write`, `volume
///   resume` and `collection run`) — and so inherits it. One query for the
///   whole call, not one per candidate.
fn drop_held<T>(
    conn: &Connection,
    candidates: Vec<(i64, T)>,
    report: &mut CleanReport,
) -> Result<Vec<(i64, T)>> {
    let mut candidates_free = Vec::with_capacity(candidates.len());
    for (stage_set_id, item) in candidates {
        let live = live_session_labels(conn, stage_set_id)?;
        if live.is_empty() {
            candidates_free.push((stage_set_id, item));
        } else {
            report.held_by_live_session.push((stage_set_id, live));
        }
    }
    let candidates = candidates_free;

    let held = if candidates.is_empty() {
        Default::default()
    } else {
        crate::volume::rewrite::holds(conn)?
    };
    let mut candidates_free = Vec::with_capacity(candidates.len());
    for (stage_set_id, item) in candidates {
        match held.get(&stage_set_id) {
            Some(hold) => report
                .held_by_pending_rewrite
                .push((stage_set_id, hold.clone())),
            None => candidates_free.push((stage_set_id, item)),
        }
    }
    Ok(candidates_free)
}

/// The volumes of `stage_set_id`'s writes whose session lock another
/// process (or open file description) holds right now (issue #376): a live
/// writer, resume, confirm or verify, which reads these staged slices next.
/// [`drop_held`]'s first fact, and `snapshot delete`'s (issue #540).
pub(crate) fn live_session_labels(conn: &Connection, stage_set_id: i64) -> Result<Vec<String>> {
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT DISTINCT v.id, v.label FROM writes w
             JOIN volumes v ON v.id = w.volume_id
             WHERE w.stage_set_id = ?1",
        )?
        .query_map(params![stage_set_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(volume_id, _)| crate::staging::lock::volume_session_live(conn, *volume_id))
        .map(|(_, label)| label)
        .collect())
}

/// The pending `volume rewrite` holding `stage_set_id`, if one does (issue
/// #483): [`drop_held`]'s second fact, and `snapshot delete`'s (issue #540).
pub(crate) fn pending_rewrite_hold(
    conn: &Connection,
    stage_set_id: i64,
) -> Result<Option<crate::volume::rewrite::Hold>> {
    Ok(crate::volume::rewrite::holds(conn)?.remove(&stage_set_id))
}

/// The first volume (by id) holding an `'aborted'` write of `stage_set_id`
/// that `tapectl volume resume` would re-confirm once a clean full verify is
/// recorded (issues #280, #325;
/// `session::aborted_session_reconfirmable_after_verify`): that re-confirm
/// revalidates against these staged slices. `'failed'` rows are never
/// adopted.
pub(crate) fn reconfirmable_aborted_on(
    conn: &Connection,
    stage_set_id: i64,
) -> Result<Option<String>> {
    let aborted_on: Vec<(i64, String)> = conn
        .prepare(
            "SELECT DISTINCT v.id, v.label FROM writes w JOIN volumes v ON v.id = w.volume_id
             WHERE w.stage_set_id = ?1 AND w.status = 'aborted'
             ORDER BY v.id",
        )?
        .query_map(params![stage_set_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (volume_id, label) in aborted_on {
        if crate::volume::session::aborted_session_reconfirmable_after_verify(conn, volume_id)? {
            return Ok(Some(label));
        }
    }
    Ok(None)
}

/// The `'staged'` sets within `scope` that hold a range (1.7.0, issue #478;
/// ADR-0012 item 121), each with its unit's id, in stage set order: the sets
/// whose staging is released slice by slice ([`release_covered_slices`])
/// rather than whole. A SELECTION, as [`CleanScope`] is for
/// [`clean_staging`]: it names the sets, never decides a release. Whether
/// their writes still hold them is [`release_covered_slices`]' first check.
pub(crate) fn staged_sets_holding_a_range(
    conn: &Connection,
    scope: CleanScope,
) -> Result<Vec<(i64, i64)>> {
    let (scope_predicate, bind_params): (String, Vec<i64>) = match scope {
        CleanScope::Whole => (String::new(), Vec::new()),
        CleanScope::Units([]) => return Ok(Vec::new()),
        CleanScope::Units(ids) => (
            format!(
                "AND sn.unit_id IN ({})",
                ids.iter().map(|_| "?").collect::<Vec<_>>().join(",")
            ),
            ids.to_vec(),
        ),
        CleanScope::UnitVersion { unit_id, version } => (
            "AND sn.unit_id = ? AND sn.version = ?".to_string(),
            vec![unit_id, version],
        ),
        // A set holding a range is never one of these (`dead_rows_only_sql`).
        CleanScope::Sets(_) => return Ok(Vec::new()),
        CleanScope::WholeKeepingResumable => {
            (format!("AND NOT {}", resumable_sql("ss.id")), Vec::new())
        }
    };
    let sql = format!(
        "SELECT ss.id, sn.unit_id FROM stage_sets ss
         JOIN snapshots sn ON sn.id = ss.snapshot_id
         WHERE ss.status = 'staged' AND {} {scope_predicate}
         ORDER BY ss.id",
        crate::policy::coverage::holds_a_range("ss.id")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind_params.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The staged slices of the stage set `stage_set_id` whose copies
/// ([`crate::policy::coverage::slice_copies`]) are below `floor`, by slice
/// number, ascending: the slices [`ReleaseBlocker::SlicesShort`] names. A
/// slice already released (`released_at` set) is not staged, so it is not
/// one staging is held for and is never named.
pub(crate) fn slices_short_of(
    conn: &Connection,
    stage_set_id: i64,
    floor: i64,
) -> Result<Vec<i64>> {
    let released = released_slice_ids(conn, stage_set_id)?;
    Ok(crate::policy::coverage::slice_copies(conn, stage_set_id)?
        .into_iter()
        .filter(|s| s.copies < floor && !released.contains(&s.stage_slice_id))
        .map(|s| s.slice_number)
        .collect())
}

/// The ids of `stage_set_id`'s slices that were released on their own
/// (`stage_slices.released_at`, migration 039).
fn released_slice_ids(
    conn: &Connection,
    stage_set_id: i64,
) -> Result<std::collections::HashSet<i64>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM stage_slices WHERE stage_set_id = ?1 AND released_at IS NOT NULL",
    )?;
    let ids = stmt
        .query_map(params![stage_set_id], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(ids)
}

/// `numbers` (ascending slice numbers) as runs: `1-12, 15, 17-18`.
pub(crate) fn describe_slice_numbers(numbers: &[i64]) -> String {
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for &n in numbers {
        match runs.last_mut() {
            Some((_, end)) if *end + 1 == n => *end = n,
            _ => runs.push((n, n)),
        }
    }
    runs.iter()
        .map(|&(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Release, slice by slice, the staged slices of the stage set
/// `stage_set_id`, which holds a range (1.7.0, issue #478; ADR-0012 items
/// 85 and 129; `layout-session.md` "Per-slice release"): each slice whose
/// copies ([`crate::policy::coverage::slice_copies`], item 127) meet `floor`
/// is released, so tape 1's slices need not wait for tape 3.
///
/// `floor` is the set's copy floor, which the caller resolves
/// (`staging::release`, through `policy::coverage::copy_floor`): this
/// function stays as policy-free as [`clean_staging`] (ADR-0012's #244
/// amendment) and compares the catalog's per-slice copies with the number
/// it is handed. A slice is released only when some eligible volume holds
/// it, whatever `floor` says -- the per-slice form of the whole-set rule's
/// "a completed write" -- so a floor of 0 never releases a slice that is on
/// no tape.
///
/// The set is released by it only when its writes no longer hold it
/// ([`slice_release_candidate_predicate_sql`]: a `'range'` row is terminal,
/// any live, resumable or abandoned row keeps every slice) and nothing
/// holds it ([`drop_held`]: a live session, a pending rewrite). A set
/// with no `'range'` row is never touched: its slices are all on the same
/// volumes, and [`clean_staging`] releases it whole exactly as in 1.6.0.
///
/// The order is [`clean_staging`]'s, for its reason (issue #402, #108):
/// in ONE immediate transaction, retried on a busy catalog, each released
/// slice's `staging_path` is cleared and its `released_at` set, the copies
/// read inside that transaction; when no slice of the set is left
/// unreleased the set moves to `'cleaned'`, with the same status-change
/// event; THEN the files are unlinked, a failure recorded in
/// [`CleanReport::stranded`]. Only when the set is cleaned are the other
/// files named for it removed by prefix ([`find_prefix_orphans`]): before
/// then its unreleased slices are still live.
///
/// The slices still short are named in [`CleanReport::slices_short`].
pub(crate) fn release_covered_slices(
    conn: &Connection,
    config: &Config,
    stage_set_id: i64,
    floor: i64,
) -> Result<CleanReport> {
    let mut report = CleanReport::default();
    let floor = floor.max(1);
    // Filled by the transaction below, afresh on each attempt.
    let mut released: Vec<(i64, Option<String>)> = Vec::new();
    let mut short: Vec<i64> = Vec::new();
    let mut cleaned = false;
    let mut held = CleanReport::default();
    // A-5 (#613), the per-slice sibling of #540: whether the set is a
    // candidate, and `drop_held`'s two facts, are decided INSIDE the
    // immediate transaction that releases, as `clean_staging` decides them.
    // Chosen before it, a write planned onto the set in between had its
    // covered slices released under it. A retry on a busy catalog chooses
    // again.
    crate::db::busy::retry(
        crate::db::busy::BusyPolicy::DEFAULT,
        "the staging release",
        || {
            let tx = crate::db::busy::immediate_tx(conn)?;
            released = Vec::new();
            short = Vec::new();
            cleaned = false;
            held = CleanReport::default();
            let candidate: bool = tx.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM stage_sets
                                     WHERE id = ?1 AND status = 'staged' AND {})",
                    slice_release_candidate_predicate_sql("?1")
                ),
                params![stage_set_id],
                |row| row.get(0),
            )?;
            if !candidate || drop_held(&tx, vec![(stage_set_id, ())], &mut held)?.is_empty() {
                return Ok(());
            }
            in_the_window();
            let already = released_slice_ids(&tx, stage_set_id)?;
            let all = crate::policy::coverage::slice_copies(&tx, stage_set_id)?;
            let any_slice = !all.is_empty();
            let slices: Vec<_> = all
                .into_iter()
                .filter(|s| !already.contains(&s.stage_slice_id))
                .collect();
            let mut now_released = Vec::new();
            let mut now_short = Vec::new();
            for s in &slices {
                if s.copies < floor {
                    now_short.push(s.slice_number);
                    continue;
                }
                let path: Option<String> = tx.query_row(
                    "SELECT staging_path FROM stage_slices WHERE id = ?1",
                    params![s.stage_slice_id],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "UPDATE stage_slices SET staging_path = NULL, released_at = datetime('now')
                     WHERE id = ?1",
                    params![s.stage_slice_id],
                )?;
                now_released.push((s.slice_number, path));
            }
            // The set's last slice released: nothing of it is staged now.
            let now_cleaned = any_slice && now_short.is_empty();
            if now_cleaned {
                let old_status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM stage_sets WHERE id = ?1",
                        params![stage_set_id],
                        |row| row.get(0),
                    )
                    .ok();
                tx.execute(
                    "UPDATE stage_sets SET status = 'cleaned', cleaned_at = datetime('now')
                     WHERE id = ?1",
                    params![stage_set_id],
                )?;
                events::log_field_change(
                    &tx,
                    "stage_set",
                    stage_set_id,
                    &format!("stage_set_{stage_set_id}"),
                    "status_change",
                    "status",
                    old_status.as_deref(),
                    "cleaned",
                    None,
                )?;
            }
            tx.commit()?;
            released = now_released;
            short = now_short;
            cleaned = now_cleaned;
            Ok(())
        },
    )?;
    report.held_by_live_session = held.held_by_live_session;
    report.held_by_pending_rewrite = held.held_by_pending_rewrite;

    if !released.is_empty() {
        report.slices_released.push((
            stage_set_id,
            released.iter().map(|(number, _)| *number).collect(),
        ));
    }
    if !short.is_empty() {
        report.slices_short.push((stage_set_id, short));
    }
    if cleaned {
        report.sets_cleaned += 1;
    }

    // THEN unlink — the catalog no longer points at any of these paths.
    for (_, path) in &released {
        if let Some(path) = path {
            remove_and_account(Path::new(path), &mut report);
        }
    }
    if cleaned {
        let staging_dir = Path::new(&config.staging.directory);
        for path in find_prefix_orphans(conn, staging_dir, stage_set_id)? {
            if !released
                .iter()
                .any(|(_, p)| p.as_deref().map(Path::new) == Some(path.as_path()))
            {
                remove_and_account(&path, &mut report);
            }
        }
    }
    Ok(report)
}

/// The files `stage_set_id` has in staging: each its `stage_slices` rows
/// name, and each named for it that no row names ([`find_prefix_orphans`]).
/// `unit remove`'s, which drops the rows that are the only handle on them.
pub(crate) fn files_of_set(
    conn: &Connection,
    config: &Config,
    stage_set_id: i64,
) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = conn
        .prepare(
            "SELECT staging_path FROM stage_slices
             WHERE stage_set_id = ?1 AND staging_path IS NOT NULL ORDER BY slice_number",
        )?
        .query_map(params![stage_set_id], |r| r.get::<_, String>(0))?
        .map(|p| p.map(PathBuf::from))
        .collect::<std::result::Result<_, _>>()?;
    let staging_dir = Path::new(&config.staging.directory);
    for path in find_prefix_orphans(conn, staging_dir, stage_set_id)? {
        if !files.contains(&path) {
            files.push(path);
        }
    }
    Ok(files)
}

/// Unlink staged `files` whose rows are gone, as [`clean_staging`] unlinks
/// what it released: one that stays is in [`CleanReport::stranded`].
pub(crate) fn unlink_staged_files(files: &[PathBuf]) -> CleanReport {
    let mut report = CleanReport::default();
    for path in files {
        remove_and_account(path, &mut report);
    }
    report
}

fn remove_and_account(path: &Path, report: &mut CleanReport) {
    // The mark a write's hash mismatch left beside the slice (W3, ADR-0012
    // item 347 Q18) goes with it, uncounted: it is not staged data.
    let _ = fs::remove_file(crate::staging::hash_mismatch_marker(path));
    if !path.exists() {
        return;
    }
    let file_size = fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
    match fs::remove_file(path) {
        Ok(()) => {
            report.files_removed += 1;
            report.bytes_freed += file_size;
        }
        Err(e) => {
            // Issue #108: record the PATH, not just a tally. `staging_path`
            // has already been nulled by the time this runs, so nothing will
            // ever rediscover this file — this notice is the operator's only
            // chance to learn it exists.
            warn!(
                path = %path.display(),
                error = %e,
                "failed to remove staged file — it is now stranded permanently \
                 and must be removed by hand"
            );
            report.errors += 1;
            report.stranded.push(path.to_path_buf());
        }
    }
}

/// Files named for `stage_set_id` in `staging_dir` — `.tar.age` ciphertext
/// (issue #402: a half-written one has no `stage_slices` row; one an older
/// interrupted clean nulled has no `staging_path`) — by the same
/// dot-terminated prefix rule as `staging::cleanup_failed_stage_set`'s
/// `archive_base_prefix` (issue #54): every slice is
/// `{base}.{N}.tar.age`, so `{base}.` (not the bare base) is the real
/// filesystem prefix, keeping `_s1` from prefix-matching `_s10.1.tar.age`.
///
/// And a slice `volume read-slices` brought back that no row names any more:
/// `clone-<label>-<uuid>/slice_<id>.dat` for one of the set's own slice ids
/// (item 350 Q44's residual, review round 2). A slice read back twice is
/// recorded at the second read's path, and the first read's file (the path
/// a write session froze, perhaps rotted and marked) is left behind; the
/// slice id is the set's own, so nothing live of another set can match.
///
/// Never by the name prefix for a set a rebuild made (`origin = 'rebuilt'`):
/// the catalog that staged under that name is another one, its id is
/// SQLite's own and not `stage create`'s, and no file was ever written under
/// it here. What a recovery read brought back for it is named by slice id.
fn find_prefix_orphans(
    conn: &Connection,
    staging_dir: &Path,
    stage_set_id: i64,
) -> Result<Vec<PathBuf>> {
    let resolved = conn
        .query_row(
            "SELECT u.uuid, sn.version,
                    (SELECT group_concat(sl.id) FROM stage_slices sl
                      WHERE sl.stage_set_id = ss.id),
                    ss.origin = 'staged'
             FROM stage_sets ss
             JOIN snapshots sn ON sn.id = ss.snapshot_id
             JOIN units u ON u.id = sn.unit_id
             WHERE ss.id = ?1",
            params![stage_set_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .ok();

    let Some((uuid, version, slice_ids, staged_here)) = resolved else {
        return Ok(Vec::new());
    };
    // `slice_<id>.dat`, the name a recovery read gives each slice it stages.
    let read_back_names: Vec<String> = slice_ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|id| !id.is_empty())
        .map(|id| format!("slice_{id}.dat"))
        .collect();

    let prefix = crate::staging::archive_base_prefix(&uuid, version, stage_set_id);
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(staging_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if staged_here
                && name.starts_with(&prefix)
                && name.ends_with(crate::staging::SLICE_SUFFIX)
            {
                found.push(entry.path());
            } else if name.starts_with("clone-") && entry.file_type().is_ok_and(|t| t.is_dir()) {
                for slice in &read_back_names {
                    let path = entry.path().join(slice);
                    if path.is_file() {
                        found.push(path);
                    }
                }
            }
        }
    }
    Ok(found)
}

/// The stage sets held in staging, with what their files on disk say:
/// `stage list`'s source for those facts.
///
/// `write_count` counts the writes that put the set's slices on a sealed
/// tape: `'completed'` ones and, since 1.7.0, `'range'` ones (ADR-0012 item
/// 121). A set released in part, slice by slice (item 129), lists the slices
/// released and those still staged.
pub fn staging_status(conn: &Connection) -> Result<Vec<StagingInfo>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT ss.id, u.name, s.version, ss.status, ss.num_slices,
                ss.total_encrypted_size, ss.staged_at,
                COUNT(w.id) as write_count
         FROM stage_sets ss
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         LEFT JOIN writes w ON w.stage_set_id = ss.id
                           AND {holds_w}
         WHERE ss.status IN ('staged', 'staging')
         GROUP BY ss.id
         ORDER BY ss.staged_at DESC",
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;

    let rows = stmt
        .query_map([], |row| {
            Ok(StagingInfo {
                stage_set_id: row.get(0)?,
                unit_name: row.get(1)?,
                version: row.get(2)?,
                status: row.get(3)?,
                num_slices: row.get(4)?,
                total_encrypted_size: row.get(5)?,
                staged_at: row.get(6)?,
                write_count: row.get(7)?,
                on_disk_problems: Vec::new(),
                remedy: None,
                released_slices: Vec::new(),
                staged_slices: Vec::new(),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // Issue #402: 'staged' says the slices were staged, not that they are
    // still there — look. ('staging' is mid-write; its files are growing.)
    let mut rows = rows;
    for info in rows.iter_mut().filter(|i| i.status == "staged") {
        // #478 (item 129): a set released slice by slice is still 'staged'
        // until its last slice goes.
        let slices: Vec<(i64, bool)> = conn
            .prepare(
                "SELECT slice_number, released_at IS NOT NULL FROM stage_slices
                 WHERE stage_set_id = ?1 ORDER BY slice_number",
            )?
            .query_map(params![info.stage_set_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if slices.iter().any(|(_, released)| *released) {
            for (number, released) in slices {
                if released {
                    info.released_slices.push(number);
                } else {
                    info.staged_slices.push(number);
                }
            }
        }
        let problems = crate::staging::staged_slice_problems(conn, info.stage_set_id)?;
        let bad = problems.bad.clone();
        info.on_disk_problems = problems.listed();
        if !info.on_disk_problems.is_empty() {
            let (unit_id, unit_status): (i64, String) = conn.query_row(
                "SELECT u.id, u.status FROM stage_sets ss
                 JOIN snapshots s ON s.id = ss.snapshot_id
                 JOIN units u ON u.id = s.unit_id
                 WHERE ss.id = ?1",
                params![info.stage_set_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            info.remedy = Some(remedy_in_open_sessions(
                conn,
                unit_id,
                &info.unit_name,
                info.version,
                &unit_status,
                &bad,
            )?);
        }
    }

    Ok(rows)
}

/// `stage list`'s remedy for a staged set whose slices `bad` are missing,
/// the wrong size or marked (#402), agreeing with `volume resume`'s refusal
/// (ADR-0012 item 349 Q38, item 350 Q44). Each open write session that
/// carries one of them ([`open_sessions_carrying`]) sends it, so it is named:
/// - when a sealed copy holds every bad slice row
///   ([`crate::staging::read_back_sources`]) and a session is
///   `interrupted`: the slices read back from it, then `volume resume` of
///   each interrupted session, which sends each slice read back from where
///   the catalog records it. A `planned` session, which `volume resume`
///   cannot continue, is aborted first and written again last.
/// - otherwise: `volume abort` of each, the replacement
///   ([`crate::staging::incomplete_set_remedy`]), then `volume write` of
///   each with its session's flags. A slice staged again is new ciphertext,
///   which cannot match the hash a session recorded on its tape.
///
/// A session that does not carry a bad slice is not named, and neither is
/// a live one (`in_progress`; `db::open` sweeps a dead one), which `volume
/// abort` refuses. A command remedy is chained with ` && `; the prose
/// remedy of a unit not active with no sealed copy is written "`<aborts>`,
/// then: <prose>; then `<writes>`".
fn remedy_in_open_sessions(
    conn: &Connection,
    unit_id: i64,
    unit_name: &str,
    version: i64,
    unit_status: &str,
    bad: &[i64],
) -> Result<String> {
    let sessions = open_sessions_carrying(conn, bad)?;
    let interrupted: Vec<&str> = sessions
        .iter()
        .filter(|(_, resumable)| *resumable)
        .map(|(label, _)| label.as_str())
        .collect();
    let read_back = if interrupted.is_empty() {
        None
    } else {
        crate::staging::read_back_sources(conn, bad)?
    };
    let chain = |parts: Vec<String>| parts.join(" && ");
    if let Some(from) = read_back {
        let planned: Vec<&str> = sessions
            .iter()
            .filter(|(_, resumable)| !*resumable)
            .map(|(label, _)| label.as_str())
            .collect();
        let mut parts: Vec<String> = planned
            .iter()
            .map(|l| format!("tapectl volume abort {l}"))
            .collect();
        parts.push(crate::staging::read_back_commands(
            unit_name, version, &from,
        ));
        parts.extend(
            interrupted
                .iter()
                .map(|l| format!("tapectl volume resume {l}")),
        );
        parts.extend(
            planned
                .iter()
                .map(|l| crate::error::write_again_command(conn, l)),
        );
        return Ok(chain(parts));
    }
    let remedy = crate::staging::incomplete_set_remedy_knowing(
        conn,
        unit_id,
        unit_name,
        version,
        unit_status,
        None,
        bad,
    )?;
    if sessions.is_empty() {
        return Ok(remedy);
    }
    let aborts: Vec<String> = sessions
        .iter()
        .map(|(l, _)| format!("tapectl volume abort {l}"))
        .collect();
    let writes: Vec<String> = sessions
        .iter()
        .map(|(l, _)| crate::error::write_again_command(conn, l))
        .collect();
    Ok(if remedy.starts_with("tapectl ") {
        let mut parts = aborts;
        parts.push(remedy);
        parts.extend(writes);
        chain(parts)
    } else {
        format!(
            "`{}`, then: {remedy}; then `{}`",
            chain(aborts),
            chain(writes)
        )
    })
}

/// The volumes of the write sessions still open that carry any of the
/// slices `stage_slice_ids` (a `write_positions` row, which `plan` inserts
/// for each slice entry of the session's frozen Layout), each once, in the
/// order their rows were planned, with whether `volume resume` can continue
/// it: `interrupted` rows only. A volume with a `planned` row is not
/// resumable (`volume abort` clears it). A live write (`in_progress`) is
/// not open in this sense, nor is a finished one, nor one whose volume's
/// seal is recorded: its resume only confirms and sends nothing (the
/// session's `confirm_only`). [`release_blocker`]
/// answers one volume per set for `stage clean`; this answers every one, per
/// slice (ADR-0012 item 350 Q44).
fn open_sessions_carrying(
    conn: &Connection,
    stage_slice_ids: &[i64],
) -> Result<Vec<(String, bool)>> {
    if stage_slice_ids.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; stage_slice_ids.len()].join(", ");
    let rows = conn
        .prepare(&format!(
            "SELECT v.label, SUM(w.status = 'planned') = 0
             FROM write_positions wp
             JOIN writes w ON w.id = wp.write_id
             JOIN volumes v ON v.id = w.volume_id
             WHERE wp.stage_slice_id IN ({marks})
               AND w.status IN ('planned', 'interrupted')
               AND v.sealed_at IS NULL
             GROUP BY v.id
             ORDER BY MIN(w.id)"
        ))?
        .query_map(rusqlite::params_from_iter(stage_slice_ids), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[derive(Debug, Default)]
pub struct CleanReport {
    pub sets_cleaned: usize,
    pub files_removed: usize,
    pub bytes_freed: i64,
    pub errors: usize,
    /// Files whose unlink failed (issue #108). Their `staging_path` rows are
    /// already nulled, so no future `stage clean` can rediscover them —
    /// these paths are the operator's ONLY notice that the files exist, and
    /// removing them is a manual job. Always a subset of `errors`; carried
    /// separately because a count alone does not say *which* file.
    pub stranded: Vec<std::path::PathBuf>,
    /// `sessions/*` directories removed because every `writes` row
    /// referencing them reached a terminal state (`completed`, `cut`,
    /// `failed`, `aborted`) — see `reclaim_session_dirs`.
    pub session_dirs_reclaimed: usize,
    /// `sessions/*` directories left untouched because at least one
    /// referencing `writes` row is still `planned`, `in_progress`, or
    /// `interrupted` (§3.5: a resumable session's rewrite source).
    pub session_dirs_retained: usize,
    /// `sessions/*` directories with NO referencing `writes` row at all —
    /// could be crash garbage from a `build()` that never reached `plan()`,
    /// or a concurrent write's session dir created moments ago. Never
    /// removed unless `force` is set.
    pub session_dirs_orphaned: usize,
    /// Volumes whose `aborted` session `volume resume` can still
    /// re-confirm once a clean full verify is recorded (issue #402): their
    /// session directories are kept (and counted in
    /// `session_dirs_retained`) unless `force`.
    pub session_dirs_awaiting_reconfirm: Vec<String>,
    /// `locks/stage-<id>.lock` files removed because their stage_set
    /// reached a terminal state (`staged`, `failed`, `cleaned`).
    pub lockfiles_reclaimed: usize,
    /// What a hard kill leaves in the tapectl home (issue #465): the
    /// catalogue directories of stage sets that never staged, and `<home>/tmp`
    /// entries older than a day — see `reclaim_home_leftovers` — and (issue
    /// #474) the `clone-*`/`compact-*` directories a recovery read left in
    /// staging, see `reclaim_recovery_read_dirs`.
    pub home_leftovers_reclaimed: usize,
    /// Stage sets NOT released because a live session holds the lock of a
    /// volume they are planned onto (issue #376), with those volumes'
    /// labels. `--force` does not release them; they wait for the session.
    pub held_by_live_session: Vec<(i64, Vec<String>)>,
    /// Stage sets NOT released because a pending `volume rewrite` holds them
    /// (issue #483, ADR-0012 2026-10-19 item 106): until the rewrite's new
    /// volume has been fully read back, these staged slices may be the only
    /// copy. `--force` does not release them; `volume rewrite --resume`
    /// finishes the rewrite and lifts the hold.
    pub held_by_pending_rewrite: Vec<(i64, crate::volume::rewrite::Hold)>,
    /// Slices released on their own from stage sets that hold a range
    /// (1.7.0, issue #478; ADR-0012 item 129; [`release_covered_slices`]):
    /// per stage set, the slice numbers this call released, ascending. A set
    /// whose last slice went is also counted in `sets_cleaned`; the files
    /// are counted in `files_removed`/`bytes_freed` as any others.
    pub slices_released: Vec<(i64, Vec<i64>)>,
    /// Stage sets that hold a range kept staged in part: per stage set, the
    /// staged slice numbers still short of copies
    /// ([`ReleaseBlocker::SlicesShort`]). They continue the span, so they
    /// wait for the next `volume write` of it.
    pub slices_short: Vec<(i64, Vec<i64>)>,
}

impl CleanReport {
    /// Add `other`'s counts and lists to these: two release passes of one
    /// command reported as one.
    pub fn absorb(&mut self, other: CleanReport) {
        self.sets_cleaned += other.sets_cleaned;
        self.files_removed += other.files_removed;
        self.bytes_freed += other.bytes_freed;
        self.errors += other.errors;
        self.stranded.extend(other.stranded);
        self.session_dirs_reclaimed += other.session_dirs_reclaimed;
        self.session_dirs_retained += other.session_dirs_retained;
        self.session_dirs_orphaned += other.session_dirs_orphaned;
        self.session_dirs_awaiting_reconfirm
            .extend(other.session_dirs_awaiting_reconfirm);
        self.lockfiles_reclaimed += other.lockfiles_reclaimed;
        self.home_leftovers_reclaimed += other.home_leftovers_reclaimed;
        self.held_by_live_session.extend(other.held_by_live_session);
        self.held_by_pending_rewrite
            .extend(other.held_by_pending_rewrite);
        self.slices_released.extend(other.slices_released);
        self.slices_short.extend(other.slices_short);
    }
}

/// Reclaim `{staging.directory}/sessions/*` directories and terminal
/// `locks/stage-<id>.lock` files (issue #95), and what a hard-killed run
/// left in the tapectl home ([`reclaim_home_leftovers`], issue #465).
///
/// ## Session directories
///
/// `build()` (`src/volume/write.rs`) materializes every generated zone of a
/// volume write into `{staging.directory}/sessions/{label}-{uuid}/`, and
/// nothing else in the write path ever deletes that directory. Since #25 it
/// is also the **only** rehydrate source for a resumable session (`writes`
/// rows carry it in `session_dir`), so it cannot be swept blindly.
///
/// A session dir is matched to `writes` rows by an EXACT equality compare —
/// `writes.session_dir = <dir path>` — never a prefix or label match: two
/// write attempts for the same volume label differ only by the trailing
/// uuid, and a prefix match would silently reap the live one.
///
/// - **RETAIN** (untouched) while any referencing row is `planned`,
///   `in_progress`, or `interrupted`. `v2-open-questions.md` §3.5's guard is
///   "not in a terminal-success state" read literally, but that wording
///   would also retain `failed`/`aborted` rows forever, recreating exactly
///   the leak this issue exists to fix. §3.5's own parenthetical states the
///   real intent: "a GC that reaps an **interrupted** session's slices
///   silently converts 'resumable' into 'aborted'" — only `interrupted`
///   (plus the still-live `planned`/`in_progress`) is resumable
///   (`layout-session.md`'s rehydrate adopts only `interrupted` rows), so
///   those are the only statuses that must block reclamation.
/// - **RECLAIM** (remove recursively, size added to `bytes_freed`) once at
///   least one row references the dir and every one of them is
///   `completed`, `cut`, `failed`, or `aborted` — none of those states leave
///   a resumable session behind (a `cut` row's volume sealed short and was
///   confirmed; the slices it did write stay recorded in `write_positions`,
///   not here) — EXCEPT (issue #402) an `aborted` session
///   on a sealed volume that `volume resume` would re-confirm after a clean
///   full verify (`session::aborted_session_reconfirmable_after_verify`):
///   adoption loads its frozen Layout from this directory, so it is kept
///   unless `force`, and named in `session_dirs_awaiting_reconfirm`.
/// - **ORPHAN** (report only, `session_dirs_orphaned`) when no `writes` row
///   references the dir at all. This is indistinguishable from a
///   concurrent `volume write` whose `build()` has created the directory
///   but whose `plan()` has not yet committed its `writes` rows — the same
///   race #98 eliminated from the staging sweep. Deleting it here would
///   destroy a live session's frozen zones mid-build, so an orphan is only
///   removed when the operator explicitly passes `force` (a leaked
///   directory is strictly better than racing a live writer).
///
/// ## Lockfiles
///
/// `lock::lock_path` (issue #98) never has a matching remover, so one
/// lockfile accumulates per stage_set forever. A lockfile is safe to
/// unlink only once its stage_set is terminal (`staged`, `failed`,
/// `cleaned` — the full non-`staging` set of `stage_sets.status`'s CHECK
/// constraint): `stage_set_id`s are unique and monotonic, so a terminal
/// set's lock can never be re-acquired by a future stage attempt, and thus
/// a stale inode can never be raced by a fresh flock on a same-named file
/// the way it theoretically could for a still-`staging` set (a live holder
/// plus a second process recreating the path would each lock a different
/// inode and both believe they hold it). `staging` is deliberately excluded
/// even though the CHECK only has four values.
pub fn reclaim_session_dirs_and_lockfiles(
    conn: &Connection,
    config: &Config,
    db_file: &Path,
    force: bool,
    report: &mut CleanReport,
) -> Result<()> {
    reclaim_session_dirs(conn, config, force, report)?;
    reclaim_lockfiles(conn, db_file, report)?;
    reclaim_home_leftovers(db_file, report)?;
    reclaim_recovery_read_dirs(conn, config, report)?;
    reclaim_cleaned_sets_ciphertext(conn, config, report)?;
    Ok(())
}

/// Remove the `.tar.age` slices under a released (`cleaned`) set's name
/// prefix that no `stage_slices.staging_path` names (review 15 Q3, X2-2,
/// ADR-0012 item 365): what a process killed between [`clean_staging`]'s
/// commit and its unlinks (a second Ctrl-C, SIGKILL, a power loss) left
/// behind, named by nothing. A cleaned set `stage create` made never gets
/// new files under its own prefix: the prefix carries its id, and `stage
/// create` never hands out an id the catalog has used
/// (`stage_set_id_high_water`) NOR one a file in staging is named for
/// (`staging::highest_stage_set_id_named_in`; a catalog put back by `db
/// import` has forgotten ids that files still carry, review 16 CP-1). So
/// nothing live can match; a path a row names again (a read-back) is kept.
/// Only such sets (`origin = 'staged'`): a set a rebuild made is `cleaned`
/// from the start, under an id taken with no look at staging, and a file
/// under its name is another catalog's staging.
/// Clone directories keep their own age rule ([`reclaim_recovery_read_dirs`]).
/// One read of the staging directory and one statement, then one lookup per
/// file found.
fn reclaim_cleaned_sets_ciphertext(
    conn: &Connection,
    config: &Config,
    report: &mut CleanReport,
) -> Result<()> {
    let staging_dir = Path::new(&config.staging.directory);
    let Ok(entries) = fs::read_dir(staging_dir) else {
        return Ok(());
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(crate::staging::SLICE_SUFFIX)
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        if let Some(dot) = name.find('.') {
            found.push((name[..=dot].to_string(), entry.path()));
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let prefixes: std::collections::HashSet<String> = conn
        .prepare(
            "SELECT u.uuid, sn.version, ss.id FROM stage_sets ss
               JOIN snapshots sn ON sn.id = ss.snapshot_id
               JOIN units u ON u.id = sn.unit_id
              WHERE ss.status = 'cleaned' AND ss.origin = 'staged'",
        )?
        .query_map([], |r| {
            Ok(crate::staging::archive_base_prefix(
                &r.get::<_, String>(0)?,
                r.get(1)?,
                r.get(2)?,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    for (prefix, path) in found {
        if !prefixes.contains(&prefix) {
            continue;
        }
        let named: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM stage_slices WHERE staging_path = ?1)",
            params![path.to_string_lossy()],
            |r| r.get(0),
        )?;
        if !named {
            remove_and_account(&path, report);
        }
    }
    Ok(())
}

/// How long a recovery read's directory under staging must have gone
/// unchanged, by the newest change anywhere in it, before it is a leftover.
/// `volume read-slices` and `volume compact-read` make theirs, then record
/// each slice's path as it lands: for that window a live read holds a
/// directory no set references, and a tape read of a full cartridge runs for
/// hours. An hour is clear of the longest quiet stretch of a read that is
/// still going (a rewind, a slow block), and a directory a read left behind
/// is not in anyone's way for that long.
const RECOVERY_READ_DIR_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Reclaim what a recovery read left in staging (issue #474): the
/// `clone-<label>-<unit uuid>/` directory of `volume read-slices` and the
/// `compact-<label>/` directory of `volume compact-read`, when no `staged`
/// (or `staging`) set references a file in it and nothing in it has changed
/// for [`RECOVERY_READ_DIR_MIN_AGE`].
///
/// Both commands now remove what they wrote when they fail or are
/// interrupted; this is for what they could not — a hard kill — and for the
/// ciphertext an older build stranded, whose `staging_path` sits on a set
/// that stayed `cleaned`. `clean_staging` selects only `staged` and `failed`
/// sets, so nothing else ever looked at those directories. A leftover's
/// recorded paths are nulled before the directory goes, as `clean_staging`
/// nulls before it unlinks.
///
/// A directory a `staged` set references is that set's staged data
/// (`volume write` reads it) and is left whatever its age.
fn reclaim_recovery_read_dirs(
    conn: &Connection,
    config: &Config,
    report: &mut CleanReport,
) -> Result<()> {
    let Ok(entries) = fs::read_dir(&config.staging.directory) else {
        return Ok(());
    };
    let candidates: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            (name.starts_with("clone-") || name.starts_with("compact-"))
                && e.file_type().is_ok_and(|t| t.is_dir())
        })
        .map(|e| e.path())
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }

    let recorded: Vec<(i64, PathBuf, String)> = {
        let mut stmt = conn.prepare(
            "SELECT sl.id, sl.staging_path, ss.status FROM stage_slices sl
             JOIN stage_sets ss ON ss.id = sl.stage_set_id
             WHERE sl.staging_path IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    PathBuf::from(row.get::<_, String>(1)?),
                    row.get(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let now = std::time::SystemTime::now();
    for dir in candidates {
        let inside = |p: &PathBuf| p.starts_with(&dir);
        if recorded
            .iter()
            .any(|(_, p, status)| inside(p) && matches!(status.as_str(), "staged" | "staging"))
        {
            continue;
        }
        let quiet = newest_change(&dir)
            .and_then(|changed| now.duration_since(changed).ok())
            .is_some_and(|age| age >= RECOVERY_READ_DIR_MIN_AGE);
        if !quiet {
            continue;
        }
        for (slice_id, _, _) in recorded.iter().filter(|(_, p, _)| inside(p)) {
            conn.execute(
                "UPDATE stage_slices SET staging_path = NULL WHERE id = ?1",
                params![slice_id],
            )?;
        }
        remove_leftover(&dir, report);
    }
    Ok(())
}

/// How old an entry of `<home>/tmp` must be, by the newest change anywhere
/// in it, to be called a leftover. A live stage or write uses `tmp` for
/// minutes to hours (a tape write is the longest), so a day is well clear.
const HOME_TMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// What `cleanup_failed_stage_set` and `TempDir`'s drop remove in-process
/// and a SIGKILL or a power loss does not (issue #465; `threat-model.md` §3
/// promises `stage clean` handles what was left):
///
/// - **`<home>/tmp/*`** (`staging::home_work_dir`: tar's file list and
///   probe, the write's `catalog.db`), when nothing in the entry changed for
///   [`HOME_TMP_MAX_AGE`]. Never a younger one: a live run is using it.
///
/// The home is the directory holding the catalog, as for the lockfiles.
fn reclaim_home_leftovers(db_file: &Path, report: &mut CleanReport) -> Result<()> {
    let Some(home) = db_file.parent() else {
        return Ok(());
    };
    let now = std::time::SystemTime::now();
    if let Ok(entries) = fs::read_dir(home.join("tmp")) {
        for entry in entries.flatten() {
            let path = entry.path();
            let old = newest_change(&path)
                .and_then(|changed| now.duration_since(changed).ok())
                .is_some_and(|age| age >= HOME_TMP_MAX_AGE);
            if old {
                remove_leftover(&path, report);
            }
        }
    }
    Ok(())
}

/// The newest modification time of `path` and, for a directory, of
/// everything under it (symlinks are not followed). `None` where it cannot
/// be read, which keeps the entry.
fn newest_change(path: &Path) -> Option<std::time::SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    let mut newest = meta.modified().ok()?;
    if meta.is_dir() {
        for entry in fs::read_dir(path).ok()?.flatten() {
            newest = newest.max(newest_change(&entry.path())?);
        }
    }
    Some(newest)
}

/// Remove a leftover file or directory tree (never following a symlink),
/// counting it and its size, or the failure.
fn remove_leftover(path: &Path, report: &mut CleanReport) {
    let is_dir = fs::symlink_metadata(path)
        .map(|m| m.is_dir())
        .unwrap_or(false);
    let size = if is_dir {
        dir_size(path)
    } else {
        fs::symlink_metadata(path)
            .map(|m| m.len() as i64)
            .unwrap_or(0)
    };
    let removed = if is_dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Ok(()) => {
            tracing::info!(path = %path.display(), "removed a leftover of a killed run");
            report.home_leftovers_reclaimed += 1;
            report.bytes_freed += size;
        }
        Err(e) => {
            warn!(path = %path.display(), error = %e, "failed to remove a leftover");
            report.errors += 1;
        }
    }
}

/// The `writes.status` values that keep a session directory: a session that
/// is live (`planned`, `in_progress`) or resumable (`interrupted`). Every
/// other status -- `completed`, `cut`, `failed`, `aborted` -- leaves no
/// resumable session behind (see [`reclaim_session_dirs_and_lockfiles`]).
const SESSION_NON_TERMINAL: [&str; 3] = ["planned", "in_progress", "interrupted"];

fn reclaim_session_dirs(
    conn: &Connection,
    config: &Config,
    force: bool,
    report: &mut CleanReport,
) -> Result<()> {
    let sessions_root = Path::new(&config.staging.directory).join("sessions");
    let entries = match fs::read_dir(&sessions_root) {
        Ok(e) => e,
        Err(_) => return Ok(()), // no sessions dir yet — nothing to do
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let path_str = path.to_string_lossy().to_string();

        let rows: Vec<(String, i64)> = {
            let mut stmt =
                conn.prepare("SELECT status, volume_id FROM writes WHERE session_dir = ?1")?;
            let rows = stmt
                .query_map(params![path_str], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let statuses: Vec<&str> = rows.iter().map(|(s, _)| s.as_str()).collect();

        if statuses.is_empty() {
            report.session_dirs_orphaned += 1;
            if force {
                remove_dir_and_account(&path, report);
            }
            continue;
        }

        let any_non_terminal = statuses.iter().any(|s| SESSION_NON_TERMINAL.contains(s));
        if any_non_terminal {
            report.session_dirs_retained += 1;
            continue;
        }

        // Issue #402: an `aborted` session on a sealed volume is not
        // finished with its directory — `volume resume` re-confirms it once
        // a clean full verify is recorded (ADR-0012's 2026-09-23 amendment,
        // issue #280), and adoption loads the frozen `layout.json` from
        // here. Removing it turns a good sealed tape into one that can
        // never be counted. Kept unless `force`, as a bare clean keeps
        // that session's staged slices (`ReleaseBlocker::Abandoned`).
        if !force {
            let mut reconfirmable = Vec::new();
            for (status, volume_id) in &rows {
                if status == "aborted"
                    && crate::volume::session::aborted_session_reconfirmable_after_verify(
                        conn, *volume_id,
                    )?
                {
                    let label: String = conn.query_row(
                        "SELECT label FROM volumes WHERE id = ?1",
                        params![volume_id],
                        |row| row.get(0),
                    )?;
                    if !reconfirmable.contains(&label) {
                        reconfirmable.push(label);
                    }
                }
            }
            if !reconfirmable.is_empty() {
                report.session_dirs_retained += 1;
                report.session_dirs_awaiting_reconfirm.extend(reconfirmable);
                continue;
            }
        }

        // Every referencing row is completed/cut/failed/aborted — reclaim.
        remove_dir_and_account(&path, report);
        report.session_dirs_reclaimed += 1;
    }

    Ok(())
}

fn remove_dir_and_account(path: &Path, report: &mut CleanReport) {
    let size = dir_size(path);
    match fs::remove_dir_all(path) {
        Ok(()) => {
            report.bytes_freed += size;
        }
        Err(e) => {
            warn!(path = %path.display(), error = %e, "failed to remove session dir");
            report.errors += 1;
        }
    }
}

fn dir_size(path: &Path) -> i64 {
    let mut total = 0i64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(meta) = fs::metadata(&p) {
                total += meta.len() as i64;
            }
        }
    }
    total
}

fn reclaim_lockfiles(conn: &Connection, db_file: &Path, report: &mut CleanReport) -> Result<()> {
    let terminal_sets: Vec<i64> = {
        let mut stmt = conn
            .prepare("SELECT id FROM stage_sets WHERE status IN ('staged', 'failed', 'cleaned')")?;
        let rows = stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    for stage_set_id in terminal_sets {
        let path = crate::staging::lock::lock_path(db_file, stage_set_id);
        if !path.exists() {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => report.lockfiles_reclaimed += 1,
            Err(e) => {
                warn!(path = %path.display(), error = %e, "failed to remove stage lockfile");
                report.errors += 1;
            }
        }
    }

    Ok(())
}

#[derive(Debug)]
pub struct StagingInfo {
    pub stage_set_id: i64,
    pub unit_name: String,
    pub version: i64,
    pub status: String,
    pub num_slices: Option<i64>,
    pub total_encrypted_size: Option<i64>,
    pub staged_at: Option<String>,
    pub write_count: i64,
    /// What is wrong with a `'staged'` set's slices on disk
    /// ([`crate::staging::staged_slice_problems`], issue #402), then each
    /// slice marked by a write's hash mismatch that still does not match
    /// (ADR-0012 item 349 Q38): what `volume write` refuses. Empty when it is
    /// whole, and always empty for a `'staging'` set.
    pub on_disk_problems: Vec<String>,
    /// The command that makes the set whole again, when it is not.
    pub remedy: Option<String>,
    /// A `'staged'` set released in part, slice by slice (1.7.0, issue
    /// #478; ADR-0012 item 129): the slice numbers released, ascending.
    /// Empty for a set none of whose slices was released on its own.
    pub released_slices: Vec<i64>,
    /// With `released_slices`, the slice numbers still staged. Empty when
    /// `released_slices` is.
    pub staged_slices: Vec<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::io::Write;

    /// A `Config` whose `staging.directory` points at `dir` — the only
    /// field `clean_staging` reads from it.
    fn config_for(dir: &Path) -> Config {
        Config {
            staging: crate::config::StagingConfig {
                directory: dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Seed one tenant/unit/snapshot/stage_set with one staged slice (real
    /// bytes on disk, so `clean_staging` has something to remove), returning
    /// `(conn, stage_set_id, staging_path, TempDir guard)`.
    fn seed_stage_set() -> (Connection, i64, std::path::PathBuf, tempfile::TempDir) {
        seed_stage_set_with_status("staged")
    }

    fn seed_stage_set_with_status(
        status: &str,
    ) -> (Connection, i64, std::path::PathBuf, tempfile::TempDir) {
        let conn = db::open_memory().unwrap();
        let (stage_set_id, path, dir) = seed_stage_set_rows(&conn, status);
        (conn, stage_set_id, path, dir)
    }

    /// [`seed_stage_set_with_status`]'s rows and slice file on any
    /// connection — a file-backed one for the issue #376 lock tests.
    fn seed_stage_set_rows(
        conn: &Connection,
        status: &str,
    ) -> (i64, std::path::PathBuf, tempfile::TempDir) {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('u-uuid', 'u', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/u', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snapshot_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, ?2, 524288)",
            params![snapshot_id, status],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slice_1.age");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"staged slice bytes")
            .unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 19, 19, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_id, path.to_string_lossy()],
        )
        .unwrap();

        (stage_set_id, path, dir)
    }

    /// Issue #376 (b): `stage clean --force` used to release a stage set
    /// whatever its writes' status, so a live writer's next slice open
    /// failed and the tape was left unsealed. With the volume's lock held
    /// (another open file description), `--force` keeps the set and names
    /// it; released — the positive control — the same call releases it.
    #[test]
    fn force_clean_keeps_a_stage_set_a_live_session_is_writing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = db::open(&db_file).unwrap();
        let (stage_set_id, path, dir) = seed_stage_set_rows(&conn, "staged");
        seed_write(&conn, stage_set_id, "V-LIVE", "in_progress");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'V-LIVE'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let holder_conn = Connection::open(&db_file).unwrap();
        let holder =
            crate::staging::lock::acquire_volume(&holder_conn, volume_id, "V-LIVE").unwrap();
        let report =
            clean_staging(&conn, &config_for(dir.path()), true, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 0, "a live session's set must be kept");
        assert_eq!(
            report.held_by_live_session,
            vec![(stage_set_id, vec!["V-LIVE".to_string()])]
        );
        assert!(path.exists(), "the live writer's slice must still be there");

        drop(holder);
        let report =
            clean_staging(&conn, &config_for(dir.path()), true, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1, "released, --force releases it");
        assert!(report.held_by_live_session.is_empty());
        assert!(!path.exists());
    }

    /// Issue #540: a write planned by another process between the sets
    /// `clean_staging` chose and its release (a `planned` row, and the
    /// volume's lock for the `force` case) never has its set released under
    /// it: either the plan waits for the release, or the release leaves the
    /// set. On the parent the choice was made outside the release's
    /// transaction, and the set was released with the plan on it.
    #[test]
    fn a_write_planned_in_the_release_window_never_loses_its_set() {
        for force in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let db_file = tmp.path().join("tapectl.db");
            let conn = db::open(&db_file).unwrap();
            let (set, path, dir) = seed_stage_set_rows(&conn, "staged");
            seed_write(&conn, set, "V-DONE", "completed");

            let other = Connection::open(&db_file).unwrap();
            other.busy_timeout(std::time::Duration::ZERO).unwrap();
            let held = std::rc::Rc::new(std::cell::RefCell::new(None));
            let keep = held.clone();
            let ran = std::rc::Rc::new(std::cell::Cell::new(0u32));
            let ran_in_hook = ran.clone();
            IN_THE_WINDOW.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    ran_in_hook.set(ran_in_hook.get() + 1);
                    let planned = (|| -> rusqlite::Result<()> {
                        let tx = other.unchecked_transaction()?;
                        tx.execute(
                            "INSERT INTO volumes (label, backend_type, backend_name,
                                                  capacity_bytes, status)
                             VALUES ('V-NEXT', 'lto', 'lto0', 2500000000000, 'initialized')",
                            [],
                        )?;
                        let volume_id = tx.last_insert_rowid();
                        tx.execute(
                            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                             SELECT id, snapshot_id, ?2, 'planned' FROM stage_sets WHERE id = ?1",
                            params![set, volume_id],
                        )?;
                        tx.commit()?;
                        *keep.borrow_mut() = Some(
                            crate::staging::lock::acquire_volume(&other, volume_id, "V-NEXT")
                                .unwrap(),
                        );
                        Ok(())
                    })();
                    // Busy is the plan waiting for the release: that is fine.
                    let _ = planned;
                }));
            });
            let run = clean_staging(&conn, &config_for(dir.path()), force, CleanScope::Whole);
            IN_THE_WINDOW.with(|hook| hook.borrow_mut().take());
            run.unwrap();
            // Positive control: the assertion below is a negative one, and
            // is worth nothing when the window hook never ran.
            assert_eq!(
                ran.get(),
                1,
                "force={force}: the window hook must run exactly once, or the test proves nothing"
            );

            let planned: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM writes WHERE stage_set_id = ?1 AND status = 'planned'",
                    params![set],
                    |r| r.get(0),
                )
                .unwrap();
            let status: String = conn
                .query_row(
                    "SELECT status FROM stage_sets WHERE id = ?1",
                    params![set],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                planned == 0 || (status == "staged" && path.exists()),
                "force={force}: a write was planned on set {set} and the release took it \
                 ({status}, slice there: {})",
                path.exists()
            );
            drop(held);
        }
    }

    /// A-5 (#613), the per-slice sibling of #540: a write planned by
    /// another process between the choice `release_covered_slices` makes
    /// (the set is a candidate, nothing holds it) and its release never has
    /// its slices released under it. On the parent the choice was made
    /// outside the release's transaction, and the covered slice was
    /// released with the plan on the set.
    #[test]
    fn a_write_planned_in_the_per_slice_release_window_never_loses_its_slices() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = db::open(&db_file).unwrap();
        let (set, path, dir) = seed_stage_set_rows(&conn, "staged");
        seed_range_on(&conn, set, "V-T1", 1..=1);

        let other = Connection::open(&db_file).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let ran = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let ran_in_hook = ran.clone();
        IN_THE_WINDOW.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                ran_in_hook.set(ran_in_hook.get() + 1);
                let planned = (|| -> rusqlite::Result<()> {
                    let tx = other.unchecked_transaction()?;
                    tx.execute(
                        "INSERT INTO volumes (label, backend_type, backend_name,
                                              capacity_bytes, status)
                         VALUES ('V-NEXT', 'lto', 'lto0', 2500000000000, 'initialized')",
                        [],
                    )?;
                    let volume_id = tx.last_insert_rowid();
                    tx.execute(
                        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                         SELECT id, snapshot_id, ?2, 'planned' FROM stage_sets WHERE id = ?1",
                        params![set, volume_id],
                    )?;
                    tx.commit()
                })();
                // Busy is the plan waiting for the release: that is fine.
                let _ = planned;
            }));
        });
        let run = release_covered_slices(&conn, &config_for(dir.path()), set, 1);
        IN_THE_WINDOW.with(|hook| hook.borrow_mut().take());
        let report = run.unwrap();
        // Positive control: the assertion below is a negative one, and is
        // worth nothing when the window hook never ran.
        assert_eq!(
            ran.get(),
            1,
            "the window hook must run exactly once, or the test proves nothing"
        );

        let planned: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM writes WHERE stage_set_id = ?1 AND status = 'planned'",
                params![set],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            planned == 0 || (report.slices_released.is_empty() && path.exists()),
            "a write was planned on set {set} and the release took its slice ({report:?}, \
             slice there: {})",
            path.exists()
        );
    }

    /// A `'failed'` stage_set with NO `stage_slices` rows (a crash before
    /// any slice was recorded) but two `.tar.age` files sitting under
    /// `staging_dir`, named exactly the way `stage_create_inner` names its
    /// slices. Returns `(conn, stage_set_id, staging_dir, slice 1, slice 2,
    /// TempDir guard)`.
    fn seed_failed_stage_set_with_rowless_slices() -> (
        Connection,
        i64,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        tempfile::TempDir,
    ) {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        let unit_uuid = "0123456789abcdef0123456789abcdef";
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES (?1, 'u', ?2, '/tmp/u', 'active')",
            params![unit_uuid, tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'created', '/tmp/u', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snapshot_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'failed', 524288)",
            params![snapshot_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();

        let dir = tempfile::tempdir().unwrap();
        let prefix = crate::staging::archive_base_prefix(unit_uuid, 1, stage_set_id);
        let slice_1 = dir.path().join(format!("{prefix}1.tar.age"));
        let slice_2 = dir.path().join(format!("{prefix}2.tar.age"));
        std::fs::write(&slice_1, b"age-encryption.org/v1\nslice 1").unwrap();
        std::fs::write(&slice_2, b"age-encryption.org/v1\nslice 2").unwrap();

        (
            conn,
            stage_set_id,
            dir.path().to_path_buf(),
            slice_1,
            slice_2,
            dir,
        )
    }

    /// A volume + a `writes` row for `stage_set_id` at the given status.
    fn seed_write(conn: &Connection, stage_set_id: i64, label: &str, status: &str) {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES (?1, 'lto', 'lto0', 2500000000000, 'active')",
            params![label],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        let snapshot_id: i64 = conn
            .query_row(
                "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, ?4)",
            params![stage_set_id, snapshot_id, volume_id, status],
        )
        .unwrap();
    }

    /// Item 350 Q44's residual (review round 2): a slice `volume
    /// read-slices` brought back twice is recorded at the second read's
    /// `clone-<label>-<uuid>/slice_<id>.dat`, and the first read's file
    /// (the path a write session froze, rotted and marked) has no row. When
    /// the set is released, that file and its mark go with it: the slice id
    /// is the set's own. A file named for another slice id stays.
    #[test]
    fn a_released_set_takes_a_frozen_read_back_copy_of_its_slice_with_it() {
        let (conn, stage_set_id, _path, dir) = seed_stage_set();
        let id = slice_id(&conn, stage_set_id, 1);
        let read_into = |clone: &str, name: &str| -> PathBuf {
            let d = dir.path().join(clone);
            fs::create_dir_all(&d).unwrap();
            let p = d.join(name);
            fs::write(&p, b"staged slice bytes").unwrap();
            p
        };
        let frozen = read_into("clone-V-OLD-u-uuid", &format!("slice_{id}.dat"));
        crate::staging::mark_hash_mismatch(&frozen, "volume \"V-PAUSED\" wrote it as tape file 9")
            .unwrap();
        let now = read_into("clone-V-NEW-u-uuid", &format!("slice_{id}.dat"));
        let foreign = read_into("clone-V-OLD-u-uuid", &format!("slice_{}.dat", id + 1000));
        conn.execute(
            "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
            params![now.to_string_lossy(), id],
        )
        .unwrap();
        seed_write(&conn, stage_set_id, "V1", "completed");

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1, "{report:?}");
        assert!(!now.exists(), "the recorded copy is released");
        assert!(
            !frozen.exists(),
            "the frozen read-back copy goes with its set"
        );
        assert!(
            !crate::staging::hash_mismatch_marker(&frozen).exists(),
            "and its mark"
        );
        assert!(foreign.exists(), "another slice's file stays");
        assert_eq!(report.files_removed, 2, "{report:?}");
    }

    #[test]
    fn default_guard_cleans_when_the_only_planned_copy_completed() {
        let (conn, _stage_set_id, path, dir) = seed_stage_set();
        seed_write(&conn, _stage_set_id, "V1", "completed");

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert_eq!(report.files_removed, 1);
        assert!(!path.exists(), "staged file should have been removed");
    }

    #[test]
    fn default_guard_refuses_when_no_write_exists_at_all() {
        let (conn, _stage_set_id, path, dir) = seed_stage_set();

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 0);
        assert_eq!(report.files_removed, 0);
        assert!(path.exists(), "never-written stage_set must not be cleaned");
    }

    /// Issue #248: `CleanScope::Units` must restrict the sweep to
    /// stage_sets whose snapshot belongs to one of the given unit ids —
    /// direct, unit-level pin of the scoping mechanism `collection::batch::
    /// execute_batch` relies on. Two units, each independently eligible
    /// under the exact same non-force guard (one `writes` row, all
    /// `'completed'`); only one is named in `scope`.
    #[test]
    fn scope_units_only_cleans_stage_sets_belonging_to_the_given_units() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();

        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path());

        let mut unit_ids = Vec::new();
        let mut staged_paths = Vec::new();
        for name in ["unit-a", "unit-b"] {
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                 VALUES (?1, ?1, ?2, '/tmp/u', 'active')",
                params![name, tenant_id],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (?1, 1, 'staged', '/tmp/u', 1, 10)",
                params![unit_id],
            )
            .unwrap();
            let snapshot_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snapshot_id],
            )
            .unwrap();
            let stage_set_id = conn.last_insert_rowid();

            let path = dir.path().join(format!("{name}.age"));
            std::fs::write(&path, b"staged slice bytes").unwrap();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                            sha256_plain, sha256_encrypted, staging_path)
                 VALUES (?1, 1, 19, 19, 'deadbeef', 'deadbeef', ?2)",
                params![stage_set_id, path.to_string_lossy()],
            )
            .unwrap();
            seed_write(&conn, stage_set_id, &format!("V-{name}"), "completed");

            unit_ids.push(unit_id);
            staged_paths.push(path);
        }

        let report =
            clean_staging(&conn, &config, false, CleanScope::Units(&[unit_ids[0]])).unwrap();
        assert_eq!(
            report.sets_cleaned, 1,
            "only unit-a's stage_set is in scope, even though unit-b's is equally eligible"
        );
        assert!(
            !staged_paths[0].exists(),
            "unit-a's staged file must be removed -- it was in scope"
        );
        assert!(
            staged_paths[1].exists(),
            "unit-b's staged file must survive -- it was never in scope"
        );
    }

    /// An empty `CleanScope::Units` slice matches no `'staged'` set — it
    /// must not silently widen back to `Whole` for that branch (e.g. via a
    /// malformed `... IN ()` that some SQL engines would treat as
    /// always-true). This seeds only a `'staged'` set, so it does not by
    /// itself prove anything about the `'failed'` branch — see
    /// `scope_units_empty_slice_still_sweeps_a_failed_set` below for that
    /// (issue #262).
    #[test]
    fn scope_units_empty_slice_matches_nothing() {
        let (conn, _stage_set_id, path, dir) = seed_stage_set();
        seed_write(&conn, _stage_set_id, "V1", "completed");

        let report = clean_staging(
            &conn,
            &config_for(dir.path()),
            false,
            CleanScope::Units(&[]),
        )
        .unwrap();
        assert_eq!(report.sets_cleaned, 0);
        assert!(
            path.exists(),
            "an empty scope must match nothing, not fall back to a whole-database sweep"
        );
    }

    /// Issue #262: `CleanScope::Units` never restricts the `'failed'`
    /// branch, not even with an empty unit slice — a `'failed'` set has no
    /// copy requirement for any unit-scoped selection to protect. Before
    /// #262 this was UNTRUE: `CleanScope::Units(&[])` short-circuited to a
    /// no-op via an early return, so a `'failed'` set was silently retained
    /// whenever a caller's scope happened to be empty (e.g. a batch with no
    /// covered units at all).
    #[test]
    fn scope_units_empty_slice_still_sweeps_a_failed_set() {
        let (conn, stage_set_id, path, dir) = seed_stage_set_with_status("failed");

        let report = clean_staging(
            &conn,
            &config_for(dir.path()),
            false,
            CleanScope::Units(&[]),
        )
        .unwrap();
        assert_eq!(
            report.sets_cleaned, 1,
            "the 'failed' set must still be swept"
        );
        assert!(!path.exists());

        let status: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "cleaned");
    }

    /// Issue #262: `CleanScope::Units` restricted to unit A must still
    /// sweep a `'failed'` set belonging to a DIFFERENT unit B, not named in
    /// scope at all -- the direct pin, at this function's own level, of the
    /// ruling that `'failed'` sets are exempt from `scope` entirely. The
    /// integration-level pin (through the CLI) is
    /// `cli::staging::tests::clean_sweeps_a_failed_set_even_while_another_unit_is_under_copied`.
    #[test]
    fn scope_units_sweeps_a_failed_set_outside_the_named_units() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path());

        // Unit A: a 'staged' set, in scope.
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('a', 'a', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_a = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/u', 1, 10)",
            params![unit_a],
        )
        .unwrap();
        let snap_a = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap_a],
        )
        .unwrap();
        let stage_set_a = conn.last_insert_rowid();
        let path_a = dir.path().join("a.age");
        std::fs::write(&path_a, b"a bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 7, 7, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_a, path_a.to_string_lossy()],
        )
        .unwrap();
        seed_write(&conn, stage_set_a, "V-A", "completed");

        // Unit B: a 'failed' set, NOT named in scope.
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('b', 'b', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'created', '/tmp/u', 1, 10)",
            params![unit_b],
        )
        .unwrap();
        let snap_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'failed', 524288)",
            params![snap_b],
        )
        .unwrap();
        let stage_set_b = conn.last_insert_rowid();
        let path_b = dir.path().join("b.age");
        std::fs::write(&path_b, b"b bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 7, 7, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_b, path_b.to_string_lossy()],
        )
        .unwrap();

        let report = clean_staging(&conn, &config, false, CleanScope::Units(&[unit_a])).unwrap();
        assert_eq!(
            report.sets_cleaned, 2,
            "both A ('staged', in scope) and B ('failed', out of scope) must be swept"
        );
        assert!(!path_a.exists());
        assert!(
            !path_b.exists(),
            "B's 'failed' set must be swept even though B was never named in scope"
        );
    }

    /// Issue #278's root scenario, at this function's own level: the SAME
    /// unit has a version-1 stage_set (one completed write) and a
    /// version-4 stage_set that was staged and never written anywhere.
    /// `CleanScope::UnitVersion { unit_id, version: 1 }` with `force =
    /// true` must release version 1's bytes but leave version 4's alone —
    /// `Units(&[unit_id])` cannot make this distinction at all, since it
    /// matches every `'staged'` set for the unit regardless of version.
    #[test]
    fn scope_unit_version_releases_only_the_named_version_of_a_unit() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('photos', 'photos', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path());

        // v1: one completed write.
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'current', '/tmp/u', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snap1 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap1],
        )
        .unwrap();
        let stage_set_v1 = conn.last_insert_rowid();
        let path_v1 = dir.path().join("v1.age");
        std::fs::write(&path_v1, b"v1 bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 8, 8, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_v1, path_v1.to_string_lossy()],
        )
        .unwrap();
        seed_write(&conn, stage_set_v1, "V1", "completed");

        // v4: staged, never written anywhere.
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 4, 'current', '/tmp/u', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snap4 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap4],
        )
        .unwrap();
        let stage_set_v4 = conn.last_insert_rowid();
        let path_v4 = dir.path().join("v4.age");
        std::fs::write(&path_v4, b"v4 bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 8, 8, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_v4, path_v4.to_string_lossy()],
        )
        .unwrap();

        let report = clean_staging(
            &conn,
            &config,
            true,
            CleanScope::UnitVersion {
                unit_id,
                version: 1,
            },
        )
        .unwrap();
        assert_eq!(report.sets_cleaned, 1, "only v1 must be in scope");
        assert!(!path_v1.exists(), "v1's staged bytes must be released");
        assert!(
            path_v4.exists(),
            "v4 was never written anywhere -- a version-scoped release of v1 \
             must not reach it just because it shares a unit with v1"
        );

        let status_v4: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_v4],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status_v4, "staged", "v4's stage_set must be untouched");
    }

    /// The third contract item `CleanScope::UnitVersion`'s own doc comment
    /// promises, at this function's level: a `'failed'` set belonging to a
    /// unit and version NOT named in scope must still be swept — the same
    /// issue #262 ruling `Units` already honors
    /// (`scope_units_sweeps_a_failed_set_outside_the_named_units` above),
    /// now pinned for the narrower scope too.
    #[test]
    fn scope_unit_version_still_sweeps_a_failed_set_outside_the_named_scope() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path());

        // Unit A, version 1: a 'staged' set, in scope.
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('a', 'a', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_a = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/u', 1, 10)",
            params![unit_a],
        )
        .unwrap();
        let snap_a = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap_a],
        )
        .unwrap();
        let stage_set_a = conn.last_insert_rowid();
        let path_a = dir.path().join("a.age");
        std::fs::write(&path_a, b"a bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 7, 7, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_a, path_a.to_string_lossy()],
        )
        .unwrap();
        seed_write(&conn, stage_set_a, "V-A", "completed");

        // Unit B, version 1: a 'failed' set, NOT the (unit, version) named
        // in scope.
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('b', 'b', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'created', '/tmp/u', 1, 10)",
            params![unit_b],
        )
        .unwrap();
        let snap_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'failed', 524288)",
            params![snap_b],
        )
        .unwrap();
        let stage_set_b = conn.last_insert_rowid();
        let path_b = dir.path().join("b.age");
        std::fs::write(&path_b, b"b bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 7, 7, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_b, path_b.to_string_lossy()],
        )
        .unwrap();

        let report = clean_staging(
            &conn,
            &config,
            false,
            CleanScope::UnitVersion {
                unit_id: unit_a,
                version: 1,
            },
        )
        .unwrap();
        assert_eq!(
            report.sets_cleaned, 2,
            "both A (in scope) and B ('failed', out of scope) must be swept"
        );
        assert!(!path_a.exists());
        assert!(
            !path_b.exists(),
            "B's 'failed' set must be swept even though B was never named in scope"
        );
    }

    /// The §3.5 regression case: a stage_set planned onto TWO cartridges (2
    /// copies) where one copy sealed but the other has not yet — the default
    /// guard must refuse, because the still-unsealed copy's session may need
    /// to re-read these exact staged files. The pre-T6 guard (`EXISTS
    /// completed`) would have wrongly cleaned this, since it only checked
    /// that AT LEAST ONE write was completed.
    #[test]
    fn default_guard_refuses_when_a_second_planned_copy_is_not_yet_sealed() {
        for blocking_status in ["planned", "in_progress", "interrupted"] {
            let (conn, stage_set_id, path, dir) = seed_stage_set();
            seed_write(&conn, stage_set_id, "V-SEALED", "completed");
            seed_write(&conn, stage_set_id, "V-PENDING", blocking_status);

            let report =
                clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
            assert_eq!(
                report.sets_cleaned, 0,
                "must not clean while a copy is '{blocking_status}'"
            );
            assert!(
                path.exists(),
                "staged file must survive while a copy is '{blocking_status}'"
            );
        }
    }

    /// Terminal-but-not-success copies (aborted/failed) also block the
    /// default guard: that planned copy never happened, so per §3.5/§11 the
    /// staging inputs are still "on the hook" until the operator either
    /// completes it or explicitly forces cleanup.
    #[test]
    fn default_guard_refuses_when_a_second_planned_copy_aborted_or_failed() {
        for terminal_non_success in ["aborted", "failed"] {
            let (conn, stage_set_id, path, dir) = seed_stage_set();
            seed_write(&conn, stage_set_id, "V-SEALED", "completed");
            seed_write(&conn, stage_set_id, "V-DEAD", terminal_non_success);

            let report =
                clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
            assert_eq!(
                report.sets_cleaned, 0,
                "must not clean while a copy is '{terminal_non_success}'"
            );
            assert!(path.exists());
        }
    }

    // --- a set the tape did not take (ADR-0012 item 288) ---

    /// A set planned onto a tape that sealed short and not written has no
    /// row: it was never written, and the next `volume write` writes it from
    /// these slices, so a bare clean keeps it. The positive control is the
    /// same set with a `completed` row, which the same call releases.
    #[test]
    fn default_guard_keeps_a_set_the_short_tape_did_not_take() {
        let (conn, stage_set_id, path, dir) = seed_stage_set();

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert_eq!(
            report.sets_cleaned, 0,
            "a set with no write must stay staged"
        );
        assert!(path.exists());

        seed_write(&conn, stage_set_id, "V-NEXT", "completed");
        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert_eq!(
            report.sets_cleaned, 1,
            "positive control: completed releases"
        );
        assert_eq!(report.files_removed, 1);
        assert!(!path.exists());
    }

    /// Beside a completed copy, any other row that is not `completed` still
    /// keeps the staging.
    #[test]
    fn an_unfinished_or_abandoned_write_elsewhere_keeps_the_staging() {
        for other in ["planned", "in_progress", "interrupted", "aborted", "failed"] {
            let (conn, stage_set_id, path, dir) = seed_stage_set();
            seed_write(&conn, stage_set_id, "V-SEALED", "completed");
            seed_write(&conn, stage_set_id, "V-OTHER", other);

            let report =
                clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
            assert_eq!(report.sets_cleaned, 0, "must not clean beside '{other}'");
            assert!(path.exists(), "staged file must survive beside '{other}'");
        }
    }

    /// `release_blocker`: no row reads as never written, a completed copy as
    /// releasable, and an interrupted or aborted row as itself.
    #[test]
    fn release_blocker_classifies_the_rows_a_set_has() {
        let (conn, stage_set_id, _path, _dir) = seed_stage_set();
        assert_eq!(
            release_blocker(&conn, stage_set_id).unwrap(),
            ReleaseBlocker::NeverWritten,
            "no row at all is never written"
        );
        seed_write(&conn, stage_set_id, "V-NEXT", "completed");
        assert_eq!(
            release_blocker(&conn, stage_set_id).unwrap(),
            ReleaseBlocker::None
        );

        let (conn, stage_set_id, _path, _dir) = seed_stage_set();
        seed_write(&conn, stage_set_id, "V-PAUSED", "interrupted");
        assert_eq!(
            release_blocker(&conn, stage_set_id).unwrap(),
            ReleaseBlocker::Interrupted {
                volume_label: Some("V-PAUSED".into())
            }
        );

        let (conn, stage_set_id, _path, _dir) = seed_stage_set();
        seed_write(&conn, stage_set_id, "V-DEAD", "aborted");
        assert_eq!(
            release_blocker(&conn, stage_set_id).unwrap(),
            ReleaseBlocker::Abandoned { reconfirm_on: None }
        );
    }

    /// A short-sealed session is finished with its directory: its volume is
    /// sealed and confirmed, and the slices a `range` row did write stay in
    /// `write_positions`. So `range`, like `completed`, frees the directory.
    #[test]
    fn session_dir_reclaimed_when_write_is_a_range() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session_dir = seed_session_dir_with_write(&conn, dir.path(), "range");

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();

        assert!(!session_dir.exists());
        assert_eq!(report.session_dirs_reclaimed, 1);
        assert_eq!(report.session_dirs_retained, 0);
    }

    /// Every `writes.status` the schema admits is either one that keeps a
    /// session directory ([`SESSION_NON_TERMINAL`]) or one this module
    /// treats as finished with it. A status added to the schema fails here
    /// until someone decides which it is (`live_status_check`'s reason).
    #[test]
    fn session_dir_statuses_cover_every_write_status() {
        // `range` (039, ADR-0012 item 121) is terminal: its volume is sealed
        // and confirmed, and its written slices stay in `write_positions`.
        let finished = ["completed", "range", "failed", "aborted"];
        let mut covered: Vec<String> = SESSION_NON_TERMINAL
            .iter()
            .chain(finished.iter())
            .map(|s| s.to_string())
            .collect();
        covered.sort();
        assert_eq!(covered, crate::db::live_status_check("writes"));
    }

    #[test]
    fn force_cleans_regardless_of_write_status() {
        let (conn, stage_set_id, path, dir) = seed_stage_set();
        seed_write(&conn, stage_set_id, "V-PENDING", "planned");

        let report =
            clean_staging(&conn, &config_for(dir.path()), true, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert!(!path.exists());
    }

    /// Issue #98: a `'failed'` stage_set is cleaned unconditionally — no
    /// `writes` row can exist for it (it never reached `'staged'`), so the
    /// `'staged'` guard's "wait for every planned copy" logic doesn't apply.
    /// `--force` is not required.
    #[test]
    fn failed_set_is_cleaned_unconditionally_without_force() {
        let (conn, stage_set_id, path, dir) = seed_stage_set_with_status("failed");

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert!(!path.exists(), "failed set's .age file should be removed");

        let status: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "cleaned");
    }

    /// Issue #108: when an unlink FAILS, the file is stranded permanently —
    /// `staging_path` was nulled before the unlink, and `.age` discovery is
    /// strictly `staging_path IS NOT NULL`, so no later `stage clean` can
    /// ever find it. The report must therefore carry the PATH, not just bump
    /// an error counter: this is the operator's one and only notice.
    ///
    /// The failure is induced by making the file's parent directory
    /// read-only, which is the realistic shape (a read-only mount, an ACL, a
    /// permissions mistake) and needs no fault injection in the code itself.
    #[test]
    fn a_failed_unlink_is_reported_with_its_path_not_just_an_error_count() {
        let (conn, _stage_set_id, path, dir) = seed_stage_set_with_status("failed");

        // Move the .age into a subdirectory we can seal, so the rest of the
        // staging dir stays writable (session-dir reclamation walks it).
        let locked = dir.path().join("locked");
        fs::create_dir_all(&locked).unwrap();
        let moved = locked.join(path.file_name().unwrap());
        fs::rename(&path, &moved).unwrap();
        conn.execute(
            "UPDATE stage_slices SET staging_path = ?1",
            params![moved.to_str().unwrap()],
        )
        .unwrap();

        let mut perms = fs::metadata(&locked).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o500);
        fs::set_permissions(&locked, perms).unwrap();

        // Verify the seal actually blocks US before asserting on it. Root
        // ignores directory write permission, and so do some filesystems, so
        // without this probe the test would silently assert nothing on those
        // hosts. Probing the real precondition beats guessing at it from a
        // uid — and it needs no new dependency.
        if fs::write(locked.join(".probe"), b"x").is_ok() {
            let _ = fs::remove_file(locked.join(".probe"));
            let mut p = fs::metadata(&locked).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o700);
            fs::set_permissions(&locked, p).unwrap();
            eprintln!(
                "SKIPPED: a read-only directory does not block writes here \
                 (running as root, or a filesystem that ignores the mode), so \
                 an unlink failure cannot be induced"
            );
            return;
        }

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();

        // Restore write permission first, so the TempDir can clean up even
        // if an assertion below fails.
        let mut perms = fs::metadata(&locked).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
        fs::set_permissions(&locked, perms).unwrap();

        assert_eq!(report.errors, 1, "the unlink must have failed");
        assert_eq!(
            report.stranded.len(),
            1,
            "a failed unlink must be recorded with its path — nothing will \
             ever rediscover this file, so a bare count tells the operator \
             that something is wrong but not which file"
        );
        assert_eq!(report.stranded[0], moved);
        assert!(moved.exists(), "the file really is still there");

        // And the row is already nulled, which is exactly why no later clean
        // can find it — the property that makes naming the path essential.
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM stage_slices WHERE staging_path IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining, 0,
            "staging_path is nulled before the unlink, so re-running clean \
             finds nothing — this is the permanence #108 is about"
        );
    }

    /// The happy path must not report anything as stranded, or the notice
    /// above becomes noise that gets ignored.
    #[test]
    fn a_successful_clean_strands_nothing() {
        let (conn, _id, path, dir) = seed_stage_set_with_status("failed");
        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert!(!path.exists());
        assert_eq!(report.errors, 0);
        assert!(report.stranded.is_empty());
    }

    /// The common crash shape: a `'failed'` stage_set with zero
    /// `stage_slices` rows (the process died before a slice was recorded)
    /// but `.tar.age` files left behind. `clean_staging` must find and
    /// remove them by dot-terminated filesystem prefix, exactly as
    /// `cleanup_failed_stage_set` (#54) would have if the process had lived
    /// long enough to run its own Err path.
    #[test]
    fn failed_set_with_no_slice_rows_removes_rowless_slices_by_prefix() {
        let (conn, stage_set_id, staging_dir, slice_1, slice_2, _dir) =
            seed_failed_stage_set_with_rowless_slices();

        let report =
            clean_staging(&conn, &config_for(&staging_dir), false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert_eq!(report.files_removed, 2, "both rowless slices");
        assert!(!slice_1.exists(), "rowless slice 1 must be removed");
        assert!(!slice_2.exists(), "rowless slice 2 must be removed");

        let status: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "cleaned");
    }

    // --- Change 1: session directory reclamation (issue #95) ---

    /// A `writes` row referencing a session dir, at the given status, plus a
    /// small file inside the dir to prove size accounting.
    fn seed_session_dir_with_write(conn: &Connection, staging_dir: &Path, status: &str) -> PathBuf {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('u-uuid-s', 'u', ?1, '/tmp/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/u', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snapshot_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snapshot_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('V-SESS', 'lto', 'lto0', 2500000000000, 'active')",
            [],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();

        let session_dir = staging_dir
            .join("sessions")
            .join(format!("V-SESS-{status}"));
        fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("0000_id_thunk"), b"frozen bytes").unwrap();

        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, session_dir)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                stage_set_id,
                snapshot_id,
                volume_id,
                status,
                session_dir.to_string_lossy(),
            ],
        )
        .unwrap();

        session_dir
    }

    /// §3.5's explicit requirement: a session dir referenced by an
    /// `interrupted`/`planned`/`in_progress` row must survive reclamation —
    /// deleting it would silently convert a resumable session into an
    /// unrecoverable one.
    #[test]
    fn session_dir_survives_while_any_write_is_non_terminal() {
        for status in ["planned", "in_progress", "interrupted"] {
            let conn = db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let session_dir = seed_session_dir_with_write(&conn, dir.path(), status);

            let mut report = CleanReport::default();
            reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();

            assert!(
                session_dir.exists(),
                "session dir must survive while a write is '{status}'"
            );
            assert_eq!(report.session_dirs_reclaimed, 0);
            assert_eq!(report.session_dirs_retained, 1);
        }
    }

    /// A session dir whose only referencing write is `completed` is removed
    /// and its bytes counted.
    #[test]
    fn session_dir_reclaimed_when_write_is_completed() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session_dir = seed_session_dir_with_write(&conn, dir.path(), "completed");

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();

        assert!(!session_dir.exists());
        assert_eq!(report.session_dirs_reclaimed, 1);
        assert_eq!(report.bytes_freed, 12); // "frozen bytes".len()
    }

    /// Pins the wording-vs-intent decision: `failed` (with no non-terminal
    /// row) is reclaimable, not retained forever under a literal
    /// "terminal-success" reading.
    #[test]
    fn session_dir_reclaimed_when_write_is_failed() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session_dir = seed_session_dir_with_write(&conn, dir.path(), "failed");

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();

        assert!(!session_dir.exists());
        assert_eq!(report.session_dirs_reclaimed, 1);
    }

    /// A session dir with NO referencing `writes` row is an orphan: left
    /// alone by default (indistinguishable from a concurrent build() that
    /// hasn't reached plan() yet), removed only with `force`.
    #[test]
    fn orphan_session_dir_survives_without_force_and_is_removed_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions").join("V-ORPHAN-uuid");
        fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("stray"), b"orphan bytes").unwrap();

        let conn = db::open_memory().unwrap();

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();
        assert!(session_dir.exists(), "orphan must survive without force");
        assert_eq!(report.session_dirs_orphaned, 1);

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), true, &mut report).unwrap();
        assert!(!session_dir.exists(), "orphan must be removed with force");
    }

    /// Issue #402: a sealed volume whose session was `aborted` can still be
    /// counted — `volume resume` re-confirms it after a clean full verify
    /// (ADR-0012's 2026-09-23 amendment), loading its frozen `layout.json`
    /// from this directory. A bare clean must keep the directory and name
    /// the volume; `--force` removes it.
    #[test]
    fn a_sealed_aborted_sessions_dir_is_kept_until_force() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session_dir = seed_session_dir_with_write(&conn, dir.path(), "aborted");
        conn.execute(
            "UPDATE volumes SET status = 'initialized', sealed_at = datetime('now'),
                                observed_condition = 'ok'
             WHERE label = 'V-SESS'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'V-SESS'", [], |r| {
                r.get(0)
            })
            .unwrap();
        events::log_event(
            &conn,
            "volume",
            volume_id,
            Some("V-SESS"),
            "write_aborted",
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            crate::volume::session::aborted_session_reconfirmable_after_verify(&conn, volume_id)
                .unwrap(),
            "positive control: resume would re-confirm this session after a verify"
        );

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();
        assert!(
            session_dir.exists(),
            "the frozen layout a re-confirm needs must survive a bare clean"
        );
        assert_eq!(report.session_dirs_reclaimed, 0);
        assert_eq!(report.session_dirs_retained, 1);
        assert_eq!(report.session_dirs_awaiting_reconfirm, vec!["V-SESS"]);

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), true, &mut report).unwrap();
        assert!(!session_dir.exists(), "--force removes it");
        assert_eq!(report.session_dirs_reclaimed, 1);
    }

    /// The counterpart: an `aborted` session on a volume whose seal was
    /// never recorded can never be re-confirmed, so its directory is still
    /// reclaimed by a bare clean, exactly as before issue #402.
    #[test]
    fn an_unsealed_aborted_sessions_dir_is_still_reclaimed() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session_dir = seed_session_dir_with_write(&conn, dir.path(), "aborted");
        conn.execute(
            "UPDATE volumes SET status = 'initialized' WHERE label = 'V-SESS'",
            [],
        )
        .unwrap();

        let mut report = CleanReport::default();
        reclaim_session_dirs(&conn, &config_for(dir.path()), false, &mut report).unwrap();
        assert!(!session_dir.exists());
        assert_eq!(report.session_dirs_reclaimed, 1);
        assert!(report.session_dirs_awaiting_reconfirm.is_empty());
    }

    /// Issue #402: the release's catalog half is ONE transaction. Statement
    /// by statement, a crash or a busy timeout between the per-slice
    /// updates left a set 'staged' with some paths nulled — a partial unit
    /// the next write sealed as a full copy. Counted with a commit hook:
    /// two slices, a status change and its event are one commit.
    #[test]
    fn the_catalog_release_commits_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let (mut conn, stage_set_id, path, dir) = seed_stage_set();
        let second = dir.path().join("slice_2.age");
        std::fs::write(&second, b"second staged slice").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                       sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 2, 19, 19, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_id, second.to_string_lossy()],
        )
        .unwrap();

        let commits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&commits);
        conn.commit_hook(Some(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            false
        }))
        .unwrap();

        let report =
            clean_staging(&conn, &config_for(dir.path()), true, CleanScope::Whole).unwrap();
        conn.commit_hook(None::<fn() -> bool>).unwrap();

        assert_eq!(
            report.sets_cleaned, 1,
            "positive control: the set was released"
        );
        assert!(!path.exists() && !second.exists());
        assert_eq!(
            commits.load(Ordering::SeqCst),
            1,
            "nulling the paths, the status change and its event must be one commit"
        );
        let nulled: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM stage_slices WHERE staging_path IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulled, 2);
    }

    /// Issue #402: a half-written `{prefix}N.tar.age` — the crash came
    /// after the encryption started and before its `stage_slices` row —
    /// has no row, so discovery by row never saw it. The prefix scan
    /// finds it.
    #[test]
    fn a_failed_sets_rowless_age_file_is_removed_by_prefix() {
        let (conn, stage_set_id, _path, dir) = seed_stage_set_with_status("failed");
        let prefix = crate::staging::archive_base_prefix("u-uuid", 1, stage_set_id);
        let half_written = dir.path().join(format!("{prefix}2.tar.age"));
        std::fs::write(&half_written, b"half an encryption").unwrap();
        // A sibling stage set's file must not match (the trailing dot).
        let sibling = dir.path().join(format!(
            "{}1.tar.age",
            crate::staging::archive_base_prefix("u-uuid", 1, stage_set_id * 10)
        ));
        std::fs::write(&sibling, b"not ours").unwrap();

        let report =
            clean_staging(&conn, &config_for(dir.path()), false, CleanScope::Whole).unwrap();
        assert!(
            !half_written.exists(),
            "the row-less .tar.age must be removed"
        );
        assert!(
            sibling.exists(),
            "another stage set's file is never touched"
        );
        assert_eq!(report.files_removed, 2, "the recorded slice and the orphan");
    }

    /// Issue #402: an older build's interrupted clean nulled a slice's
    /// path and never unlinked the file. Releasing that set now finds the
    /// file by its stage-set prefix and removes it, instead of stranding
    /// up to a slice's size of ciphertext forever.
    #[test]
    fn releasing_a_half_cleaned_set_removes_its_nulled_age_files() {
        let (conn, stage_set_id, path, dir) = seed_stage_set();
        let prefix = crate::staging::archive_base_prefix("u-uuid", 1, stage_set_id);
        let stranded = dir.path().join(format!("{prefix}2.tar.age"));
        std::fs::write(&stranded, b"nulled but not unlinked").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                       sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 2, 23, 23, 'deadbeef', 'deadbeef', NULL)",
            params![stage_set_id],
        )
        .unwrap();

        let report =
            clean_staging(&conn, &config_for(dir.path()), true, CleanScope::Whole).unwrap();
        assert!(!path.exists());
        assert!(
            !stranded.exists(),
            "the stranded ciphertext is found by prefix"
        );
        assert_eq!(report.files_removed, 2);
    }

    /// ADR-0012 item 349 Q38 (issue #402's intent: `stage list` shows what
    /// `volume write` refuses): a staged slice a write marked when its bytes
    /// did not match their recorded hash, and that still does not, is shown
    /// with the set's problems and its remedy, though it is whole by size.
    /// Once its bytes match again it is not, and its mark is gone, as at the
    /// write's own check.
    #[test]
    fn staging_status_reports_a_slice_marked_by_a_hash_mismatch() {
        let (conn, _stage_set_id, path, _dir) = seed_stage_set();
        conn.execute(
            "UPDATE stage_slices SET encrypted_bytes = ?1",
            params![fs::metadata(&path).unwrap().len() as i64],
        )
        .unwrap();
        let marker =
            crate::staging::mark_hash_mismatch(&path, "volume \"L6-0005\" wrote it as tape file 9")
                .unwrap();
        let info = staging_status(&conn).unwrap();
        assert_eq!(info[0].on_disk_problems.len(), 1, "{info:?}");
        let problem = &info[0].on_disk_problems[0];
        assert!(problem.starts_with("slice 1: "), "{problem}");
        assert!(
            problem.contains("did not match its recorded hash when volume \"L6-0005\" wrote it")
                && problem.contains("and still does not"),
            "{problem}"
        );
        assert_eq!(
            info[0].remedy.as_deref(),
            Some(
                "tapectl stage clean --unit u --version 1 --force && \
                 tapectl stage create u --version 1"
            )
        );

        // Its bytes match their recorded hash again: nothing to show.
        conn.execute(
            "UPDATE stage_slices SET sha256_encrypted = ?1",
            params![crate::volume::layout_model::hash_file(&path).unwrap()],
        )
        .unwrap();
        let info = staging_status(&conn).unwrap();
        assert!(
            info[0].on_disk_problems.is_empty() && info[0].remedy.is_none(),
            "{info:?}"
        );
        assert!(!marker.exists(), "the mark goes once the slice matches");
    }

    /// A write of `stage_set_id` in `status` on a new volume `label`, whose
    /// session carries the slices `slice_ids` (one `write_positions` row
    /// each, as `plan` inserts one per slice entry of its frozen Layout), at
    /// `position` on from tape file 8, `pos_status`.
    fn seed_carrying(
        conn: &Connection,
        stage_set_id: i64,
        label: &str,
        status: &str,
        slice_ids: &[i64],
        pos_status: &str,
    ) {
        seed_write(conn, stage_set_id, label, status);
        let write_id = conn.last_insert_rowid();
        for (k, id) in slice_ids.iter().enumerate() {
            conn.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                 VALUES (?1, ?2, ?3, ?4)",
                params![write_id, id, (8 + k).to_string(), pos_status],
            )
            .unwrap();
        }
    }

    /// The id of slice `number` of `stage_set_id`.
    fn slice_id(conn: &Connection, stage_set_id: i64, number: i64) -> i64 {
        conn.query_row(
            "SELECT id FROM stage_slices WHERE stage_set_id = ?1 AND slice_number = ?2",
            params![stage_set_id, number],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// ADR-0012 item 347 Q14 (item 349 Q38; item 350 Q44: `stage list`
    /// agrees with the resume's refusal): a set not whole on disk whose
    /// slice a write session still open on a volume carries is shown with a
    /// remedy that clears that session first, replaces the slice, then
    /// writes the volume again. With no sealed copy holding the slice, a
    /// slice staged again cannot match the hash the session recorded on its
    /// tape, so the session cannot be continued. A session that does not
    /// carry the slice needs no abort, nor does a live one (`in_progress`,
    /// which abort refuses). `staging_status_reports_a_slice_marked_by_a_hash_mismatch`
    /// is the same set with no session.
    #[test]
    fn staging_status_remedy_inside_an_open_session_starts_with_volume_abort() {
        use crate::cli::remedy_commands::{assert_names_parsing_commands, assert_parses};
        // A set with a marked slice and a write row `status` on V-PAUSED,
        // whose session carries the slice when `carries`; its remedy.
        let remedy_with = |status: &str, unit_status: &str, carries: bool| -> String {
            let (conn, stage_set_id, path, _dir) = seed_stage_set();
            conn.execute(
                "UPDATE stage_slices SET encrypted_bytes = ?1",
                params![fs::metadata(&path).unwrap().len() as i64],
            )
            .unwrap();
            conn.execute("UPDATE units SET status = ?1", params![unit_status])
                .unwrap();
            crate::staging::mark_hash_mismatch(
                &path,
                "volume \"V-PAUSED\" wrote it as tape file 9",
            )
            .unwrap();
            let carried = if carries {
                vec![slice_id(&conn, stage_set_id, 1)]
            } else {
                Vec::new()
            };
            seed_carrying(&conn, stage_set_id, "V-PAUSED", status, &carried, "pending");
            let info = staging_status(&conn).unwrap();
            assert_eq!(info[0].on_disk_problems.len(), 1, "{status}: {info:?}");
            info[0].remedy.clone().unwrap()
        };

        for status in ["interrupted", "planned"] {
            let remedy = remedy_with(status, "active", true);
            assert_eq!(
                remedy,
                "tapectl volume abort V-PAUSED && \
                 tapectl stage clean --unit u --version 1 --force && \
                 tapectl stage create u --version 1 && \
                 tapectl volume write V-PAUSED",
                "{status}"
            );
            for command in remedy.split(" && ") {
                assert_parses(command);
            }
        }

        // A session that does not carry the slice is not cleared.
        let plain = "tapectl stage clean --unit u --version 1 --force && \
                     tapectl stage create u --version 1";
        assert_eq!(remedy_with("interrupted", "active", false), plain);
        // A live write (`in_progress`; `db::open` sweeps a dead one) is not
        // aborted: `volume abort` refuses it.
        assert_eq!(remedy_with("in_progress", "active", true), plain);

        // A remedy that is prose, not a command, is not chained to with `&&`.
        let prose = remedy_with("interrupted", "missing", true);
        assert!(
            prose.starts_with("`tapectl volume abort V-PAUSED`, then: no sealed copy to read back"),
            "{prose}"
        );
        assert_names_parsing_commands(
            &prose,
            &[],
            &[
                "tapectl volume abort V-PAUSED",
                "tapectl catalog locate u",
                "tapectl volume write V-PAUSED",
            ],
        );
    }

    /// Item 350 Q44's residual (review round 2): `volume read-slices --from`
    /// restores the rows its source volume's write names, so the remedy for
    /// slice rows a caller judged bad (the abort route's, and `stage
    /// list`'s) names a whole copy of the version only when that copy holds
    /// them. A copy of ANOTHER stage set of the same version would restore
    /// other rows and leave the bad one bad. The rows' own holder is named
    /// instead; with none, the version is staged again.
    #[test]
    fn a_bad_slices_remedy_never_names_a_copy_of_another_stage_set_of_its_version() {
        // The version staged twice: set A sealed whole on V-OTHER (its own
        // row written there), set B staged, with its slice 1 judged bad.
        let fixture = || {
            let (conn, set_b, _path, dir) = seed_stage_set();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 SELECT snapshot_id, 'cleaned', slice_size FROM stage_sets WHERE id = ?1",
                params![set_b],
            )
            .unwrap();
            let set_a = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                            encrypted_bytes, sha256_plain, sha256_encrypted)
                 VALUES (?1, 1, 19, 19, 'other', 'other')",
                params![set_a],
            )
            .unwrap();
            seed_carrying(
                &conn,
                set_a,
                "V-OTHER",
                "completed",
                &[slice_id(&conn, set_a, 1)],
                "written",
            );
            conn.execute(
                "UPDATE volumes SET status = 'sealed', sealed_at = datetime('now')
                 WHERE label = 'V-OTHER'",
                [],
            )
            .unwrap();
            (conn, set_b, dir)
        };
        let remedy = |conn: &Connection, set_b: i64| -> String {
            let unit_id: i64 = conn
                .query_row("SELECT id FROM units WHERE name = 'u'", [], |r| r.get(0))
                .unwrap();
            crate::staging::incomplete_set_remedy_knowing(
                conn,
                unit_id,
                "u",
                1,
                "active",
                None,
                &[slice_id(conn, set_b, 1)],
            )
            .unwrap()
        };

        // No copy holds B's row: the version is staged again, not read
        // back from A's copy.
        let (conn, set_b, _dir) = fixture();
        assert_eq!(
            remedy(&conn, set_b),
            "tapectl stage clean --unit u --version 1 --force && \
             tapectl stage create u --version 1"
        );

        // A range on V-MINE holds B's row: it is the source, not V-OTHER.
        let (conn, set_b, _dir) = fixture();
        seed_range_on(&conn, set_b, "V-MINE", 1..=1);
        assert_eq!(
            remedy(&conn, set_b),
            "tapectl volume read-slices u --from V-MINE --version 1"
        );

        // Positive control: a whole copy that holds the row is named, as
        // before.
        let (conn, set_b, _dir) = fixture();
        let row = slice_id(&conn, set_b, 1);
        seed_carrying(&conn, set_b, "V-WHOLE", "completed", &[row], "written");
        conn.execute(
            "UPDATE volumes SET status = 'sealed', sealed_at = datetime('now')
             WHERE label = 'V-WHOLE'",
            [],
        )
        .unwrap();
        assert_eq!(
            remedy(&conn, set_b),
            "tapectl volume read-slices u --from V-WHOLE --version 1"
        );
    }

    /// Item 350 (Q44) for `stage list`: EVERY open session that carries a
    /// bad slice of the set is named, in the order its rows were planned,
    /// and none that does not. With no sealed copy holding the slice: an
    /// abort of each, the replacement, then a write of each. With one: the
    /// slice read back from it, then a `volume resume` of each interrupted
    /// session (which sends the slice read back); a planned session, which
    /// `volume resume` cannot continue, is still aborted and written again.
    #[test]
    fn staging_status_names_every_open_session_that_carries_the_bad_slice() {
        use crate::cli::remedy_commands::assert_parses;
        let (conn, stage_set_id, files, _dir) = seed_span(2);
        let (one, two) = (
            slice_id(&conn, stage_set_id, 1),
            slice_id(&conn, stage_set_id, 2),
        );
        crate::staging::mark_hash_mismatch(&files[0], "volume \"V-A\" wrote it as tape file 9")
            .unwrap();
        seed_carrying(
            &conn,
            stage_set_id,
            "V-A",
            "interrupted",
            &[one, two],
            "pending",
        );
        seed_carrying(&conn, stage_set_id, "V-C", "interrupted", &[two], "pending");
        seed_carrying(&conn, stage_set_id, "V-B", "interrupted", &[one], "pending");
        let remedy = |conn: &Connection| -> String {
            let info = staging_status(conn).unwrap();
            assert_eq!(info[0].on_disk_problems.len(), 1, "{info:?}");
            let remedy = info[0].remedy.clone().unwrap();
            for command in remedy.split(" && ") {
                assert_parses(command);
            }
            remedy
        };
        assert_eq!(
            remedy(&conn),
            "tapectl volume abort V-A && tapectl volume abort V-B && \
             tapectl stage clean --unit u --version 1 --force && \
             tapectl stage create u --version 1 && \
             tapectl volume write V-A && tapectl volume write V-B"
        );

        // An interrupted session whose seal is recorded only confirms on
        // resume and sends nothing, so it is not named (as `volume resume`
        // never asks it the marked-slice question). Control first: before
        // its seal is recorded it is named.
        seed_carrying(&conn, stage_set_id, "V-S", "interrupted", &[one], "pending");
        assert!(
            remedy(&conn).contains("tapectl volume abort V-S"),
            "control"
        );
        conn.execute(
            "UPDATE volumes SET sealed_at = '2026-12-15T00:00:00Z' WHERE label = 'V-S'",
            [],
        )
        .unwrap();
        assert_eq!(
            remedy(&conn),
            "tapectl volume abort V-A && tapectl volume abort V-B && \
             tapectl stage clean --unit u --version 1 --force && \
             tapectl stage create u --version 1 && \
             tapectl volume write V-A && tapectl volume write V-B"
        );

        // A sealed copy that holds the slice row, and a planned session.
        sealed_volume(&conn, "COPY");
        let copy_id = conn.last_insert_rowid();
        let snapshot_id: i64 = conn
            .query_row(
                "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snapshot_id, copy_id],
        )
        .unwrap();
        let write_id = conn.last_insert_rowid();
        for (k, id) in [one, two].iter().enumerate() {
            conn.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                 VALUES (?1, ?2, ?3, 'written')",
                params![write_id, id, (8 + k).to_string()],
            )
            .unwrap();
        }
        seed_carrying(&conn, stage_set_id, "V-P", "planned", &[one], "pending");
        assert_eq!(
            remedy(&conn),
            "tapectl volume abort V-P && \
             tapectl volume read-slices u --from COPY --version 1 && \
             tapectl volume resume V-A && tapectl volume resume V-B && \
             tapectl volume write V-P"
        );
    }

    /// Issue #402: `stage list` looks at the files, not only the
    /// status column, and names the remedy.
    #[test]
    fn staging_status_reports_a_staged_set_whose_file_is_gone() {
        let (conn, _stage_set_id, path, _dir) = seed_stage_set();
        // The fixture records 19 bytes for an 18-byte file; make it true.
        conn.execute(
            "UPDATE stage_slices SET encrypted_bytes = ?1",
            params![fs::metadata(&path).unwrap().len() as i64],
        )
        .unwrap();
        let whole = staging_status(&conn).unwrap();
        assert!(
            whole[0].on_disk_problems.is_empty() && whole[0].remedy.is_none(),
            "positive control: a whole set reports nothing: {whole:?}"
        );

        std::fs::remove_file(&path).unwrap();
        let info = staging_status(&conn).unwrap();
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].on_disk_problems.len(), 1, "{info:?}");
        assert!(info[0].on_disk_problems[0].starts_with("slice 1:"));
        assert_eq!(
            info[0].remedy.as_deref(),
            Some(
                "tapectl stage clean --unit u --version 1 --force && \
                 tapectl stage create u --version 1"
            )
        );
    }

    // --- per-slice release (1.7.0, issue #478; ADR-0012 items 121, 127, 129) ---

    /// [`seed_stage_set`]'s set with `n` slices, each a real file whose
    /// recorded size is its size: `(conn, stage_set_id, files by slice
    /// number from 1, TempDir guard)`.
    fn seed_span(n: i64) -> (Connection, i64, Vec<PathBuf>, tempfile::TempDir) {
        let (conn, stage_set_id, first, dir) = seed_stage_set();
        let bytes = b"staged slice bytes";
        let mut files = vec![first];
        for k in 2..=n {
            let path = dir.path().join(format!("slice_{k}.age"));
            std::fs::write(&path, bytes).unwrap();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                            sha256_plain, sha256_encrypted, staging_path)
                 VALUES (?1, ?2, 18, 18, 'p', ?3, ?4)",
                params![stage_set_id, k, format!("e{k}"), path.to_string_lossy()],
            )
            .unwrap();
            files.push(path);
        }
        conn.execute(
            "UPDATE stage_slices SET encrypted_bytes = ?2 WHERE stage_set_id = ?1",
            params![stage_set_id, bytes.len() as i64],
        )
        .unwrap();
        conn.execute(
            "UPDATE stage_sets SET num_slices = ?2 WHERE id = ?1",
            params![stage_set_id, n],
        )
        .unwrap();
        (conn, stage_set_id, files, dir)
    }

    /// A new `sealed` volume `label` (eligible: condition `ok` by default).
    fn sealed_volume(conn: &Connection, label: &str) -> i64 {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status,
                                  sealed_at)
             VALUES (?1, 'lto', 'lto0', 2500000000000, 'sealed', datetime('now'))",
            params![label],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// A `range` write of `stage_set_id` on a new sealed
    /// volume `label`, holding the slices `written`, with every later slice
    /// planned and `pending` (the tape ended first): the row confirm leaves.
    fn seed_range_on(
        conn: &Connection,
        stage_set_id: i64,
        label: &str,
        written: std::ops::RangeInclusive<i64>,
    ) {
        let volume_id = sealed_volume(conn, label);
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT id, snapshot_id, ?2, 'range' FROM stage_sets WHERE id = ?1",
            params![stage_set_id, volume_id],
        )
        .unwrap();
        let write_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
             SELECT ?1, id, CAST(5 + slice_number AS TEXT),
                    CASE WHEN slice_number <= ?4 THEN 'written' ELSE 'pending' END
               FROM stage_slices WHERE stage_set_id = ?2 AND slice_number >= ?3",
            params![write_id, stage_set_id, written.start(), written.end()],
        )
        .unwrap();
    }

    /// Review 15 Q16 (B2-2, UX1-8; ADR-0012 item 365): an unscoped
    /// `--force` keeps a set an interrupted session revalidates against,
    /// and one a span in progress continues from, and names both; the
    /// positive control, `Whole` (what `--unit` reaches), releases both.
    #[test]
    fn an_unscoped_force_keeps_interrupted_and_spanning_sets() {
        for scope in [CleanScope::WholeKeepingResumable, CleanScope::Whole] {
            let (conn, interrupted, first, dir) = seed_stage_set();
            seed_write(&conn, interrupted, "V-INT", "interrupted");
            // A second unit's spanning set: slices 1-2 on a sealed tape,
            // slice 3 owed.
            let tenant: i64 = conn
                .query_row("SELECT id FROM tenants", [], |r| r.get(0))
                .unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                 VALUES ('s-uuid', 's', ?1, '/tmp/s', 'active')",
                params![tenant],
            )
            .unwrap();
            let unit_s = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count,
                                        total_size)
                 VALUES (?1, 1, 'staged', '/tmp/s', 1, 10)",
                params![unit_s],
            )
            .unwrap();
            let snap = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
                 VALUES (?1, 'staged', 524288, 3)",
                params![snap],
            )
            .unwrap();
            let span = conn.last_insert_rowid();
            let mut span_files = Vec::new();
            for k in 1..=3 {
                let path = dir.path().join(format!("span_{k}.age"));
                std::fs::write(&path, b"x").unwrap();
                conn.execute(
                    "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                                encrypted_bytes, sha256_plain,
                                                sha256_encrypted, staging_path)
                     VALUES (?1, ?2, 1, 1, 'p', ?3, ?4)",
                    params![span, k, format!("s{k}"), path.to_string_lossy()],
                )
                .unwrap();
                span_files.push(path);
            }
            seed_range_on(&conn, span, "V-SPAN", 1..=2);

            if matches!(scope, CleanScope::WholeKeepingResumable) {
                let kept = kept_from_whole_force(&conn).unwrap();
                assert_eq!(
                    kept,
                    vec![
                        KeptResumable {
                            stage_set_id: interrupted,
                            unit: "u".into(),
                            version: 1,
                            interrupted_on: Some("V-INT".into()),
                        },
                        KeptResumable {
                            stage_set_id: span,
                            unit: "s".into(),
                            version: 1,
                            interrupted_on: None,
                        },
                    ]
                );
            }
            let report = clean_staging(&conn, &config_for(dir.path()), true, scope).unwrap();
            let keeps = matches!(scope, CleanScope::WholeKeepingResumable);
            assert_eq!(report.sets_cleaned, if keeps { 0 } else { 2 });
            assert_eq!(first.exists(), keeps);
            assert_eq!(span_files[2].exists(), keeps);
            assert_eq!(
                set_status(&conn, interrupted),
                if keeps { "staged" } else { "cleaned" }
            );
        }
    }

    /// Review 15 Q3 (X2-2, ADR-0012 item 365): a released (`cleaned`) set's
    /// `.tar.age` files that a crash between the release's commit and its
    /// unlinks left on disk, named by no row, are reclaimed by `stage clean`,
    /// forced or not. One a row still names is kept, as are another set's
    /// files and every clone directory (those keep their own age rule).
    #[test]
    fn stage_clean_reclaims_a_cleaned_sets_unnamed_ciphertext() {
        let (conn, set, path, dir) = seed_stage_set_with_status("cleaned");
        conn.execute("UPDATE stage_slices SET staging_path = NULL", [])
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let prefix = crate::staging::archive_base_prefix("u-uuid", 1, set);
        let stranded = dir.path().join(format!("{prefix}1.tar.age"));
        let stranded_2 = dir.path().join(format!("{prefix}2.tar.age"));
        let named = dir.path().join(format!("{prefix}3.tar.age"));
        let other_set = dir.path().join(format!(
            "{}1.tar.age",
            crate::staging::archive_base_prefix("u-uuid", 1, set + 1)
        ));
        let clone = dir.path().join("clone-L1-uuid");
        std::fs::create_dir(&clone).unwrap();
        let in_clone = clone.join("slice_1.dat");
        for f in [&stranded, &stranded_2, &named, &other_set, &in_clone] {
            std::fs::write(f, b"ciphertext").unwrap();
        }
        // A read-back recorded this path on a row: it stays.
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 3, 10, 10, 'p', 'e3', ?2)",
            params![set, named.to_string_lossy()],
        )
        .unwrap();

        let db_file = dir.path().join("tapectl.db");
        let mut report = CleanReport::default();
        reclaim_session_dirs_and_lockfiles(
            &conn,
            &config_for(dir.path()),
            &db_file,
            false,
            &mut report,
        )
        .unwrap();

        assert!(!stranded.exists() && !stranded_2.exists(), "reclaimed");
        assert_eq!(report.files_removed, 2, "{report:?}");
        assert_eq!(report.bytes_freed, 20);
        assert!(named.exists(), "a row still names it");
        assert!(other_set.exists(), "no cleaned set has that prefix");
        assert!(in_clone.exists(), "clone directories keep their age rule");
    }

    /// The second delta review's item 1: a set a rebuild made has SQLite's
    /// own id, so its name prefix can be the one another catalog staged
    /// under in this directory. Neither pass deletes by it: not the release
    /// of the set once a recovery read staged it again, not the sweep of
    /// `cleaned` sets. Its own read-back copy still goes with it.
    #[test]
    fn a_rebuilt_sets_name_prefix_deletes_nothing() {
        for status in ["staged", "cleaned"] {
            let (conn, set, path, dir) = seed_stage_set_with_status(status);
            conn.execute("UPDATE stage_sets SET origin = 'rebuilt'", [])
                .unwrap();
            let prefix = crate::staging::archive_base_prefix("u-uuid", 1, set);
            let others: Vec<PathBuf> = (1..=2)
                .map(|n| dir.path().join(format!("{prefix}{n}.tar.age")))
                .collect();
            for f in &others {
                std::fs::write(f, b"another catalog staged this").unwrap();
            }
            let slice: i64 = conn
                .query_row("SELECT id FROM stage_slices", [], |r| r.get(0))
                .unwrap();
            let clone = dir.path().join("clone-L1-uuid");
            std::fs::create_dir(&clone).unwrap();
            let read_back = clone.join(format!("slice_{slice}.dat"));
            std::fs::write(&read_back, b"an earlier read-back").unwrap();

            let config = config_for(dir.path());
            let mut report = clean_staging(&conn, &config, true, CleanScope::Whole).unwrap();
            let db_file = dir.path().join("tapectl.db");
            reclaim_session_dirs_and_lockfiles(&conn, &config, &db_file, false, &mut report)
                .unwrap();

            for f in &others {
                assert!(f.exists(), "{status}: {} was removed", f.display());
            }
            if status == "staged" {
                assert!(!path.exists(), "the set's recorded slice is released");
                assert!(!read_back.exists(), "and its own earlier read-back");
                assert_eq!(report.files_removed, 2, "{report:?}");
            } else {
                assert_eq!(report.files_removed, 0, "{report:?}");
            }
        }
    }

    /// A `completed` write of the whole set on a new sealed volume `label`.
    fn seed_whole_on(conn: &Connection, stage_set_id: i64, label: &str) {
        let volume_id = sealed_volume(conn, label);
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT id, snapshot_id, ?2, 'completed' FROM stage_sets WHERE id = ?1",
            params![stage_set_id, volume_id],
        )
        .unwrap();
    }

    /// Per slice of `stage_set_id`, in slice order: whether a path is still
    /// recorded, and whether `released_at` is set.
    fn slice_rows(conn: &Connection, stage_set_id: i64) -> Vec<(bool, bool)> {
        conn.prepare(
            "SELECT staging_path IS NOT NULL, released_at IS NOT NULL FROM stage_slices
             WHERE stage_set_id = ?1 ORDER BY slice_number",
        )
        .unwrap()
        .query_map(params![stage_set_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
    }

    fn set_status(conn: &Connection, stage_set_id: i64) -> String {
        conn.query_row(
            "SELECT status FROM stage_sets WHERE id = ?1",
            params![stage_set_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A `range` row is terminal: alone or beside a `completed` one it
    /// blocks nothing, and the set it belongs to is a per-slice candidate,
    /// never a whole-set one. Beside a write that is live, resumable or
    /// abandoned it excuses nothing, exactly as a `completed` row does not.
    #[test]
    fn a_range_row_is_terminal_and_never_holds_staging_as_an_unfinished_write_would() {
        let predicates = |conn: &Connection, id: i64| -> (bool, bool) {
            conn.query_row(
                &format!(
                    "SELECT {}, {}",
                    release_candidate_predicate_sql("?1"),
                    slice_release_candidate_predicate_sql("?1")
                ),
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };

        let (conn, set, _files, _dir) = seed_span(4);
        assert_eq!(
            predicates(&conn, set),
            (false, false),
            "positive control: no write at all is neither"
        );
        seed_range_on(&conn, set, "V-R1", 1..=2);
        assert_eq!(release_blocker(&conn, set).unwrap(), ReleaseBlocker::None);
        assert_eq!(
            predicates(&conn, set),
            (false, true),
            "a set holding a range is released slice by slice, never whole"
        );
        seed_whole_on(&conn, set, "V-W2");
        assert_eq!(release_blocker(&conn, set).unwrap(), ReleaseBlocker::None);
        assert_eq!(predicates(&conn, set), (false, true));

        for (other, want) in [
            (
                "interrupted",
                ReleaseBlocker::Interrupted {
                    volume_label: Some("V-OTHER".into()),
                },
            ),
            (
                "in_progress",
                ReleaseBlocker::WriteInFlight {
                    volume_label: Some("V-OTHER".into()),
                },
            ),
            ("aborted", ReleaseBlocker::Abandoned { reconfirm_on: None }),
        ] {
            let (conn, set, _files, _dir) = seed_span(4);
            seed_range_on(&conn, set, "V-R1", 1..=2);
            seed_write(&conn, set, "V-OTHER", other);
            assert_eq!(release_blocker(&conn, set).unwrap(), want, "{other}");
            assert_eq!(predicates(&conn, set), (false, false), "{other}");
        }

        // A set with no range row reads exactly as in 1.6.0.
        let (conn, set, _files, _dir) = seed_span(2);
        seed_whole_on(&conn, set, "V-W1");
        assert_eq!(predicates(&conn, set), (true, false));
    }

    /// Copy target 1 on the two-volume range fixture (tape 1 holds slices
    /// 1..2 as a `range` row, tape 2 slices 3..4): after tape 1 its two
    /// slices are released and the other two named short; after tape 2 the
    /// rest go and the set is `cleaned`, with its status-change event.
    #[test]
    fn per_slice_release_at_copy_target_one_frees_each_tapes_range() {
        let (conn, set, files, dir) = seed_span(4);
        let config = config_for(dir.path());
        seed_range_on(&conn, set, "V-T1", 1..=2);

        let report = release_covered_slices(&conn, &config, set, 1).unwrap();
        assert_eq!(report.slices_released, vec![(set, vec![1, 2])]);
        assert_eq!(report.slices_short, vec![(set, vec![3, 4])]);
        assert_eq!(
            (report.sets_cleaned, report.files_removed),
            (0, 2),
            "{report:?}"
        );
        assert_eq!(
            slice_rows(&conn, set),
            [(false, true), (false, true), (true, false), (true, false)]
        );
        assert!(!files[0].exists() && !files[1].exists());
        assert!(files[2].exists() && files[3].exists());
        assert_eq!(set_status(&conn, set), "staged");

        let again = release_covered_slices(&conn, &config, set, 1).unwrap();
        assert!(
            again.slices_released.is_empty() && again.files_removed == 0,
            "a released slice is never released twice: {again:?}"
        );

        seed_range_on(&conn, set, "V-T2", 3..=4);
        let report = release_covered_slices(&conn, &config, set, 1).unwrap();
        assert_eq!(report.slices_released, vec![(set, vec![3, 4])]);
        assert!(report.slices_short.is_empty(), "{report:?}");
        assert_eq!((report.sets_cleaned, report.files_removed), (1, 2));
        assert!(files.iter().all(|f| !f.exists()));
        assert_eq!(set_status(&conn, set), "cleaned");
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE entity_type = 'stage_set' AND entity_id = ?1
                   AND action = 'status_change' AND new_value = 'cleaned'",
                params![set],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            events, 1,
            "the set's last slice moves it to cleaned, logged"
        );
    }

    /// Copy target 2 on item 93's layout: tape 1 `range` 1..2, tape 2 the
    /// whole set `completed`, tape 3 `range` 3..4. Nothing is released after
    /// tape 1; after tape 2 slices 1..2 have their two copies and 3..4 one;
    /// after tape 3 every slice has two and the set is cleaned.
    #[test]
    fn per_slice_release_at_copy_target_two_follows_each_slices_copies() {
        let (conn, set, files, dir) = seed_span(4);
        let config = config_for(dir.path());

        seed_range_on(&conn, set, "V-T1", 1..=2);
        let report = release_covered_slices(&conn, &config, set, 2).unwrap();
        assert!(report.slices_released.is_empty(), "{report:?}");
        assert_eq!(report.slices_short, vec![(set, vec![1, 2, 3, 4])]);
        assert!(files.iter().all(|f| f.exists()));

        seed_whole_on(&conn, set, "V-T2");
        let report = release_covered_slices(&conn, &config, set, 2).unwrap();
        assert_eq!(report.slices_released, vec![(set, vec![1, 2])]);
        assert_eq!(report.slices_short, vec![(set, vec![3, 4])]);
        assert_eq!(set_status(&conn, set), "staged");
        assert!(!files[0].exists() && !files[1].exists());
        assert!(files[2].exists() && files[3].exists());

        seed_range_on(&conn, set, "V-T3", 3..=4);
        let report = release_covered_slices(&conn, &config, set, 2).unwrap();
        assert_eq!(report.slices_released, vec![(set, vec![3, 4])]);
        assert_eq!(report.sets_cleaned, 1);
        assert_eq!(set_status(&conn, set), "cleaned");
        assert!(files.iter().all(|f| !f.exists()));
    }

    /// A set with no `range` row has every slice on the same volumes: the
    /// per-slice release never touches it, even one that reached its tape
    /// whole, and `clean_staging` releases it whole, row for row: every path
    /// cleared, no `released_at` set.
    #[test]
    fn a_set_with_no_range_row_is_released_whole() {
        let (conn, set, files, dir) = seed_span(3);
        let config = config_for(dir.path());
        seed_whole_on(&conn, set, "V-W1");

        let report = release_covered_slices(&conn, &config, set, 1).unwrap();
        assert_eq!(report.files_removed, 0, "{report:?}");
        assert!(report.slices_released.is_empty() && report.slices_short.is_empty());
        assert!(files.iter().all(|f| f.exists()));

        let report = clean_staging(&conn, &config, false, CleanScope::Whole).unwrap();
        assert_eq!((report.sets_cleaned, report.files_removed), (1, 3));
        assert!(report.slices_released.is_empty());
        assert_eq!(slice_rows(&conn, set), [(false, false); 3]);
        assert_eq!(set_status(&conn, set), "cleaned");
    }

    /// The whole-set release never takes a set holding a range, even one
    /// with a `completed` row beside it (item 93's middle tape): its other
    /// slices may be short. `--force` still releases it whole.
    #[test]
    fn clean_staging_leaves_a_set_holding_a_range_to_the_per_slice_release() {
        let (conn, set, files, dir) = seed_span(4);
        let config = config_for(dir.path());
        seed_range_on(&conn, set, "V-T1", 1..=2);
        seed_whole_on(&conn, set, "V-T2");

        let report = clean_staging(&conn, &config, false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 0, "{report:?}");
        assert!(files.iter().all(|f| f.exists()));

        let report = clean_staging(&conn, &config, true, CleanScope::Whole).unwrap();
        assert_eq!((report.sets_cleaned, report.files_removed), (1, 4));
        assert_eq!(set_status(&conn, set), "cleaned");
    }

    /// Beside a write that is live, resumable or abandoned, a set holding a
    /// range keeps every slice, as a whole set does: those rows read these
    /// slices, or may.
    #[test]
    fn per_slice_release_keeps_every_slice_beside_an_unfinished_write() {
        for other in ["planned", "in_progress", "interrupted", "aborted", "failed"] {
            let (conn, set, files, dir) = seed_span(4);
            seed_range_on(&conn, set, "V-T1", 1..=2);
            seed_write(&conn, set, "V-OTHER", other);

            let report = release_covered_slices(&conn, &config_for(dir.path()), set, 1).unwrap();
            assert!(report.slices_released.is_empty(), "{other}: {report:?}");
            assert!(files.iter().all(|f| f.exists()), "{other}");
        }
    }

    /// Issue #376 holds for the per-slice release too: with the lock of a
    /// volume the set is planned onto held, nothing is released and the set
    /// is named; released, the same call frees the covered slices.
    #[test]
    fn per_slice_release_keeps_a_set_a_live_session_is_writing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = db::open(&db_file).unwrap();
        let (set, first, dir) = seed_stage_set_rows(&conn, "staged");
        seed_range_on(&conn, set, "V-T1", 1..=1);
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 2, 19, 19, 'p', 'e2', NULL)",
            params![set],
        )
        .unwrap();
        seed_write(&conn, set, "V-LIVE", "completed");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'V-LIVE'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let holder_conn = Connection::open(&db_file).unwrap();
        let holder =
            crate::staging::lock::acquire_volume(&holder_conn, volume_id, "V-LIVE").unwrap();

        let config = config_for(dir.path());
        let report = release_covered_slices(&conn, &config, set, 1).unwrap();
        assert_eq!(
            report.held_by_live_session,
            vec![(set, vec!["V-LIVE".to_string()])]
        );
        assert!(report.slices_released.is_empty());
        assert!(first.exists());

        drop(holder);
        let report = release_covered_slices(&conn, &config, set, 1).unwrap();
        assert_eq!(report.slices_released, vec![(set, vec![1])]);
        assert!(!first.exists());
    }

    /// Clearing the paths, setting `released_at` and the set's move to
    /// `cleaned` with its event are one commit (issue #402's rule, kept).
    #[test]
    fn the_per_slice_release_commits_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let (mut conn, set, _files, dir) = seed_span(3);
        seed_range_on(&conn, set, "V-T1", 1..=2);
        seed_range_on(&conn, set, "V-T2", 3..=3);
        let commits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&commits);
        conn.commit_hook(Some(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            false
        }))
        .unwrap();
        let report = release_covered_slices(&conn, &config_for(dir.path()), set, 1).unwrap();
        conn.commit_hook(None::<fn() -> bool>).unwrap();

        assert_eq!(report.sets_cleaned, 1, "positive control: {report:?}");
        assert_eq!(commits.load(Ordering::SeqCst), 1);
    }

    /// A slice is released only when some eligible volume holds it: a floor
    /// of 0 (which config refuses anyway) never frees a slice on no tape.
    #[test]
    fn per_slice_release_never_frees_a_slice_no_eligible_volume_holds() {
        let (conn, set, files, dir) = seed_span(2);
        seed_range_on(&conn, set, "V-T1", 1..=1);
        let report = release_covered_slices(&conn, &config_for(dir.path()), set, 0).unwrap();
        assert_eq!(report.slices_released, vec![(set, vec![1])]);
        assert_eq!(report.slices_short, vec![(set, vec![2])]);
        assert!(files[1].exists());
    }

    /// [`slices_short_of`] names the staged slices below the floor and
    /// never a released one.
    #[test]
    fn slices_short_of_names_only_staged_slices_below_the_floor() {
        let (conn, set, _files, dir) = seed_span(4);
        seed_range_on(&conn, set, "V-T1", 1..=2);
        assert_eq!(slices_short_of(&conn, set, 1).unwrap(), [3, 4]);
        assert_eq!(slices_short_of(&conn, set, 2).unwrap(), [1, 2, 3, 4]);
        release_covered_slices(&conn, &config_for(dir.path()), set, 1).unwrap();
        assert_eq!(
            slices_short_of(&conn, set, 2).unwrap(),
            [3, 4],
            "slices 1..2 are released: they hold no staging"
        );
    }

    #[test]
    fn describe_slice_numbers_writes_runs() {
        assert_eq!(describe_slice_numbers(&[]), "");
        assert_eq!(describe_slice_numbers(&[3]), "3");
        assert_eq!(describe_slice_numbers(&[1, 2, 3, 5, 7, 8]), "1-3, 5, 7-8");
    }

    /// `stage list` shows a set released in part, and the #402 check it
    /// runs accepts the released slices; a whole staged set lists nothing.
    #[test]
    fn staging_status_shows_a_partly_released_set() {
        let (conn, set, _files, dir) = seed_span(4);
        let whole = staging_status(&conn).unwrap();
        assert!(whole[0].released_slices.is_empty() && whole[0].staged_slices.is_empty());

        seed_range_on(&conn, set, "V-T1", 1..=2);
        release_covered_slices(&conn, &config_for(dir.path()), set, 1).unwrap();
        let info = staging_status(&conn).unwrap();
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].released_slices, [1, 2]);
        assert_eq!(info[0].staged_slices, [3, 4]);
        assert_eq!(info[0].write_count, 1, "the range row is a write");
        assert!(
            info[0].on_disk_problems.is_empty() && info[0].remedy.is_none(),
            "released slices are not missing: {info:?}"
        );
    }

    // --- Change 2: lockfile reclamation (issue #95) ---

    /// A lockfile for a `staging` (non-terminal) stage_set must survive —
    /// the load-bearing precondition: unlinking a lockfile that a live
    /// process might still hold (or re-acquire) risks a second flock
    /// succeeding on a fresh inode at the same path while the original
    /// holder's flock is still live on the old one. `staging` sets are the
    /// only ones this can happen to, since `stage_set_id`s are unique and
    /// monotonic — a terminal set's lock can never be contended again.
    #[test]
    fn lockfile_for_staging_stage_set_survives() {
        let (conn, stage_set_id, _path, _dir) = seed_stage_set_with_status("staging");

        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let _lock = crate::staging::lock::acquire(&db_file, stage_set_id).unwrap();
        let path = crate::staging::lock::lock_path(&db_file, stage_set_id);
        assert!(path.exists());

        let mut report = CleanReport::default();
        reclaim_lockfiles(&conn, &db_file, &mut report).unwrap();
        assert!(path.exists(), "lockfile for a 'staging' set must survive");
        assert_eq!(report.lockfiles_reclaimed, 0);
    }

    /// Lockfiles for terminal stage_sets (`staged`, `failed`, `cleaned`) are
    /// removed.
    #[test]
    fn lockfile_for_terminal_stage_set_is_removed() {
        for status in ["staged", "failed", "cleaned"] {
            let (conn, stage_set_id, _path, _dir) = seed_stage_set_with_status(status);

            let tmp = tempfile::TempDir::new().unwrap();
            let db_file = tmp.path().join("tapectl.db");
            let _lock = crate::staging::lock::acquire(&db_file, stage_set_id).unwrap();
            drop(_lock);
            let path = crate::staging::lock::lock_path(&db_file, stage_set_id);
            assert!(path.exists());

            let mut report = CleanReport::default();
            reclaim_lockfiles(&conn, &db_file, &mut report).unwrap();
            assert!(
                !path.exists(),
                "lockfile for a '{status}' set must be removed"
            );
            assert_eq!(report.lockfiles_reclaimed, 1);
        }
    }

    /// Issue #465 item 5: `<home>/tmp` holds the plaintext of a stage or a
    /// write for a moment (tar's file list, the write's `catalog.db`);
    /// a hard kill leaves it. `stage clean` removes what is older than a
    /// day — by the newest change anywhere in it, since a live write's file
    /// is rewritten inside a directory whose own mtime stays put — and
    /// never what is younger, which a live run is using.
    #[test]
    fn staging_clean_removes_home_tmp_entries_older_than_a_day_and_only_those() {
        let conn = db::open_memory().unwrap();
        let home = tempfile::tempdir().unwrap();
        let db_file = home.path().join("tapectl.db");
        let tmp = home.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let ago = |secs: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        let age = |path: &Path, secs: u64| {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(ago(secs))
                .unwrap();
        };
        let (day, hour) = (24 * 3600, 3600);

        // An old work directory and an old stray file: removed.
        let old_dir = tmp.join(".tar-list-old");
        std::fs::create_dir_all(old_dir.join("empty")).unwrap();
        std::fs::write(old_dir.join("tar-list-x"), b"x").unwrap();
        for p in [
            old_dir.join("tar-list-x"),
            old_dir.join("empty"),
            old_dir.clone(),
        ] {
            age(&p, 3 * day);
        }
        let old_file = tmp.join("catalog-old.db");
        std::fs::write(&old_file, b"x").unwrap();
        age(&old_file, 2 * day);
        // A young directory and file: kept.
        let young_dir = tmp.join(".tar-list-young");
        std::fs::create_dir_all(&young_dir).unwrap();
        age(&young_dir, hour);
        let young_file = tmp.join("catalog-young.db");
        std::fs::write(&young_file, b"x").unwrap();
        // The directory's own mtime is old, but a file inside it changed an
        // hour ago: a live run is writing there. Kept.
        let busy_dir = tmp.join(".tapectl-write-busy");
        std::fs::create_dir_all(&busy_dir).unwrap();
        std::fs::write(busy_dir.join("catalog.db"), b"x").unwrap();
        age(&busy_dir.join("catalog.db"), hour);
        age(&busy_dir, 3 * day);

        let mut report = CleanReport::default();
        reclaim_session_dirs_and_lockfiles(
            &conn,
            &config_for(home.path()),
            &db_file,
            false,
            &mut report,
        )
        .unwrap();

        assert!(!old_dir.exists(), "an old work directory is removed");
        assert!(!old_file.exists(), "an old file is removed");
        assert!(young_dir.exists(), "a young directory is kept");
        assert!(young_file.exists(), "a young file is kept");
        assert!(busy_dir.exists(), "a directory written to lately is kept");
        assert_eq!(report.home_leftovers_reclaimed, 2);
        assert!(report.bytes_freed >= 2, "{}", report.bytes_freed);
        assert!(tmp.exists(), "`tmp` itself stays");
    }

    /// Issue #474 item 3: `volume read-slices` and `volume compact-read`
    /// make `clone-*` / `compact-*` directories under staging, and
    /// `clean_staging` selects only `staged` and `failed` sets, so what a
    /// killed or older-build read left in one was never found. `stage
    /// clean` removes such a directory when no `staged` set references a
    /// file in it and it has been quiet for an hour: not a referenced one
    /// (that is a set's staged data), not a young one (a read may be going
    /// on), not a directory of another name.
    #[test]
    fn staging_clean_reaps_recovery_read_directories_nothing_staged_references() {
        let conn = db::open_memory().unwrap();
        let home = tempfile::tempdir().unwrap();
        let db_file = home.path().join("tapectl.db");
        let staging = tempfile::tempdir().unwrap();
        let (set_staged, _path, _guard) = seed_stage_set_rows(&conn, "staged");
        let snapshot_id: i64 = conn
            .query_row(
                "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                [set_staged],
                |r| r.get(0),
            )
            .unwrap();
        let ago = |secs: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        let make = |name: &str, age_secs: u64| -> PathBuf {
            let dir = staging.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("slice_1.dat");
            std::fs::write(&file, b"ciphertext").unwrap();
            for p in [&file, &dir] {
                std::fs::File::open(p)
                    .unwrap()
                    .set_modified(ago(age_secs))
                    .unwrap();
            }
            file
        };
        let (two_hours, minute) = (2 * 3600, 60);

        // Referenced by a `staged` set: kept however old.
        let referenced = make("clone-REF-uuid", two_hours);
        conn.execute(
            "UPDATE stage_slices SET staging_path = ?1 WHERE stage_set_id = ?2",
            params![referenced.to_string_lossy(), set_staged],
        )
        .unwrap();
        // Unreferenced and old: reaped, both kinds.
        let old_clone = make("clone-OLD-uuid", two_hours);
        let old_compact = make("compact-OLD", two_hours);
        // Unreferenced but young: a read may be going on.
        let young = make("clone-YOUNG-uuid", minute);
        // Named like neither: not this reaper's.
        let other = make("other-dir", two_hours);
        // An older build's strand: its slice's path sits on a `cleaned` set.
        let strand = make("clone-STRAND-uuid", two_hours);
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'cleaned', 524288)",
            params![snapshot_id],
        )
        .unwrap();
        let cleaned_set = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 10, 10, 'aa', 'aa', ?2)",
            params![cleaned_set, strand.to_string_lossy()],
        )
        .unwrap();

        let mut report = CleanReport::default();
        reclaim_session_dirs_and_lockfiles(
            &conn,
            &config_for(staging.path()),
            &db_file,
            false,
            &mut report,
        )
        .unwrap();

        assert!(referenced.exists(), "a staged set's data is kept");
        assert!(
            !old_clone.exists(),
            "an unreferenced old clone dir is reaped"
        );
        assert!(!old_compact.exists(), "so is a compact dir");
        assert!(young.exists(), "a young directory may be a live read's");
        assert!(other.exists(), "only clone-* and compact-* are touched");
        assert!(!strand.exists(), "a cleaned set's strand is reaped");
        let nulled: Option<String> = conn
            .query_row(
                "SELECT staging_path FROM stage_slices WHERE stage_set_id = ?1",
                [cleaned_set],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulled, None, "the stale path is nulled with the directory");
        assert_eq!(report.home_leftovers_reclaimed, 3);
        assert!(report.bytes_freed >= 30, "{}", report.bytes_freed);
        assert_eq!(report.errors, 0);
    }

    /// A sibling stage_set's files must never be swept up by
    /// another stage_set's prefix scan — the same collision this repo's
    /// `archive_base_prefix` trailing-dot convention already guards against
    /// for `cleanup_failed_stage_set`. Uses stage_set ids 1 and 10 so a
    /// naive (non-dot-terminated) prefix match would wrongly conflate them.
    #[test]
    fn failed_set_prefix_scan_does_not_touch_a_sibling_stage_sets_files() {
        let (conn, stage_set_id, staging_dir, slice_1, _slice_2, dir) =
            seed_failed_stage_set_with_rowless_slices();

        // A sibling stage_set (different id) sharing the same staging_dir,
        // deliberately NOT matched by this test's clean_staging call (it's
        // still 'staging', not 'failed' — never a cleanup candidate here).
        let other_uuid = "0123456789abcdef0123456789abcdef";
        let other_prefix = crate::staging::archive_base_prefix(other_uuid, 1, stage_set_id * 10);
        let other_path = dir.path().join(format!("{other_prefix}1.tar.age"));
        std::fs::write(&other_path, b"sibling's slice").unwrap();

        let report =
            clean_staging(&conn, &config_for(&staging_dir), false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert!(!slice_1.exists());
        assert!(
            other_path.exists(),
            "a sibling stage_set's files must survive"
        );
    }

    /// W3 (ADR-0012 item 347 Q18): the mark a write's hash mismatch left
    /// beside a staged slice goes when the slice does, and is not counted as
    /// a staged file.
    #[test]
    fn removing_a_staged_slice_removes_its_hash_mismatch_mark() {
        let tmp = tempfile::TempDir::new().unwrap();
        let slice = tmp.path().join("abc_v1_s1.1.tar.age");
        fs::write(&slice, b"ciphertext").unwrap();
        let marker =
            crate::staging::mark_hash_mismatch(&slice, "volume \"L\" wrote it as tape file 7")
                .unwrap();
        assert!(marker.exists(), "positive control: the mark is there");
        let mut report = CleanReport::default();
        remove_and_account(&slice, &mut report);
        assert!(!slice.exists() && !marker.exists());
        assert_eq!((report.files_removed, report.bytes_freed), (1, 10));
    }
}
