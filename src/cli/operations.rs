use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tracing::info;

use crate::cli::Globals;
use crate::config::{Config, TapectlPaths};
use crate::db::queries;
use crate::destructive::cartridge::CartridgeRetirePlan;
#[cfg(test)]
use crate::destructive::{below_policy_facts, refuse_last_eligible_copy, BEFORE_THE_COMMIT};
use crate::destructive::{
    retire_impacts, retire_impacts_json, retire_refusal_json, Commit, RetireImpact, Tier,
};
use crate::error::{Result, TapectlError};

// `cli::snapshot`'s dry run asks `snapshot delete`'s own refusals by these
// paths; they live with the command in `destructive::snapshot` (R3, #618).
pub(crate) use crate::destructive::snapshot::{
    snapshot_on_tape_refusal, snapshot_write_hold_refusal,
};

// Moved to their noun's module (A6); the old paths stay for tests/.
pub use crate::cli::snapshot::{snapshot_mark_reclaimable, snapshot_purge};

/// Retire a volume with impact analysis.
///
/// **Two gates, in ADR-0008's tier order** (ADR-0012, issue #147 — this
/// command shipped them inverted, prompting only at zero and letting
/// `--force` through):
///
/// 1. **Tier 3, absolute.** If retiring this volume takes any live version
///    to zero copies, [`refuse_last_eligible_copy`] refuses. It takes no
///    `force` parameter, so neither `--yes` nor anything else can reach
///    past it, and it runs first so no prompt can arrive before it.
/// 2. **Tier 2, overridable.** If the retirement leaves a live version
///    below its RESOLVED policy but above zero
///    ([`crate::destructive::below_policy_facts`]), the facts are displayed
///    and consent is required; `--yes` overrides, and a non-interactive
///    session with no `--yes` refuses rather than assuming consent (see
///    `cli::consent`).
///
/// Tier 1 (ADR-0004) is unchanged and never gates: evidence age is
/// displayed for every impacted unit that retains coverage, both in the
/// impact analysis and at the moment consent is asked.
///
/// `--dry-run` reports the same impact analysis — naming any version the
/// Tier-3 floor would refuse on — and changes nothing. A refusal is
/// reported through the normal return channel (`Err`) *and*, when `--json`
/// was requested, as a JSON object on stdout — a JSON consumer must be
/// able to see why, not just observe a non-zero exit.
pub fn volume_retire(
    conn: &Connection,
    config: &Config,
    label: &str,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    // The volume, its lock (none on a dry run), the impact analysis.
    let retire = crate::destructive::volume::plan_retire(conn, label, dry_run)?;
    let (vol_id, status, condition) = (retire.vol_id, &retire.status, &retire.condition);
    let (impacts, at_risk) = (&retire.impacts, &retire.at_risk);

    // --dry-run: report the impact analysis and stop, before any consent
    // prompt and before any mutation.
    if dry_run {
        if json_output {
            let mut obj = serde_json::json!({
                "volume": label,
                "affected_units": retire_impacts_json(impacts),
                "at_risk_units": at_risk,
            });
            obj["dry_run"] = serde_json::json!(true);
            crate::render::print_json(&obj);
        } else {
            print_retire_impact(label, status, condition, impacts, at_risk);
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let action = &retire.action;

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147). First,
    // and structurally undefeatable -- `refuse_last_eligible_copy` takes no
    // `force`, so `assume_yes` is not even in scope for this decision.
    if let Err(e) = retire.refuse_tier_three(conn) {
        if json_output {
            return Err(TapectlError::with_json(
                retire_refusal_json(label, impacts, at_risk, &e.to_string()),
                e,
            ));
        } else {
            // Impact analysis only -- it already carries the per-version
            // "REFUSED" line. The floor's own text is long, and `main`'s
            // error handler prints it to stderr on the way out; echoing it
            // here too would give the operator the same three paragraphs
            // twice at the one moment they most need to read them once.
            print_retire_impact(label, status, condition, impacts, at_risk);
        }
        return Err(e);
    }

    // ADR-0008 TIER 2: degraded but non-zero. Two populations reach it --
    // a version left below its resolved policy (issue #147's own case,
    // which had no gate at all), and a unit the impact analysis reads as
    // zero-copy WITHOUT the Tier-3 floor having fired. The second is not a
    // contradiction: the floor is defined by what the act REMOVES, so a
    // unit whose only claim is on this very volume while it sits
    // quarantined, or on a version already released, was at zero before
    // this command ran and stays there. Worth showing; not worth refusing.
    if let Tier::Two { below_policy } = retire.tier(conn, config)? {
        let mut facts: Vec<String> = at_risk
            .iter()
            .map(|name| {
                format!("unit \"{name}\" would have ZERO copies remaining after this retirement")
            })
            .collect();
        facts.extend(below_policy);
        // ADR-0004 Tier 1: also show evidence age for any OTHER impacted
        // unit that still retains coverage, so the prompt carries the full
        // picture, not just the zero-copy units (issue #91). Tier 1 is
        // display-only here too -- these units never gate the prompt.
        let now = chrono::Utc::now().naive_utc();
        for impact in impacts {
            if impact.other_copies != 0 {
                if let Some(line) =
                    crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
                {
                    facts.push(line);
                }
            }
        }

        if let Err(e) = crate::cli::consent::confirm(action, &facts, assume_yes) {
            let reason = e.to_string();
            if json_output {
                return Err(TapectlError::with_json(
                    retire_refusal_json(label, impacts, at_risk, &reason),
                    e,
                ));
            } else {
                // Impact analysis only, same as the Tier-3 path above: the
                // refusal now carries its facts (`cli::consent`), and
                // `main` prints it to stderr on the way out. One copy.
                print_retire_impact(label, status, condition, impacts, at_risk);
            }
            return Err(e);
        }
    }

    if !json_output {
        print_retire_impact(label, status, condition, impacts, at_risk);
    }

    // Actually retire: one IMMEDIATE transaction, the floor read again
    // inside it (`destructive::volume::apply_retire`).
    let freed = match crate::destructive::volume::apply_retire(conn, &retire)? {
        Commit::Done(freed) => freed,
        Commit::FloorMoved(e) => {
            if json_output {
                let now = retire_impacts(conn, vol_id)?;
                let at_risk_now: Vec<String> = now
                    .iter()
                    .filter(|impact| impact.other_copies == 0)
                    .map(|impact| impact.unit_name.clone())
                    .collect();
                return Err(TapectlError::with_json(
                    retire_refusal_json(label, &now, &at_risk_now, &e.to_string()),
                    e,
                ));
            }
            return Err(e);
        }
    };

    // `--json` speaks once the change is written: a refusal above is its
    // own JSON object, never a second one after this.
    if json_output {
        crate::render::print_json(
            &serde_json::json!({"volume": label, "affected_units": retire_impacts_json(impacts)}),
        );
    } else {
        println!("  Volume \"{label}\" retired.");
        if let Some(barcode) = &freed {
            println!("{}", freed_cartridge_hint(barcode));
        }
    }
    Ok(())
}

/// Return a volume `volume retire` gave up to service: `volume unretire`,
/// `volume retire`'s inverse while the volume's cartridge is not yet erased
/// (ADR-0012 items 316 and 326).
///
/// What `volume retire` records is all this reads
/// ([`crate::destructive::volume::plan_unretire`]):
/// the volume's move to `retired` (an `events` row, action `retired`, field
/// `status`, the status before as `old_value`, no details) and, when the
/// volume was the last live one on its cartridge, the cartridge's move
/// `in_use` -> `pending_erase` (a row of its own,
/// [`crate::destructive::free_cartridge_if_last_live`]). Both are put back,
/// each with its own audit row (`unretired` for the volume, `updated` for
/// the cartridge), in
/// one IMMEDIATE transaction that reads the plan again inside it and whose
/// UPDATEs restate the statuses they change from.
///
/// Refused, with nothing changed: a volume that is not `retired` (an
/// `erased` one: its cartridge was erased or marked erased); one retired by
/// another path (`cartridge retire`, whose way back is `cartridge
/// unretire`; `volume rewrite` and `volume compact-finish`, which retire a
/// source once its data is on another volume; or no recorded retirement at
/// all, as in a catalog rebuilt from tape); a status before the retirement
/// that is no status to return to; a cartridge erased or marked erased
/// since (the mount closed, an `erased` event after the retirement, or the
/// cartridge `available`); a `retired_permanent` cartridge.
///
/// It takes the retire family's lock
/// ([`crate::staging::lock::acquire_volume_to_change`]) before it reads
/// anything, as `volume retire` does; a dry run takes none. No floor and no prompt: returning a volume to
/// service removes no copy (ADR-0008 Tier 1, as `cartridge unretire`).
pub fn volume_unretire(conn: &Connection, label: &str, globals: Globals) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let unretire = crate::destructive::volume::plan_unretire(conn, label, dry_run)?;
    if dry_run {
        let plan = &unretire.plan;
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "volume": label,
                "status": "retired",
                "restored_status": plan.status_before,
                "cartridge_back_in_use": plan.cartridge_back.as_ref().map(|(_, b)| b),
                "dry_run": true,
            }));
        } else {
            println!(
                "  would return volume \"{label}\" to service: retired -> {}",
                plan.status_before
            );
            if let Some((_, barcode)) = &plan.cartridge_back {
                println!("  would return cartridge {barcode}: pending_erase -> in_use");
            }
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let plan = crate::destructive::volume::apply_unretire(conn, &unretire)?;

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "volume": label,
            "status": plan.status_before,
            "cartridge_back_in_use": plan.cartridge_back.as_ref().map(|(_, b)| b),
            "changed": true,
        }));
    } else {
        println!(
            "  Volume \"{label}\" returned to service: retired -> {}.",
            plan.status_before
        );
        if let Some((_, barcode)) = &plan.cartridge_back {
            println!("  Cartridge {barcode} is in_use again: it holds a live volume.");
        }
    }
    Ok(())
}

/// What `volume retire` says when it frees a cartridge. `cartridge erase`
/// comes first: it erases, reads the tape back and records the erase, and
/// that record is what lets the next `volume init` go ahead without `--force`
/// (ADR-0012 items 51, 52 and 57). `mark-erased` only records an erase done
/// some other way (issue #503).
fn freed_cartridge_hint(barcode: &str) -> String {
    format!(
        "  Cartridge {barcode} is now pending_erase — it holds no live volume. Load it and \
         run `tapectl cartridge erase`, which erases it, reads it back and records the \
         erase; if you erase it some other way, run `tapectl cartridge mark-erased \
         {barcode}` afterwards."
    )
}

/// The "Affected units" block every destructive command's impact prints:
/// each unit with its other copies, and `(none)` for no unit when
/// `say_none`. ADR-0008 Tier 3 (issues #147, #289): each version the
/// target holds the LAST eligible copy of is named, `last_copy` saying what
/// that refuses. In `--dry-run` this is the whole point -- a dry run that
/// stayed silent about an absolute refusal the real run is about to hit
/// would be worse than no dry run. ADR-0004 Tier 1: evidence age is
/// displayed wherever a destructive operation consumes copy coverage --
/// never gate, never a flag. Zero-copy units have no evidence to describe
/// (they keep only the ZERO-copies line).
fn print_affected_units(impacts: &[RetireImpact], say_none: bool, last_copy: &str) {
    println!("  Affected units:");
    if say_none && impacts.is_empty() {
        println!("    (none)");
    }
    let now = chrono::Utc::now().naive_utc();
    for impact in impacts {
        let warning = if impact.other_copies == 0 {
            " *** ZERO copies remaining! ***"
        } else {
            ""
        };
        println!(
            "    {} [{}]: {}{warning}",
            impact.unit_name,
            impact.unit_status,
            crate::render::plural(impact.other_copies, "other copy", "other copies")
        );
        for version in impact.at_stake.iter().filter(|v| v.copies_after == 0) {
            println!(
                "      *** v{} — {last_copy} (ADR-0008 Tier 3) ***",
                version.version
            );
        }
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                println!("      {line}");
            }
        }
    }
}

fn print_retire_impact(
    label: &str,
    status: &str,
    condition: &str,
    impacts: &[RetireImpact],
    at_risk: &[String],
) {
    println!("Retiring volume \"{label}\"");
    println!("  Current status: {status}");
    // Issue #242: a quarantined volume can read status "sealed" -- shown
    // before this destructive command runs, not just after.
    println!("  Current condition: {condition}");
    print_affected_units(
        impacts,
        false,
        "this volume is its LAST eligible copy; retirement is REFUSED",
    );
    if !at_risk.is_empty() {
        println!(
            "\n  WARNING: {} will have ZERO copies after retirement!",
            crate::render::plural(at_risk.len() as i64, "unit", "units")
        );
        println!("  Consider writing additional copies before retiring.");
    }
}

/// Retire a cartridge permanently: the medium must never be written again
/// (ADR-0011, issue #148).
///
/// This is the cartridge-level peer of [`volume_retire`], and ADR-0011 says
/// so explicitly — "it reuses that analysis rather than growing a second
/// one". So the coverage question is answered by [`retire_impacts`], the
/// one derivation `volume retire`, `unit mark-tape-only`, `compact-finish`
/// and ADR-0010's binding already share.
///
/// **Why the bound volumes are retired too.** ADR-0011's justification for
/// putting this at Tier 2 is that retiring a cartridge "removes a physical
/// copy from every coverage count that policy computes". That is only TRUE
/// if the volumes on it stop counting, and every coverage count in this
/// codebase runs through `policy::coverage`, which is a `volumes.status`
/// predicate. Leaving them `sealed` would mean displaying an impact
/// analysis for a loss that never happens, `audit` going on crediting a
/// medium the operator has declared unfit, and a Tier-2 gate that can never
/// fire. The `cartridge_volumes` mounts stay OPEN — the volume is still
/// physically on the cartridge; it is `cartridge mark-erased` that closes
/// them, because that is when the bytes actually go.
///
/// **Both ADR-0008 tiers, in order** (ADR-0012, issue #147 — this command
/// shipped them inverted too).
///
/// The old reading was that retirement is Tier 2 throughout, because
/// ADR-0011 is explicit that retiring a cartridge is "not an erasure" and
/// the data may still be readable. ADR-0012 overruled it: what the tier
/// turns on is not whether the plastic still holds bits, it is whether the
/// CATALOG will still credit a copy afterwards — and this command's own
/// justification is that it "removes a physical copy from every coverage
/// count that policy computes". A cartridge carrying the last eligible copy
/// of a live version therefore hits the absolute floor
/// ([`refuse_last_eligible_copy`]) before any consent is asked, and no flag
/// reaches past it.
///
/// Everything short of that stays Tier 2, and consent is still asked EVERY
/// time — retiring a medium permanently is a declaration worth confirming
/// even when no unit loses coverage by it. `--force`/`--yes` overrides; a
/// non-interactive session with neither refuses rather than hanging.
/// `cartridge unretire` is the way back out of `retired_permanent` — the
/// operator saying they were wrong about the *medium*; `cartridge
/// mark-erased` is the separate, irreversible statement that the bytes are
/// gone (ADR-0011, corrected 2026-09-14; the command landed with #163 after
/// this branch was written, which is why the tier rewrite below still named
/// mark-erased as the only route back).
pub fn cartridge_retire(
    conn: &Connection,
    config: &Config,
    barcode: &str,
    reason: Option<&str>,
    force: bool,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let retire = match crate::destructive::cartridge::plan_retire(conn, barcode, dry_run)? {
        CartridgeRetirePlan::AlreadyRetired { status } => {
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "barcode": barcode, "status": status, "changed": false,
                }));
            } else {
                println!("cartridge \"{barcode}\" is already retired_permanent; nothing to do");
            }
            return Ok(());
        }
        CartridgeRetirePlan::Retire(retire) => retire,
    };
    let (status, volume_labels) = (&retire.status, &retire.volume_labels);
    let (merged, at_risk) = (&retire.merged, &retire.at_risk);

    if dry_run {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "barcode": barcode,
                "status": status,
                "volumes_to_retire": volume_labels,
                "affected_units": retire_impacts_json(merged),
                "at_risk_units": at_risk,
                "dry_run": true,
            }));
        } else {
            print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let action = &retire.action;

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147). Before
    // consent, and with no `force` in scope to defeat it. Per volume, so
    // the refusal can name the one whose slices have to be copied off.
    if let Err(e) = retire.refuse_tier_three(conn) {
        let reason_text = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(merged),
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason_text,
                }),
                e,
            ));
        } else {
            // Impact analysis only; `main` prints the floor's own text
            // once, on stderr. See `volume_retire`.
            print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
        }
        return Err(e);
    }

    // ADR-0008 TIER 2: consent is asked EVERY time, because retiring a
    // cartridge is an irreversible-by-design declaration about a physical
    // medium even when no unit loses coverage by it. What varies is the
    // facts shown — and, per ADR-0004, the facts are shown at exactly this
    // moment.
    let mut facts: Vec<String> = at_risk
        .iter()
        .map(|name| format!("unit \"{name}\" would have ZERO copies remaining after this"))
        .collect();
    match retire.tier(conn, config)? {
        Tier::Two { below_policy } => facts.extend(below_policy),
        Tier::One => {}
    }
    let now = chrono::Utc::now().naive_utc();
    for impact in merged {
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                facts.push(line);
            }
        }
    }
    for label in volume_labels {
        facts.push(format!(
            "volume \"{label}\" is on this cartridge and will be retired with it"
        ));
    }
    facts.push(format!(
        "cartridge \"{barcode}\" will never be written again; \
         `tapectl cartridge unretire {barcode}` is the way back if this is a mistake"
    ));

    if let Err(e) = crate::cli::consent::confirm(action, &facts, force || assume_yes) {
        let reason_text = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(merged),
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason_text,
                }),
                e,
            ));
        } else {
            // Impact analysis only; see `volume_retire`.
            print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
        }
        return Err(e);
    }

    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that writes the change, as `volume_retire` does
    // (`destructive::cartridge::apply_retire`).
    if let Commit::FloorMoved(e) =
        crate::destructive::cartridge::apply_retire(conn, &retire, reason)?
    {
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "consent": "refused",
                    "reason": e.to_string(),
                }),
                e,
            ));
        }
        return Err(e);
    }

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode,
            "status": "retired_permanent",
            "volumes_retired": volume_labels,
            "affected_units": retire_impacts_json(merged),
            "at_risk_units": at_risk,
            "changed": true,
        }));
    } else {
        print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
        println!("  Cartridge \"{barcode}\" retired permanently.");
        for label in volume_labels {
            println!("  Volume \"{label}\" retired with it.");
        }
        println!("  `tapectl cartridge unretire {barcode}` is the way back if this was a mistake.");
    }
    Ok(())
}

fn print_cartridge_retire_impact(
    barcode: &str,
    status: &str,
    volumes: &[String],
    impacts: &[RetireImpact],
    at_risk: &[String],
) {
    println!("Retiring cartridge \"{barcode}\" permanently");
    println!("  Current status: {status}");
    if volumes.is_empty() {
        println!("  Volumes on it:  none");
    } else {
        println!("  Volumes on it:  {}", volumes.join(", "));
    }
    print_affected_units(
        impacts,
        true,
        "this cartridge holds its LAST eligible copy; retirement is REFUSED",
    );
    if !at_risk.is_empty() {
        println!(
            "\n  WARNING: {} will have ZERO copies after this retirement!",
            crate::render::plural(at_risk.len() as i64, "unit", "units")
        );
    }
}

/// The ADR-0008 Tier-2 consent facts for `cartridge_mark_erased` when the
/// cartridge is not already `pending_erase`.
///
/// Issue #163's merged audit finding: an operator consenting to "mark
/// cartridge X erased" is consenting to "these volumes are recorded as
/// having no bytes" just as much as to the cartridge's own status change,
/// and the facts must say so BY NAME, not just by count -- each line reads
/// true alone (the #91 lesson: `cli::consent::confirm` prints facts as
/// standalone lines).
fn mark_erased_consent_facts(barcode: &str, status: &str, volume_labels: &[String]) -> Vec<String> {
    let mut facts = vec![format!(
        "cartridge \"{barcode}\" is in status \"{status}\", not \"pending_erase\" -- \
         marking it erased skips the normal retire-then-erase lifecycle checkpoint"
    )];
    for label in volume_labels {
        facts.push(format!(
            "volume \"{label}\" is mounted on cartridge \"{barcode}\" and will be recorded \
             as erased -- its bytes declared gone"
        ));
    }
    facts
}

/// The impact analysis `cartridge_mark_erased` prints for a dry run or a
/// Tier-3 refusal -- the `print_cartridge_retire_impact` pattern, adapted to
/// "marking erased" rather than "retiring" (issue #289).
fn print_mark_erased_impact(
    barcode: &str,
    status: &str,
    volumes: &[String],
    impacts: &[RetireImpact],
    at_risk: &[String],
) {
    println!("Marking cartridge \"{barcode}\" erased");
    println!("  Current status: {status}");
    if volumes.is_empty() {
        println!("  Volumes on it:  none");
    } else {
        println!("  Volumes on it:  {}", volumes.join(", "));
    }
    print_affected_units(
        impacts,
        true,
        "this cartridge holds its LAST eligible copy; marking it erased is REFUSED",
    );
    if !at_risk.is_empty() {
        println!(
            "\n  WARNING: {} will have ZERO copies after this!",
            crate::render::plural(at_risk.len() as i64, "unit", "units")
        );
    }
}

/// Mark a cartridge as erased (available for reuse), moving any
/// currently-mounted volume to `erased`.
///
/// **ADR-0008 Tier 3 runs FIRST, unconditionally, before any Tier-2
/// consent** (issue #289 — this command shipped without it, the fourth
/// case of the inversion ADR-0012 named three of). Marking a cartridge
/// erased writes every mounted volume `status='erased'`, which is exactly
/// as capable of taking a unit's last live copy to zero as `volume retire`
/// or `cartridge retire` retiring it — so it goes through the same
/// absolute floor ([`retire_impacts`] → [`refuse_last_eligible_copy`]),
/// per mounted volume, with no `force`/`--yes` parameter able to reach
/// past it, exactly as those two commands enforce it.
///
/// **This floor is a structural no-op on the ORDINARY `pending_erase`
/// lifecycle**, not merely scoped away from it: by the time `mark-erased`
/// runs at the end of retire → erase in the drive → mark-erased, the volume was
/// already moved to `'retired'` by `volume retire` (which ran this same
/// floor itself before that transition). `holds_sealed_bytes` — the
/// predicate [`crate::policy::coverage::versions_at_stake`] joins the
/// subject volume through — excludes `retired`/`missing`/`erased`, so
/// `retire_impacts` returns no `at_stake` rows for it and the floor loop
/// falls straight through without refusing anything. It only ever fires
/// for the shape issue #289 exists to close: a cartridge whose mounted
/// volume is still `sealed` and never went through `volume retire` at all.
///
/// Enforces the physical-reuse lifecycle (ADR-0008 Tier 2): the cartridge
/// should be in `pending_erase` — the state `volume compact-finish` (and
/// the write path generally) leaves it in once its data has actually been
/// superseded and the physical tape is meant to be erased (in the drive) next.
/// Marking a cartridge erased from any OTHER status skips that checkpoint
/// and needs consent (`--force`, the global `--yes`, or an interactive
/// confirmation; a non-interactive session with neither refuses rather
/// than assuming consent — see `cli::consent`). `--dry-run` reports what
/// would happen and changes nothing.
///
/// Note: `cartridges.status` has no `'erased'` value in its CHECK
/// constraint (`available|in_use|pending_erase|retired_permanent` since
/// migration 012 — ADR-0011 took `offsite` out, because a cartridge's
/// place is a location) — only `volumes.status` does. So this command's
/// own namesake mutation is the cartridge moving to `'available'` (freed
/// for reuse); it is the volume(s) that were mounted on it that move to
/// `'erased'`.
///
/// `cartridge unretire` — not this command — is the way out of
/// `retired_permanent` (ADR-0011, corrected 2026-09-14): the operator
/// saying they were wrong about the medium being unfit. The lifecycle
/// diagram in that correction draws NO edge from `retired_permanent`
/// through `mark-erased` at all, so this command REFUSES a
/// `retired_permanent` cartridge outright, before the consent branch
/// below and with no `force`/`--yes` parameter reaching it — structurally
/// like `binding::refuse_retired` on the write path (issue #207). Writing
/// `status = 'available'` here, even under consent, would silently reverse
/// the operator's "never write this medium again" declaration; no amount
/// of consent makes a medium declared permanently unfit fit again.
///
/// Issue #163 audit finding: the ADR-0008 Tier-2 consent facts named only
/// the cartridge's status, never the volumes about to be recorded erased —
/// an operator consenting to "the bytes are gone" could not read which
/// tapes that was about. [`mark_erased_consent_facts`] fixes that, split
/// out so the exact wording is assertable without stdout capture (the
/// `destructive::retire_refusal_json` pattern).
pub fn cartridge_mark_erased(
    conn: &Connection,
    barcode: &str,
    force: bool,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let erase = crate::destructive::cartridge::plan_mark_erased(conn, barcode, dry_run)?;
    let (status, volume_labels) = (&erase.status, &erase.volume_labels);
    let (merged, at_risk) = (&erase.merged, &erase.at_risk);

    if dry_run {
        if json_output {
            let mut obj = serde_json::json!({
                "barcode": barcode,
                "status": status,
                "volumes_to_erase": volume_labels,
                "affected_units": retire_impacts_json(merged),
                "at_risk_units": at_risk,
            });
            obj["dry_run"] = serde_json::json!(true);
            crate::render::print_json(&obj);
        } else {
            println!("would mark cartridge \"{barcode}\" erased (currently: {status})");
            for label in volume_labels {
                println!("  would move volume \"{label}\" to \"erased\"");
            }
            print_mark_erased_impact(barcode, status, volume_labels, merged, at_risk);
            println!("DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let action = &erase.action;

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147; a FOURTH
    // caller found later, issue #289 -- #147's own sweep named only `volume
    // retire`, `cartridge retire` and `volume compact-finish`). Before ANY
    // Tier-2 consent, unconditionally -- for every mounted volume, on every
    // path, not only the non-`pending_erase` branch below -- and with no
    // `force`/`assume_yes` in scope to defeat it (see
    // `refuse_last_eligible_copy`'s doc comment).
    //
    // On the ORDINARY lifecycle this is a structural no-op: `volume retire`
    // already ran this same floor and, on success, left the volume
    // `'retired'`; `holds_sealed_bytes` (which `versions_at_stake` joins the
    // subject volume through) excludes `retired`/`missing`/`erased`, so
    // `retire_impacts` returns no `at_stake` rows for an already-retired
    // volume and this loop falls straight through. It only ever fires for
    // the shape this issue exists to close: a cartridge whose mounted
    // volume is still `sealed` (never went through `volume retire`) and
    // `mark-erased` is asked to erase it directly, `--force`/`--yes` and
    // all.
    if let Err(e) = erase.refuse_tier_three(conn) {
        let reason = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(merged),
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason,
                }),
                e,
            ));
        } else {
            // Impact analysis only; `main` prints the floor's own text
            // once, on stderr. See `cartridge_retire`.
            print_mark_erased_impact(barcode, status, volume_labels, merged, at_risk);
        }
        return Err(e);
    }

    // ADR-0008 Tier 2: the normal path (cartridge already pending_erase)
    // needs no consent at all -- it's the expected end of the retire ->
    // erase -> mark-erased lifecycle. Any OTHER status is a
    // precondition violation and needs an explicit override.
    if let Tier::Two { .. } = erase.tier() {
        let facts = mark_erased_consent_facts(barcode, status, volume_labels);
        if let Err(e) = crate::cli::consent::confirm(action, &facts, force || assume_yes) {
            let reason = e.to_string();
            if json_output {
                return Err(TapectlError::with_json(
                    serde_json::json!({
                        "barcode": barcode, "status": status,
                        "consent": "refused", "reason": reason,
                    }),
                    e,
                ));
            }
            return Err(e);
        }
    }

    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that records the erase, as `volume_retire` does
    // (`destructive::cartridge::apply_mark_erased`).
    if let Commit::FloorMoved(e) = crate::destructive::cartridge::apply_mark_erased(conn, &erase)? {
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode, "status": status,
                    "consent": "refused", "reason": e.to_string(),
                }),
                e,
            ));
        }
        return Err(e);
    }

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode, "status": "available", "volumes_erased": volume_labels,
        }));
    } else {
        println!("cartridge \"{barcode}\" marked as erased (available for reuse)");
        for label in volume_labels {
            println!("  volume \"{label}\" marked erased");
        }
    }
    Ok(())
}

/// Reverse a `cartridge retire` (issue #163 / ADR-0012's consequences
/// bullet).
///
/// Tier 1 under ADR-0008: a correction of a claim about the *medium*, not
/// a destructive act — no prompt, no `--force`, no `--yes`. Refuses when
/// the cartridge is not `retired_permanent`, naming its actual status.
///
/// The prior status of the cartridge, and of each volume retired with it,
/// is recovered from the `events` audit trail rather than a new column:
/// `cartridge_retire` already logs each change (`action = "retired"`,
/// `field = "status"`, `old_value` = the status just before), so the most
/// recent such event per entity IS the fact this command needs.
/// `ORDER BY id DESC` — not `timestamp`, which is only second-resolution —
/// makes "most recent" exact even when two events land in the same
/// second. Read per entity, independently: a volume that was already
/// `retired` (via `volume retire`) before the cartridge retirement has its
/// own `retired -> retired` event and is correctly restored to `retired`,
/// not resurrected into something it never was.
///
/// If an entity's own retirement event is missing (a catalog rebuilt from
/// tape mints no `events` history), that entity's status is NOT guessed:
/// the cartridge falls back to `available` — its ordinary pre-retirement
/// state — and a volume with no recoverable event is left exactly as it
/// is, `retired`. Both cases are named in the output; an honest partial
/// restore beats a guessed one.
///
/// `cartridge mark-erased` is untouched by this command and remains the
/// separate, irreversible statement that the bytes are gone (ADR-0011,
/// corrected 2026-09-14).
///
/// Issue #250: migration 017 retired `'quarantined'` from `volumes.status`'s
/// CHECK, not merely deprecated it, but this command's recovery of
/// `events.old_value` predates that migration and can legally hold exactly
/// that value (`cartridge_retire`'s own logging loop records `old_value =
/// prior` for every mounted volume with no filter, and a quarantined volume
/// on a cartridge being retired is a deliberately permitted path). Writing
/// it straight back trips the new CHECK -- the identical defect 017's own
/// header describes fixing in its migrating subquery.
/// `destructive::cartridge::plan_volume_unretire` checks the SAME legal set 017's CHECK enforces before ever writing to
/// `status` -- in Rust rather than a SQL filter on the primary query, so a
/// legacy `'quarantined'` value can be told apart from a missing event and
/// from an unrecognized one, rather than all three collapsing into "no
/// legal value found" -- so that failure is unreachable by construction,
/// and maps a recovered `'quarantined'` onto 017's own translation instead
/// of dropping it: `observed_condition = 'quarantined'` (the column that
/// now owns the fact) plus `status` recovered from the events row that
/// recorded the transition INTO quarantine (that lookup IS a SQL-filtered
/// subquery, 017-style, since it only ever needs the legal/illegal
/// distinction), or -- when no such row exists -- 017's own documented
/// fallback, `'initialized'`.
pub fn cartridge_unretire(conn: &Connection, barcode: &str, globals: Globals) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let unretire = crate::destructive::cartridge::plan_unretire(conn, barcode, dry_run)?;
    let (status, restored_cartridge_status, cartridge_event_found) = (
        &unretire.status,
        &unretire.restored_cartridge_status,
        unretire.cartridge_event_found,
    );
    let (volumes_restored, volumes_not_restored, volumes_quarantine_recovered) = (
        &unretire.volumes_restored,
        &unretire.volumes_not_restored,
        &unretire.volumes_quarantine_recovered,
    );

    if dry_run {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "barcode": barcode,
                "status": status,
                "restored_status": restored_cartridge_status,
                "cartridge_event_found": cartridge_event_found,
                "volumes_restored": volumes_restored,
                "volumes_not_restored": volumes_not_restored,
                "volumes_quarantine_recovered": volumes_quarantine_recovered,
                "dry_run": true,
            }));
        } else {
            println!("cartridge \"{barcode}\" would be unretired");
            println!("  status: retired_permanent -> {restored_cartridge_status}");
            if !cartridge_event_found {
                println!(
                    "  (no retirement event found -- falling back to \"available\" rather \
                     than a guessed status)"
                );
            }
            for (label, prior) in volumes_restored {
                if volumes_quarantine_recovered.contains(label) {
                    println!(
                        "  volume \"{label}\" would be restored to \"{prior}\"; its \
                         quarantine survived only in the retirement event (migration 017 \
                         predates it) and would be recovered as observed_condition = quarantined"
                    );
                } else {
                    println!("  volume \"{label}\" would be restored to \"{prior}\"");
                }
            }
            for label in volumes_not_restored {
                println!(
                    "  volume \"{label}\" would be LEFT AS \"retired\" -- no retirement \
                     event found to recover its prior status"
                );
            }
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    crate::destructive::cartridge::apply_unretire(conn, &unretire)?;

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode,
            "status": restored_cartridge_status,
            "cartridge_event_found": cartridge_event_found,
            "volumes_restored": volumes_restored,
            "volumes_not_restored": volumes_not_restored,
            "volumes_quarantine_recovered": volumes_quarantine_recovered,
            "changed": true,
        }));
    } else {
        println!(
            "cartridge \"{barcode}\" unretired: retired_permanent -> {restored_cartridge_status}"
        );
        if !cartridge_event_found {
            println!(
                "  no retirement event found for this cartridge -- restored to \"available\" \
                 rather than a guessed status"
            );
        }
        for (label, prior) in volumes_restored {
            if volumes_quarantine_recovered.contains(label) {
                println!(
                    "  volume \"{label}\" restored to \"{prior}\"; its quarantine survived \
                     only in the retirement event (migration 017 predates it) and is now \
                     recorded as observed_condition = quarantined"
                );
            } else {
                println!("  volume \"{label}\" restored to \"{prior}\"");
            }
        }
        for label in volumes_not_restored {
            println!(
                "  volume \"{label}\" left as \"retired\" -- no retirement event found to \
                 recover its prior status"
            );
        }
    }
    Ok(())
}

/// Export encrypted slices to a directory.
pub fn export_unit(
    conn: &Connection,
    unit_name: &str,
    dest_dir: &str,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // Select a SINGLE stage_set — the latest staged one for this unit — so the
    // export never interleaves slices from two stagings (H11). Two stage sets
    // staged simultaneously (a re-stage, or two versions) would otherwise land
    // duplicate slice numbers in one directory and an heir following
    // RECOVERY.md would get an ambiguous, unrestorable set.
    let (stage_set_id, snapshot_version, compression): (i64, i64, Option<String>) = conn
        .query_row(
            "SELECT ss.id, s.version, ss.compression
             FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             WHERE s.unit_id = ?1 AND ss.status = 'staged'
             ORDER BY ss.created_at DESC, ss.id DESC
             LIMIT 1",
            params![unit.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| {
            TapectlError::Other(format!(
                "no staged slices for unit \"{unit_name}\" — run `tapectl stage create` first"
            ))
        })?;

    let mut stmt = conn.prepare(
        "SELECT sl.staging_path, sl.slice_number, sl.encrypted_bytes, sl.sha256_encrypted
         FROM stage_slices sl
         WHERE sl.stage_set_id = ?1 AND sl.staging_path IS NOT NULL
         ORDER BY sl.slice_number",
    )?;
    let slices: Vec<(String, i64, i64, String)> = stmt
        .query_map(params![stage_set_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if slices.is_empty() {
        return Err(TapectlError::Other(format!(
            "no staged slices for unit \"{unit_name}\" — run `tapectl stage create` first"
        )));
    }

    // Issue #247: checked after both refusals above (so a dry run still
    // refuses a unit with nothing staged, the same shape `location add`'s
    // duplicate-name check keeps ahead of its own dry branch) but before
    // `fs::create_dir_all` — the first side effect. No half-written export:
    // not even an empty destination directory.
    if dry_run {
        let total: i64 = slices.iter().map(|(_, _, size, _)| size).sum();
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "unit": unit_name, "slices": slices.len(), "total_bytes": total,
                "destination": dest_dir, "dry_run": true,
            }));
        } else {
            println!(
                "would export {} ({}) from \"{unit_name}\" to {dest_dir} (DRY RUN — \
                 no changes made)",
                crate::render::plural(slices.len() as i64, "slice", "slices"),
                crate::util::format_bytes_binary(total),
            );
        }
        return Ok(());
    }

    fs::create_dir_all(dest_dir)?;
    let mut total = 0i64;
    let mut manifest_entries = Vec::new();

    for (src, num, size, sha256) in &slices {
        let src_path = Path::new(src);
        let file_name = src_path
            .file_name()
            .unwrap_or(std::ffi::OsStr::new("slice.tar.age"))
            .to_string_lossy()
            .to_string();
        let dest_file = Path::new(dest_dir).join(&file_name);
        fs::copy(src_path, &dest_file)?;
        total += size;
        manifest_entries.push((*num, file_name, *size, sha256.clone()));
        info!(slice = num, dest = %dest_file.display(), "exported");
    }

    // Write MANIFEST.toml
    let mut manifest = format!(
        "# tapectl unit export manifest\n\
         # Generated by tapectl — do not edit\n\n\
         [export]\n\
         unit = \"{unit_name}\"\n\
         snapshot_version = {snapshot_version}\n\
         stage_set_id = {stage_set_id}\n\
         total_slices = {}\n\
         total_bytes = {total}\n\
         exported_at = \"{}\"\n\n\
         [[slices]]\n",
        slices.len(),
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
    );
    // Overwrite the last [[slices]] header — build all entries
    manifest.truncate(manifest.len() - "[[slices]]\n".len());
    for (num, filename, size, sha256) in &manifest_entries {
        manifest.push_str(&format!(
            "[[slices]]\n\
             number = {num}\n\
             file = \"{filename}\"\n\
             encrypted_bytes = {size}\n\
             sha256_encrypted = \"{sha256}\"\n\n",
        ));
    }
    fs::write(Path::new(dest_dir).join("MANIFEST.toml"), &manifest)?;

    // SHA256SUMS in the exact format `sha256sum -c` expects — "<hash>  <file>",
    // two spaces. The old awk-in-RECOVERY.md recipe emitted three spaces, which
    // sha256sum rejects, so the documented verification step always failed.
    let mut sums = String::new();
    for (_num, filename, _size, sha256) in &manifest_entries {
        sums.push_str(&format!("{sha256}  {filename}\n"));
    }
    fs::write(Path::new(dest_dir).join("SHA256SUMS"), &sums)?;

    // Archive base = the common `base.N.tar.age` prefix of the exported
    // slices (strip the `.N.tar.age` suffix), so RECOVERY.md can name the
    // exact files instead of a placeholder.
    let archive_base = manifest_entries
        .first()
        .map(|(_, f, _, _)| {
            let stem = f.strip_suffix(crate::staging::SLICE_SUFFIX).unwrap_or(f);
            stem.rsplit_once('.')
                .map(|(b, _)| b)
                .unwrap_or(stem)
                .to_string()
        })
        .unwrap_or_else(|| "archive".to_string());
    let last_slice = manifest_entries.len();

    // Each slice is compressed alone, after the cut and before it is
    // encrypted (ADR-0012 item 284), so it is decrypted, then decompressed
    // by itself; the slices joined in order are the tar stream.
    let (decompressor_need, decrypt_pipe) = match compression.as_deref() {
        Some(alg @ ("gzip" | "xz" | "zstd")) => {
            let tool = match alg {
                "gzip" => "gzip",
                "xz" => "xz",
                _ => "zstd",
            };
            (
                format!("- `{tool}` (each slice was compressed alone with {alg})\n"),
                format!(" | {tool} -dc"),
            )
        }
        _ => (String::new(), String::new()),
    };

    // Write RECOVERY.md
    let recovery = format!(
        "# Recovery Instructions\n\n\
         ## Unit: {unit_name}\n\
         ## Snapshot version: {snapshot_version}\n\n\
         ### Prerequisites\n\n\
         - `age` CLI (https://github.com/FiloSottile/age)\n\
         - `tar` (GNU tar)\n\
         {decompressor_need}\
         - The age secret key used to encrypt this data\n\n\
         ### Steps\n\n\
         1. Verify the encrypted slices against their checksums:\n\
         ```bash\n\
         sha256sum -c SHA256SUMS\n\
         ```\n\n\
         2. Decrypt each slice (the slices share the base name `{archive_base}`):\n\
         ```bash\n\
         for f in *.tar.age; do\n\
           age -d -i YOUR_KEY.age.key \"$f\"{decrypt_pipe} > \"${{f%.age}}\"\n\
         done\n\
         ```\n\n\
         3. Join the slices in order and extract the tar stream:\n\
         ```bash\n\
         for n in $(seq 1 {last_slice}); do cat \"{archive_base}.$n.tar\"; done \\\n\
           | tar -x -f - -C /destination/path\n\
         ```\n",
    );
    fs::write(Path::new(dest_dir).join("RECOVERY.md"), &recovery)?;

    if json_output {
        crate::render::print_json(
            &serde_json::json!({"unit": unit_name, "slices": slices.len(), "total_bytes": total, "destination": dest_dir}),
        );
    } else {
        println!(
            "exported {} ({}) to {}",
            crate::render::plural(slices.len() as i64, "slice", "slices"),
            crate::util::format_bytes_binary(total),
            dest_dir,
        );
    }
    Ok(())
}

// ── Commands moved out of `main.rs` (issue #112) ──
//
// The crate is a dual lib+bin target with `main.rs` as a thin wrapper for a
// reason: integration tests import `tapectl::` and CANNOT reach anything
// defined in the binary. Logic inlined in `main.rs` was therefore logic no
// integration test could exercise. These two were the last such command
// bodies alongside `db` and `config`.

/// `tapectl volume import`: register a pre-existing volume in the database.
///
/// `device` selects WHICH configured drive the imported volume belongs to
/// (issue #151). Before it existed this resolved with `None` and errored
/// outright on a multi-drive config — the command had a `backend_name`
/// column to fill and nothing to fill it from. Resolution is LENIENT
/// (`config::resolve_device`, ADR-0010) rather than strict, because this
/// command writes one catalog row and never opens the device: a path no
/// backend claims, or no backend at all, falls back to the backend TYPE
/// string so the row stays self-consistent, exactly as before.
///
/// `generation` is validated exactly as `cartridge register --generation`
/// is (`media::parse_generation_or_error`) and the row's `media_type` stores
/// the CANONICAL spelling, never the operator's raw one — ADR-0010 promises
/// every `volumes.media_type` row "always hold[s] a generation string
/// tapectl can parse", and this was the one writer that broke it (issue
/// #169; there is no more unvalidated default). `capacity`, when omitted,
/// follows ADR-0010 decision 3's plain form for a fresh row with no drive
/// override and no cartridge row yet bound: the generation table's native
/// capacity.
#[allow(clippy::too_many_arguments)]
pub fn volume_import(
    conn: &Connection,
    config: &Config,
    label: &str,
    generation: &str,
    capacity: Option<&str>,
    device: Option<&str>,
    notes: Option<&str>,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let parsed = crate::media::parse_generation_or_error(generation)?;
    let canonical_generation = parsed.as_str();
    let (cap_bytes, capacity_display) = match capacity {
        Some(c) => (crate::media::parse_capacity_to_bytes(c)?, c.to_string()),
        None => {
            let bytes = parsed.native_capacity_bytes();
            (
                bytes as i64,
                format!("{bytes} bytes, the {canonical_generation} default"),
            )
        }
    };
    // The row's drive name: the configured drive this device names, else
    // the type string, so the row remains self-consistent. Every drive is
    // LTO (1.9.0 dropped the `--backend` type flag; ADR-0012 item 209).
    let backend = "lto";
    let backend_name = crate::config::resolve_device(config, device)
        .ok()
        .and_then(|(_, b)| b)
        .map(|b| b.name.clone())
        .unwrap_or_else(|| backend.to_string());
    // Issue #247: `volumes.label` is UNIQUE, and pre-existing behaviour let
    // that surface as a raw `UNIQUE constraint failed` from the INSERT below
    // — checked explicitly here, ahead of BOTH paths (same discipline
    // `location add`'s duplicate-name check documents: "done for both the
    // dry run and the real path... so a dropped `--dry-run` behaves
    // identically"), so a dry run cannot claim a label would import when the
    // real run would refuse it.
    let taken: Option<i64> = queries::volume_id(conn, label)?;
    if taken.is_some() {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\" already exists; choose a different label"
        )));
    }
    if dry_run {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "label": label, "generation": canonical_generation,
                "capacity_bytes": cap_bytes, "dry_run": true,
            }));
        } else {
            println!(
                "would import volume \"{label}\" ({canonical_generation}, {capacity_display}) \
                 (DRY RUN — no changes made)"
            );
        }
        return Ok(());
    }
    // A-4 (#613): the row and its audit row in one transaction.
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
        rusqlite::params![
            label,
            backend,
            backend_name,
            canonical_generation,
            cap_bytes,
            notes
        ],
    )?;
    let vol_id = tx.last_insert_rowid();
    crate::db::events::log_created(&tx, "volume", vol_id, label, None)?;
    tx.commit()?;
    if json_output {
        crate::render::print_json(
            &serde_json::json!({"id": vol_id, "label": label, "status": "imported"}),
        );
    } else {
        println!(
            "volume \"{label}\" imported (id={vol_id}, {canonical_generation}, {capacity_display})"
        );
    }
    Ok(())
}
/// What `quick-archive` says when its `--volume` label does not exist.
///
/// Pure, and separate from the check, for the same reason
/// `config::no_lto_backend_error` is (#124b): the bare
/// `error: volume not found: VOL-Q` said nothing about the contract or the
/// fix, and cost a real debugging detour — the lifecycle suite's quick-archive
/// scenario had no `volume init` at all, and #128 recorded the resulting
/// failure as a single-cartridge media limitation rather than a missing setup
/// step.
/// The labels this archive already has, newest first, for the missing-volume
/// error to name.
///
/// The error used to end "`tapectl volume list` shows the labels you already
/// have". There is no `volume list` subcommand (issue #190) — and there is no
/// other command that lists volume labels either: `report capacity` and
/// the catalog summary give counts, `catalog locate` answers a different question,
/// and `report copies` lists only volumes that already carry a unit, so it
/// cannot show the initialized-but-unwritten volume this error is about. So the
/// error answers the question itself instead of naming a command.
fn known_volume_labels(conn: &Connection) -> Vec<String> {
    let mut stmt = match conn.prepare(
        "SELECT label FROM volumes ORDER BY COALESCE(first_write, created_at) DESC, id DESC",
    ) {
        Ok(s) => s,
        // Listing existing labels is a courtesy on an error path; failing to
        // gather them must never replace the real error with a database one.
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    rows.filter_map(|r| r.ok()).collect()
}

fn missing_volume_error(volume: &str, device: &str, known: &[String]) -> TapectlError {
    // At most ten, so an archive with hundreds of tapes does not bury the
    // instruction above it; the count tells the operator there are more.
    const SHOWN: usize = 10;
    let have = if known.is_empty() {
        "This archive has no volumes yet — the command above creates its first.".to_string()
    } else {
        let listed = known
            .iter()
            .take(SHOWN)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if known.len() > SHOWN {
            format!(
                "Volumes you already have ({} total, most recent first): {listed}, …",
                known.len()
            )
        } else {
            format!("Volumes you already have: {listed}")
        }
    };
    TapectlError::Other(format!(
        "volume \"{volume}\" does not exist\n\n\
         quick-archive writes to a volume that is already initialized — it does \
         not create one.\n\
         Initialize it first, then re-run this command:\n\n    \
         tapectl volume init {volume} --device {device}\n\n\
         {have}"
    ))
}

/// Does a volume with this label exist? Separated from `quick_archive` so the
/// pre-flight can be tested without a tape device or a staging pipeline.
fn volume_exists(conn: &Connection, label: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM volumes WHERE label = ?1",
        rusqlite::params![label],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

/// quick-archive's own write flags, `--prewrite-hash` and `--full-confirm`,
/// named by field rather than passed as loose `bool`s beside the globals
/// (review finding A14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuickArchiveOptions {
    /// `--prewrite-hash`; see `volume write --prewrite-hash`.
    pub prewrite_hash: bool,
    /// `--full-confirm`; see `volume write --full-confirm`.
    pub full_confirm: bool,
}

/// `tapectl quick-archive`: unit init -> snapshot -> stage -> write.
#[allow(clippy::too_many_arguments)]
pub fn quick_archive(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    path: &str,
    tenant: &str,
    volume: &str,
    tag: &[String],
    device: Option<&str>,
    options: QuickArchiveOptions,
    globals: Globals,
) -> Result<()> {
    let QuickArchiveOptions {
        prewrite_hash,
        full_confirm,
    } = options;
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    // Issue #247: quick-archive is unit init -> snapshot -> stage -> `volume
    // write`. A real preview would have to stage the unit for real and
    // re-derive the write-session layout to know what would land on tape —
    // most of the work with none of the safety, the identical reasoning
    // `volume write`'s own refusal gives (`cli::volume::run`). Checked as
    // the FIRST statement, above `write_device`, so the refusal can never
    // itself resolve a backend or open the drive — the exact ordering
    // `catalog rebuild`'s refusal uses ahead of `resolve_device`.
    if dry_run {
        return Err(crate::cli::refuse_dry_run(
            "quick-archive",
            "it ends in `volume write`, and a real preview would have to stage the unit for \
             real and re-derive the write-session layout to know what would be written. \
             Stage it yourself (`unit init`, `snapshot create`, `stage create`) and run \
             `volume plan` for an estimate with no drive required.",
        ));
    }
    // quick-archive ends in `volume write`, so `--device` resolves STRICTLY
    // (ADR-0010, "Backends resolve by device"): the drive must be a
    // configured backend, because the write path needs its usable-capacity
    // factor, ENOSPC buffer and sg node.
    let device = &crate::cli::write_device(config, device)?;

    // Step 0: the volume must already exist.
    //
    // Without this, the label is not looked up until deep inside
    // `volume_write` — by which time steps 1-3 have created a unit, taken a
    // snapshot and staged an encrypted slice set. The operator saw three
    // success lines followed by a bare "volume not found", with staged data
    // left behind to clean up (#132). Checking first costs one query and makes
    // the failure free.
    //
    // quick-archive deliberately does NOT initialize the volume itself. That
    // keeps `volume init`'s device/blank-cartridge checks and ADR-0003's
    // refusal to touch a sealed tape in one place. Whether "quick" ought to
    // imply auto-init is a separate question, left open on #132.
    if !volume_exists(conn, volume)? {
        return Err(missing_volume_error(
            volume,
            device,
            &known_volume_labels(conn),
        ));
    }

    // Step 1: init unit — under the operator's config, so `[defaults]
    // checksum_mode` applies as it does for `unit init` (issue #347).
    // `init_unit` resolves against built-in defaults instead.
    let unit_id = crate::unit::init_unit_with_config(conn, config, path, tenant, None, tag, None)?;
    let unit_name: String = conn.query_row(
        "SELECT name FROM units WHERE id = ?1",
        rusqlite::params![unit_id],
        |row| row.get(0),
    )?;
    println!("unit \"{unit_name}\" initialized");
    // Step 2: snapshot
    let snap_id = crate::staging::snapshot_create(conn, &unit_name, config)?;
    println!("snapshot created (id={snap_id})");
    // Step 3: stage
    let ss_id = crate::staging::stage_create(conn, paths, config, snap_id, assume_yes)?;
    println!("staged (stage_set={ss_id})");
    // Step 4: write
    // force=false: quick-archive writes to a caller-provided volume
    // label with no override surface of its own (issue #27 scopes
    // --force to `volume init`/`volume write` only).
    crate::volume::write::volume_write(
        conn,
        paths,
        config,
        crate::volume::write::WriteRequest::new(
            volume,
            crate::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash,
                full_confirm,
                assume_yes,
            },
        ),
        crate::volume::write::WriteDrive::device(device, 512 * 1024),
    )?;
    if json_output {
        crate::render::print_json(
            &serde_json::json!({"unit": unit_name, "volume": volume, "status": "completed"}),
        );
    } else {
        println!("quick-archive complete: \"{unit_name}\" written to \"{volume}\"");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli::snapshot::command_tests::{
        audit_row_with_its_change, delete_dry_run, insert_volume, insert_write,
        setup_deletable_snapshot, snapshot_rows,
    };
    use crate::cli::snapshot::snapshot_delete;
    use crate::cli::unit::command_tests::status_of_unit;
    use crate::cli::unit::unit_mark_tape_only;
    use crate::db::events;

    /// Issue #503: the hint `volume retire` prints for a freed cartridge names
    /// `cartridge erase` first and `mark-erased` as the fallback, and every
    /// command it names parses as written.
    #[test]
    fn the_freed_cartridge_hint_names_cartridge_erase_and_commands_that_parse() {
        use clap::Parser;
        let hint = freed_cartridge_hint("EW7VWMVKF6");
        let named: Vec<&str> = hint
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|quoted| quoted.starts_with("tapectl "))
            .collect();
        assert_eq!(
            named,
            [
                "tapectl cartridge erase",
                "tapectl cartridge mark-erased EW7VWMVKF6"
            ],
            "{hint}"
        );
        assert!(
            hint.find("cartridge erase") < hint.find("mark-erased"),
            "{hint}"
        );
        for line in named {
            crate::cli::Cli::try_parse_from(line.split(' '))
                .unwrap_or_else(|e| panic!("`{line}` does not parse: {e}"));
        }
    }

    /// quick-archive's world: tenants `op` and `alice`, an escrow
    /// recipient, a staging directory, an LTO backend whose device path does
    /// not exist, a `sealed` volume `VOL-Q`, and a source directory
    /// `photos` with one file. The volume is `sealed`, so `volume write`
    /// refuses it as not a write target before it resolves anything on a
    /// drive (ADR-0012) — the unit, snapshot and stage set all exist by
    /// then, and no device is touched. Returns (tempdir guard, paths, conn,
    /// config, source path, device).
    fn quick_archive_fixture() -> (
        tempfile::TempDir,
        TapectlPaths,
        Connection,
        Config,
        std::path::PathBuf,
        String,
    ) {
        let tmp = tempfile::Builder::new().prefix("qa").tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('escrow-holder', 0, 'active')",
            [],
        )
        .unwrap();
        let holder = conn.last_insert_rowid();
        let kp = crate::crypto::keys::generate_keypair();
        queries::insert_escrow_key(
            &conn,
            holder,
            "test-escrow",
            &kp.fingerprint,
            &kp.public_key,
            None,
        )
        .unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let device = tmp
            .path()
            .join("no-such-tape")
            .to_string_lossy()
            .into_owned();
        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config.backends.lto = vec![crate::config::LtoBackendConfig {
            name: "lto0".to_string(),
            device_tape: device.clone(),
            device_sg: "/dev/null".to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: 0.92,
            enospc_buffer: "50M".to_string(),
            post_warning_bytes: None,
        }];
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('VOL-Q', 'lto', 'lto0', 'LTO-6', 1, 'sealed')",
            [],
        )
        .unwrap();

        let src = tmp.path().join("photos");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"quick archive content").unwrap();
        (tmp, paths, conn, config, src, device)
    }

    /// Issue #347 (via #359's unit worker): quick-archive's unit is created
    /// under the operator's `[defaults] checksum_mode`, like `unit init`'s.
    /// It called `unit::init_unit`, which resolves against built-in
    /// defaults, so the unit came out `mtime_size` whatever the config said.
    #[test]
    fn quick_archive_creates_its_unit_under_the_configured_checksum_mode() {
        let (_tmp, paths, conn, mut config, src, device) = quick_archive_fixture();
        config.defaults.checksum_mode = "sha256".to_string();

        let err = quick_archive(
            &conn,
            &paths,
            &config,
            src.to_str().unwrap(),
            "alice",
            "VOL-Q",
            &[],
            Some(&device),
            QuickArchiveOptions::default(),
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect_err("a sealed volume is not a write target");
        assert!(
            matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
            "stopped at the write-target refusal, after the unit was made: {err}"
        );
        let mode: String = conn
            .query_row("SELECT checksum_mode FROM units", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "sha256", "[defaults] checksum_mode must apply");
    }

    /// Issue #354 (b): quick-archive carries the global `--yes` to
    /// `stage_create`'s question about a staging directory that may be too
    /// small. With compression on and 1 KiB "free", the question comes
    /// before the source is read: without `--yes` a non-interactive run is
    /// refused there (`cfg(test)` makes stdin a non-terminal); with it the
    /// unit is staged and the run stops only at the sealed volume.
    #[test]
    fn quick_archive_carries_yes_to_the_staging_space_question() {
        for assume_yes in [false, true] {
            let (_tmp, paths, conn, mut config, src, device) = quick_archive_fixture();
            config.defaults.compression = "gzip".to_string();
            let _free = crate::staging::FreeSpaceOverride::set(1024);

            let err = quick_archive(
                &conn,
                &paths,
                &config,
                src.to_str().unwrap(),
                "alice",
                "VOL-Q",
                &[],
                Some(&device),
                QuickArchiveOptions::default(),
                Globals {
                    yes: assume_yes,
                    ..Globals::default()
                },
            )
            .expect_err("either refused at staging or at the sealed volume");
            let staged: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if assume_yes {
                assert!(
                    matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
                    "--yes answered the staging question, so the run reached the write: {err}"
                );
                assert_eq!(staged, 1, "the unit was staged");
            } else {
                let msg = err.to_string();
                assert!(
                    msg.contains("refused: non-interactive session")
                        && msg.contains("re-run with --yes")
                        && msg.contains("may be too small for unit"),
                    "the staging-space consent refusal: {msg}"
                );
                assert_eq!(staged, 0, "nothing staged");
            }
        }
    }

    /// #132: quick-archive's `--volume` must already exist, and the failure
    /// has to say so. The old message was a bare "volume not found", raised
    /// deep inside `volume_write` — after a unit, a snapshot and a staged
    /// slice set had already been created and left behind.
    #[test]
    fn a_missing_quick_archive_volume_names_the_command_that_creates_it() {
        let conn = crate::db::open_memory().unwrap();
        assert!(!volume_exists(&conn, "VOL-Q").unwrap());

        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('VOL-Q', 'lto', 'lto', 'LTO-6', 1, 'initialized')",
            [],
        )
        .unwrap();
        assert!(volume_exists(&conn, "VOL-Q").unwrap());

        let msg =
            missing_volume_error("VOL-Q", "/dev/nst3", &known_volume_labels(&conn)).to_string();
        assert!(msg.contains("does not exist"), "{msg}");
        assert!(
            msg.contains("tapectl volume init VOL-Q --device /dev/nst3"),
            "the error must name the exact command, with the device the \
             operator actually passed:\n{msg}"
        );
        assert!(
            msg.contains("does not create one"),
            "the contract must be stated, not implied:\n{msg}"
        );
        // Issue #190: the error used to end by naming `tapectl volume list`,
        // which does not exist. Nothing lists volume labels, so the error
        // lists them itself.
        assert!(
            !msg.contains("volume list"),
            "must not name a subcommand that does not exist:\n{msg}"
        );
        assert!(
            msg.contains("VOL-Q") && msg.contains("Volumes you already have"),
            "the error must NAME the labels the archive has:\n{msg}"
        );
    }

    #[test]
    fn a_missing_volume_on_an_empty_archive_says_so_rather_than_listing_nothing() {
        let conn = crate::db::open_memory().unwrap();
        let msg =
            missing_volume_error("VOL-Q", "/dev/nst3", &known_volume_labels(&conn)).to_string();
        assert!(
            msg.contains("no volumes yet"),
            "an empty archive must say so, not print an empty list:\n{msg}"
        );
        assert!(!msg.contains("Volumes you already have"), "{msg}");
    }

    pub(crate) fn insert_file(
        conn: &Connection,
        snapshot_id: i64,
        path: &str,
        size: i64,
        sha256: &str,
    ) {
        crate::db::files::fixture::insert(conn, snapshot_id, path, size, "regular", Some(sha256));
    }

    pub(crate) fn unit_status(conn: &Connection) -> String {
        conn.query_row("SELECT status FROM units WHERE name = 'unit1'", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    /// Issue #38/H12: `volume_retire`'s ADR-0008 Tier-2 consent gate.
    ///
    /// None of these tests call `volume_retire` with `assume_yes: false`
    /// in a scenario that would actually reach `cli::consent::confirm` --
    /// doing so would read the REAL `std::io::stdin().is_terminal()`, and
    /// on a dev box running `cargo test` attached to an actual terminal
    /// that could attempt a real prompt and hang the suite (the exact
    /// issue #33 class of bug consent.rs's own tests exist to rule out).
    /// So every test here is constructed so the gate either isn't reached
    /// at all (no at-risk units) or is bypassed via `assume_yes`/`--force`
    /// (which short-circuit before any stdin interaction). The "refuses
    /// without consent" behavior itself is proven exhaustively, with
    /// dependency-injected stdin, in `cli::consent`'s own test module.
    /// Issue #151: `import` had a `backend_name` column to fill and no way
    /// for the operator to say which drive the volume came off, so it
    /// resolved with `None` — fine with one drive, an outright error with
    /// two, and silently "whichever was first" in spirit.
    mod import_device {
        use super::*;
        use crate::config::{Config, LtoBackendConfig};

        fn backend(name: &str, device_tape: &str) -> LtoBackendConfig {
            LtoBackendConfig {
                name: name.to_string(),
                device_tape: device_tape.to_string(),
                device_sg: "/dev/null".to_string(),
                generation: "LTO-6".to_string(),
                capacity_override: None,
                fill_ceiling: 0.92,
                enospc_buffer: "50M".to_string(),
                post_warning_bytes: None,
            }
        }

        fn backend_name_of(conn: &Connection, label: &str) -> String {
            conn.query_row(
                "SELECT backend_name FROM volumes WHERE label = ?1",
                rusqlite::params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The regression: two drives configured, and `--device` picks the
        /// one the operator names rather than erroring or guessing.
        #[test]
        fn device_selects_which_of_two_backends_is_recorded() {
            let conn = crate::db::open_memory().unwrap();
            let mut config = Config::default();
            config.backends.lto.push(backend("lto-a", "/dev/null"));
            config.backends.lto.push(backend("lto-b", "/dev/zero"));

            volume_import(
                &conn,
                &config,
                "L6-IMP",
                "LTO-6",
                Some("2500G"),
                Some("/dev/zero"),
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(backend_name_of(&conn, "L6-IMP"), "lto-b");
        }

        /// A-4 (#613): the new volume row and its audit row are one
        /// transaction. With the audit row refused, no volume is recorded.
        #[test]
        fn import_records_no_volume_when_its_audit_row_fails() {
            let conn = crate::db::open_memory().unwrap();
            let mut config = Config::default();
            config.backends.lto.push(backend("lto-a", "/dev/null"));
            let import = |conn: &Connection| {
                volume_import(
                    conn,
                    &config,
                    "L6-IMP",
                    "LTO-6",
                    Some("2500G"),
                    None,
                    None,
                    Globals::default(),
                )
            };
            let volumes = |conn: &Connection| -> i64 {
                conn.query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))
                    .unwrap()
            };
            super::audit_row_with_its_change::refuse_audit_rows(&conn);
            let err = import(&conn).expect_err("the audit row is refused");
            assert!(err.to_string().contains("cannot be written"), "{err}");
            assert_eq!(volumes(&conn), 0, "the volume row is rolled back");
            super::audit_row_with_its_change::allow_audit_rows(&conn);
            import(&conn).expect("the control: both are written");
            assert_eq!(volumes(&conn), 1);
        }

        /// No flag, one drive: unchanged from before #151.
        #[test]
        fn no_device_with_one_backend_is_unchanged() {
            let conn = crate::db::open_memory().unwrap();
            let mut config = Config::default();
            config.backends.lto.push(backend("lto-a", "/dev/null"));

            volume_import(
                &conn,
                &config,
                "L6-IMP",
                "LTO-6",
                Some("2500G"),
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(backend_name_of(&conn, "L6-IMP"), "lto-a");
        }

        /// LENIENT on purpose (ADR-0010's read-path rule): `import` writes
        /// one catalog row and never opens the device, so no configured
        /// backend at all still imports, falling back to the backend TYPE
        /// so the row stays self-consistent. A strict resolver here would
        /// make the DR machine — keys restored, no `drive add` yet —
        /// unable to register the tapes it is holding.
        #[test]
        fn no_backend_configured_still_imports_under_the_type_name() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();

            volume_import(
                &conn,
                &config,
                "L6-IMP",
                "LTO-6",
                Some("2500G"),
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(backend_name_of(&conn, "L6-IMP"), "lto");
        }

        /// A `--device` no backend claims is likewise not an error, for the
        /// same reason.
        #[test]
        fn an_unclaimed_device_falls_back_to_the_type_name() {
            let conn = crate::db::open_memory().unwrap();
            let mut config = Config::default();
            config.backends.lto.push(backend("lto-a", "/dev/null"));

            volume_import(
                &conn,
                &config,
                "L6-IMP",
                "LTO-6",
                Some("2500G"),
                Some("/dev/nst9"),
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(backend_name_of(&conn, "L6-IMP"), "lto");
        }
    }

    /// Issue #168: `import --capacity` writes straight into
    /// `volumes.capacity_bytes`, so it means the same decimal unit as
    /// `cartridge register --capacity` and the generation table
    /// (ADR-0012's "cartridge capacities are decimal" ruling) — not the
    /// binary unit `slice_size`/`enospc_buffer` use.
    mod import_capacity {
        use super::*;

        fn capacity_bytes_of(conn: &Connection, label: &str) -> i64 {
            conn.query_row(
                "SELECT capacity_bytes FROM volumes WHERE label = ?1",
                rusqlite::params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        #[test]
        fn capacity_2_5t_records_the_generation_tables_decimal_figure() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            volume_import(
                &conn,
                &config,
                "L6-CAP",
                "LTO-6",
                Some("2.5T"),
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(
                capacity_bytes_of(&conn, "L6-CAP"),
                2_500_000_000_000,
                "\"2.5T\" must mean the marketed 2.5 TB (10^12), not the \
                 binary parser's 2,748,779,069,440"
            );
        }
    }

    /// Issue #169: `import --generation` is validated exactly as
    /// `cartridge register --generation` is (`media::parse_generation_or_error`),
    /// and `media_type` is stored as the CANONICAL spelling — ADR-0010's
    /// "What this does not change" promise that `volumes.media_type` "now
    /// always hold[s] a generation string tapectl can parse", which
    /// `import`'s old unvalidated pass-through broke. `--capacity`, when
    /// omitted, resolves from the generation table (ADR-0010 decision 3),
    /// not a fixed "2500G" default that lied for anything but LTO-6
    /// (ADR-0012: "the LTO-6 default that wrote unvalidated rows is gone").
    mod import_generation {
        use super::*;

        fn media_type_of(conn: &Connection, label: &str) -> String {
            conn.query_row(
                "SELECT media_type FROM volumes WHERE label = ?1",
                rusqlite::params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        fn capacity_bytes_of(conn: &Connection, label: &str) -> i64 {
            conn.query_row(
                "SELECT capacity_bytes FROM volumes WHERE label = ?1",
                rusqlite::params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        #[test]
        fn an_unparseable_generation_is_rejected_naming_the_accepted_set() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            let err = volume_import(
                &conn,
                &config,
                "BAD-GEN",
                "not-a-generation",
                Some("2500G"),
                None,
                None,
                Globals::default(),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("not-a-generation"), "{msg}");
            assert!(
                msg.contains("LTO-6") && msg.contains("LTO-7") && msg.contains("LTO-8"),
                "error should name the accepted generation set, the same text \
                 `cartridge register` uses: {msg}"
            );
        }

        /// A non-canonical spelling ("lto6") is accepted but stored
        /// canonically, so a later comparison against a detected generation
        /// (`volume init`) is a plain string match (ADR-0010).
        #[test]
        fn a_non_canonical_spelling_records_the_canonical_string() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            volume_import(
                &conn,
                &config,
                "LC-IMP",
                "lto6",
                Some("2500G"),
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(media_type_of(&conn, "LC-IMP"), "LTO-6");
        }

        /// Checked against two different generations so a wrong table
        /// lookup (e.g. always returning LTO-6's figure) cannot pass.
        #[test]
        fn omitted_capacity_records_lto6_table_figure() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            volume_import(
                &conn,
                &config,
                "L6-DEF",
                "LTO-6",
                None,
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(capacity_bytes_of(&conn, "L6-DEF"), 2_500_000_000_000);
        }

        #[test]
        fn omitted_capacity_records_lto7_table_figure() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            volume_import(
                &conn,
                &config,
                "L7-DEF",
                "LTO-7",
                None,
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(capacity_bytes_of(&conn, "L7-DEF"), 6_000_000_000_000);
        }

        /// The ADR-0010 invariant, directly: every row `import` can write
        /// has a `volumes.media_type` that `Generation::parse` accepts —
        /// canonical, bare, and short spellings alike.
        #[test]
        fn every_row_import_writes_has_a_parseable_media_type() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            for (i, spelling) in ["LTO-5", "lto6", "L7", "LTO-7-M8", "LTO8"]
                .into_iter()
                .enumerate()
            {
                let label = format!("INV-{i}");
                volume_import(
                    &conn,
                    &config,
                    &label,
                    spelling,
                    None,
                    None,
                    None,
                    Globals::default(),
                )
                .unwrap();
                let stored = media_type_of(&conn, &label);
                assert!(
                    crate::media::Generation::parse(&stored).is_some(),
                    "media_type {stored:?} written for --generation {spelling:?} \
                     must be parseable back (ADR-0010)"
                );
            }
        }
    }

    pub(crate) mod volume_retire_consent {
        use super::*;

        /// tenant + unit + snapshot + stage_set + a volume `label` with a
        /// completed write of that stage_set to it. When `with_other_copy`,
        /// the same stage_set is also completed-written to a second volume,
        /// so the unit keeps one copy after `label` is retired (not at
        /// risk). Returns (conn, retiring_volume_id).
        /// `pub(super)` since ADR-0011: `cartridge_retire`'s tests reuse
        /// this exact shape, and a second copy of it would be a second
        /// coverage fixture that could drift from this one.
        pub(crate) fn setup_volume_with_one_unit(
            label: &str,
            with_other_copy: bool,
        ) -> (Connection, i64) {
            let conn = crate::db::open_memory().unwrap();
            let vol_id = seed_volume_with_one_unit(&conn, label, with_other_copy);
            (conn, vol_id)
        }

        /// [`setup_volume_with_one_unit`]'s rows, seeded into `conn` (A-2,
        /// #613: the floor's race tests need a catalog on a file, which a
        /// second connection can open). Returns the retiring volume's id.
        pub(super) fn seed_volume_with_one_unit(
            conn: &Connection,
            label: &str,
            with_other_copy: bool,
        ) -> i64 {
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u1', 'unitA', ?1, 'mtime_size', 1, 'active')",
                params![tid],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', 'current', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snap_id],
            )
            .unwrap();
            let stage_set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
                params![label],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, vol_id],
            )
            .unwrap();

            if with_other_copy {
                // 'sealed', not 'active' -- post-#89 the "other copy" only
                // counts toward coverage if it is currently sealed, so an
                // 'active' (never-sealed) stand-in would no longer satisfy
                // `proceeds_without_any_consent_gate_when_no_unit_is_at_risk`
                // below for the reason the test intends.
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                     VALUES ('OTHER-VOL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [],
                )
                .unwrap();
                let other_vol_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![stage_set_id, snap_id, other_vol_id],
                )
                .unwrap();
            }

            vol_id
        }

        fn volume_status(conn: &Connection, vol_id: i64) -> String {
            conn.query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![vol_id],
                |r| r.get(0),
            )
            .unwrap()
        }

        #[test]
        fn dry_run_mutates_nothing_even_when_a_unit_is_at_risk() {
            let (conn, vol_id) = setup_volume_with_one_unit("L6-DRYRUN", false);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-DRYRUN",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");

            assert_eq!(
                volume_status(&conn, vol_id),
                "active",
                "dry-run must not change the volume's status"
            );
            let event_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE entity_type = 'volume'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(event_count, 0, "dry-run must not write an audit event");
        }

        /// `--yes` waives TIER 2, and this fixture is a Tier-2 case for a
        /// reason worth stating (issue #147): the volume being retired is
        /// `active`, i.e. never sealed, so under ADR-0012 it counts for
        /// nothing and retiring it REMOVES nothing. The unit reads
        /// zero-copy before the command runs and zero-copy after it — a
        /// state worth showing the operator, not one to refuse. The
        /// sibling `tier3_*` tests below cover the case where the volume
        /// IS a copy, and there `--yes` gets nowhere.
        #[test]
        fn assume_yes_proceeds_when_the_retirement_removes_nothing() {
            // Safe: assume_yes=true short-circuits confirm() before any
            // stdin interaction, regardless of the test process's TTY-ness.
            let (conn, vol_id) = setup_volume_with_one_unit("L6-FORCED", false);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-FORCED",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes must override the zero-copy consent gate");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// An `active` (never-sealed) volume with the unit also covered
        /// elsewhere: nothing at stake, nothing below policy, no gate.
        #[test]
        fn proceeds_without_any_consent_gate_when_no_unit_is_at_risk() {
            // Safe with assume_yes=false: with_other_copy=true means no
            // unit drops to zero copies, so `confirm()` (and therefore any
            // stdin interaction) is never reached at all.
            let (conn, vol_id) = setup_volume_with_one_unit("L6-SAFE", true);
            volume_retire(&conn, &Config::default(), "L6-SAFE", Globals::default())
                .expect("no at-risk units must retire without any consent gate");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        #[test]
        fn other_copies_excludes_a_quarantined_second_volume() {
            // Issue #89 / Change 2: `retire_impacts`'s `other_copies` must
            // not count a second volume that no longer passes ADR-0004's
            // eligibility rule. Exercises `retire_impacts` directly rather
            // than `volume_retire` itself -- calling the full function
            // with `assume_yes: false` in a genuinely at-risk scenario is
            // exactly the stdin hazard this module's doc comment (top of
            // `volume_retire_consent`) warns every other test away from.
            let (conn, vol_id) = setup_volume_with_one_unit("L6-QUAR", true);
            // The fixture's OTHER-VOL is 'sealed' by default (so the
            // pre-existing tests above still see a real second copy); flip
            // its CONDITION to 'quarantined' here, after setup, to isolate
            // exactly this test's point without changing that default
            // (issue #242: quarantine is a condition now, not a status
            // move).
            conn.execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = 'OTHER-VOL'",
                [],
            )
            .unwrap();

            let impacts = retire_impacts(&conn, vol_id).unwrap();
            assert_eq!(impacts.len(), 1);
            let impact = &impacts[0];
            assert_eq!(impact.unit_name, "unitA");
            assert_eq!(
                impact.other_copies, 0,
                "a quarantined second volume must not count as another copy"
            );
        }

        /// Issue #73 / ADR-0006: `retire_impacts`'s `other_copies` must
        /// count a recorded warehouse deposit of an eligible OTHER volume.
        /// Retiring a cartridge when a second copy sits in a warehouse is
        /// not a zero-coverage event, and reporting it as one would push
        /// the operator through a consent gate that is simply untrue.
        #[test]
        fn other_copies_includes_a_warehouse_deposit_of_another_volume() {
            let (conn, vol_id) = setup_volume_with_one_unit("L6-DEP", true);
            conn.execute(
                "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
                [],
            )
            .unwrap();
            let loc = conn.last_insert_rowid();
            let other: i64 = conn
                .query_row(
                    "SELECT id FROM volumes WHERE label = 'OTHER-VOL'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO volume_deposits (volume_id, location_id) VALUES (?1, ?2)",
                params![other, loc],
            )
            .unwrap();

            let impacts = retire_impacts(&conn, vol_id).unwrap();
            assert_eq!(impacts.len(), 1);
            assert_eq!(
                impacts[0].other_copies, 2,
                "the sealed other volume AND its warehouse deposit are both copies"
            );
        }

        // ── ADR-0008 Tier 3 / Tier 2, restored (ADR-0012, issue #147) ──
        //
        // Before this, `volume retire` gated ONLY at zero and at Tier 2, so
        // `--yes` retired the last copy of live data and a retirement that
        // left a unit one copy short of its policy was not gated at all.

        fn seal(conn: &Connection, label: &str) {
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE label = ?1",
                params![label],
            )
            .unwrap();
        }

        /// `setup_volume_with_one_unit` with the retiring volume SEALED —
        /// the only shape in which retiring it removes anything (ADR-0012)
        /// — plus `copies_elsewhere` further sealed volumes carrying the
        /// same v1 of `unitA`.
        fn setup_sealed(label: &str, copies_elsewhere: usize) -> (Connection, i64) {
            let (conn, vol_id) = setup_volume_with_one_unit(label, false);
            seal(&conn, label);
            let (ss_id, snap_id): (i64, i64) = conn
                .query_row("SELECT id, snapshot_id FROM stage_sets LIMIT 1", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            for n in 0..copies_elsewhere {
                conn.execute(
                    &format!(
                        "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                              capacity_bytes, status)
                         VALUES ('COPY-{n}', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')"
                    ),
                    [],
                )
                .unwrap();
                let other = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss_id, snap_id, other],
                )
                .unwrap();
            }
            (conn, vol_id)
        }

        fn config_with_min_copies(n: i32) -> Config {
            let mut config = Config::default();
            config.defaults.min_copies = n;
            config
        }

        // ── the Tier-3 recipe must be executable as written (issue #147) ──
        //
        // `stage create --version` is REFUSED while that version still has a
        // stage set with live slices, and `volume write` leaves every set it
        // writes `staged`. So a recipe that always says "stage it again"
        // hands the operator a command that fails, in the very common case
        // where `stage clean` has not run. These pin all three shapes.

        fn set_all_stage_sets(conn: &Connection, status: &str) {
            conn.execute("UPDATE stage_sets SET status = ?1", params![status])
                .unwrap();
        }

        #[test]
        fn recipe_offers_a_plain_write_when_the_slices_are_still_staged() {
            let (conn, _) = setup_sealed("L6-STAGED", 0);
            set_all_stage_sets(&conn, "staged");
            let err = volume_retire(&conn, &Config::default(), "L6-STAGED", Globals::default())
                .expect_err("Tier 3 must fire");
            let msg = err.to_string();
            assert!(
                !msg.contains("tapectl stage create"),
                "must not tell the operator to re-stage a version `stage create` will \
                 refuse: {msg}"
            );
            assert!(
                msg.contains("still") && msg.contains("slices in staging"),
                "must say the bytes are already staged: {msg}"
            );
            assert!(msg.contains("tapectl volume write <OTHER-LABEL>"), "{msg}");
        }

        #[test]
        fn recipe_offers_a_restage_when_staging_has_been_released() {
            let (conn, _) = setup_sealed("L6-CLEANED", 0);
            set_all_stage_sets(&conn, "cleaned");
            let err = volume_retire(&conn, &Config::default(), "L6-CLEANED", Globals::default())
                .expect_err("Tier 3 must fire");
            let msg = err.to_string();
            assert!(
                msg.contains("tapectl stage create"),
                "with staging released, re-staging IS the instruction: {msg}"
            );
            assert!(
                !msg.contains("slices in staging"),
                "must not claim bytes are staged when they are not: {msg}"
            );
        }

        /// The mixed case is the one a single hedged paragraph got wrong:
        /// some versions still staged, some not, and the operator has to
        /// know which is which without working it out mid-incident.
        #[test]
        fn recipe_names_both_halves_when_only_some_versions_are_staged() {
            let (conn, _) = setup_sealed("L6-MIXED", 0);
            set_all_stage_sets(&conn, "staged");
            // Add a SECOND unit whose version has no live stage set.
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-two', 'second', 1, 'mtime_size', 1, 'active')",
                [],
            )
            .unwrap();
            let unit2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', 'current', '/src2')",
                params![unit2],
            )
            .unwrap();
            let snap2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'cleaned', 524288)",
                params![snap2],
            )
            .unwrap();
            let ss2 = conn.last_insert_rowid();
            let vol_id: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'L6-MIXED'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss2, snap2, vol_id],
            )
            .unwrap();

            let err = volume_retire(&conn, &Config::default(), "L6-MIXED", Globals::default())
                .expect_err("Tier 3 must fire");
            let msg = err.to_string();
            assert!(
                msg.contains("tapectl stage create second --version 1"),
                "the released version must get a re-stage line: {msg}"
            );
            assert!(
                !msg.contains("tapectl stage create photos"),
                "the STAGED version must not get one -- it would be refused: {msg}"
            );
            assert!(msg.contains("slices in staging"), "{msg}");
        }

        /// Issue #276: a volume whose `seal()` succeeded but whose confirm
        /// never completed (migration 018's case (b) -- `sealed_at` set,
        /// `status` still `'initialized'`, its `writes` row swept to
        /// `'interrupted'` by `db::open`'s `recover_orphaned_sessions`)
        /// still physically holds the unit's only copy. Before this fix
        /// `retire_impacts` filtered on `w.status = 'completed'` alone, so
        /// this state yielded ZERO impacts and the Tier-3 floor never fired
        /// at all -- the exact defect this issue exists to close.
        #[test]
        fn retire_impacts_and_the_tier3_floor_both_see_a_sealed_but_unconfirmed_volume() {
            let (conn, vol_id) = setup_sealed("L6-UNCONF", 0);
            conn.execute(
                "UPDATE volumes SET status = 'initialized', sealed_at = datetime('now') \
                 WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                params![vol_id],
            )
            .unwrap();

            let impacts = retire_impacts(&conn, vol_id).unwrap();
            assert_eq!(
                impacts.len(),
                1,
                "the display must not be narrower than the gate: got {} impact(s)",
                impacts.len()
            );
            assert_eq!(
                impacts[0].at_stake.len(),
                1,
                "got {} at-stake version(s)",
                impacts[0].at_stake.len()
            );
            assert_eq!(impacts[0].at_stake[0].copies_after, 0);

            let err = refuse_last_eligible_copy(
                &conn,
                "retire volume \"L6-UNCONF\"",
                "L6-UNCONF",
                &impacts,
            )
            .expect_err("a sealed-but-unconfirmed volume holding the only copy must still refuse");
            let msg = err.to_string();
            assert!(msg.contains("unitA"), "{msg}");
            assert!(msg.contains("v1"), "{msg}");
            assert!(
                msg.contains("volume resume"),
                "the cheapest first act is re-entering confirm, not copying out: {msg}"
            );
        }

        /// THE headline of issue #147: the last eligible copy of a current
        /// version is refused, full stop.
        #[test]
        fn tier3_refuses_the_last_eligible_copy_of_a_current_version() {
            let (conn, vol_id) = setup_sealed("L6-LAST", 0);
            let err = volume_retire(&conn, &Config::default(), "L6-LAST", Globals::default())
                .expect_err("the last eligible copy of a live version must be refused");
            assert!(
                err.to_string().contains("LAST eligible copy"),
                "the Tier-3 floor must be what fired, not a consent prompt: {err}"
            );
            assert_eq!(volume_status(&conn, vol_id), "sealed");
        }

        /// #478 (ADR-0012 item 128): the floor protects a span in progress,
        /// whose version is `staged`, not `current`. Tape 1 of a span holds
        /// the only copy of slices 1-2 and nothing else holds them, so the
        /// retirement is refused, and the refusal says to finish the span,
        /// not to copy a current version out and re-stage it.
        #[test]
        fn tier3_tells_a_span_in_progress_to_finish_the_span() {
            let c = crate::policy::coverage::tests::SpanCatalog::new();
            let snap = c.version(1, "staged");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            c.range(set, t1, 1, 2, 6);

            let err = volume_retire(
                &c.conn,
                &Config::default(),
                "SPAN-1",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("the only copy of a span's slices is Tier 3");
            let msg = err.to_string();
            assert!(msg.contains("LAST eligible copy"), "{msg}");
            assert!(
                msg.contains(
                    "unit \"span\" v1 (a span in progress: this tape holds the only copy of \
                     some of its slices)"
                ),
                "{msg}"
            );
            assert!(msg.contains("Finish the span first"), "{msg}");
            assert!(
                !msg.contains("Make another copy first")
                    && !msg.contains("tapectl volume read-slices")
                    && !msg.contains("stage create"),
                "a current version's recipe is not a span's: {msg}"
            );
            crate::cli::operations::remedy_commands::assert_names_parsing_commands(
                &msg,
                &[("<OTHER-LABEL>", "SPAN-2"), ("<location>", "offsite")],
                &[
                    "tapectl volume write SPAN-2 --init --full-confirm --move-to offsite",
                    "tapectl snapshot mark-reclaimable span --version 1 --force",
                    "tapectl volume verify SPAN-1",
                ],
            );
            assert_eq!(volume_status(&c.conn, t1), "sealed");
        }

        /// Tier 3 is ABSOLUTE: `--yes` is not a way past it. This is the
        /// exact inversion ADR-0012 names — the command used to prompt here
        /// and let the flag through.
        #[test]
        fn tier3_is_not_defeated_by_assume_yes() {
            let (conn, vol_id) = setup_sealed("L6-LAST-YES", 0);
            let err = volume_retire(
                &conn,
                &Config::default(),
                "L6-LAST-YES",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("no flag may defeat ADR-0008 Tier 3");
            assert!(err.to_string().contains("LAST eligible copy"), "got: {err}");
            assert!(
                err.to_string().contains("no --force for this"),
                "the refusal must say plainly that no flag reaches it: {err}"
            );
            assert_eq!(volume_status(&conn, vol_id), "sealed");
        }

        /// A zero `min_copies` must not buy past the floor either: Tier 3
        /// is not a threshold comparison, it is a fact about what the act
        /// removes.
        #[test]
        fn tier3_is_not_defeated_by_a_zero_min_copies_policy() {
            let (conn, _) = setup_sealed("L6-LAST-ZERO", 0);
            let err = volume_retire(
                &conn,
                &config_with_min_copies(0),
                "L6-LAST-ZERO",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("Tier 3 is not a policy threshold");
            assert!(err.to_string().contains("LAST eligible copy"), "got: {err}");
        }

        /// ADR-0012's per-version rule (issue #153): v1 elsewhere, v2 only
        /// here. A per-UNIT copy count reads this unit as covered; the
        /// floor must still fire, and name v2.
        #[test]
        fn tier3_fires_per_version_when_only_the_newest_is_here() {
            let (conn, _) = setup_sealed("L6-V2", 1);
            let unit_id: i64 = conn
                .query_row("SELECT id FROM units WHERE name = 'unitA'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let vol_id: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'L6-V2'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 2, 'full', 'current', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'staged', 524288)",
                params![snap2],
            )
            .unwrap();
            let ss2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss2, snap2, vol_id],
            )
            .unwrap();

            let err = volume_retire(
                &conn,
                &Config::default(),
                "L6-V2",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("v2 is only here; a newer version is not a copy of an older one");
            let msg = err.to_string();
            assert!(
                msg.contains("v2"),
                "the refusal must name the version: {msg}"
            );
            assert!(
                !msg.contains("unit \"unitA\" v1"),
                "v1 has a copy elsewhere and must NOT be named: {msg}"
            );
        }

        /// The other direction, and the one that matters for the read-error
        /// tape (ADR-0012): a volume that counts for nothing removes
        /// nothing. Refusing here would make `volume retire` useless
        /// exactly when an operator needs it most — `volume verify` failing
        /// is the documented escape, and it works by quarantining.
        fn tier3_does_not_fire_for_status(status: &str, label: &str) {
            let (conn, vol_id) = setup_sealed(label, 0);
            // Issue #242: 'quarantined' is a condition now, not a status --
            // translate it onto `observed_condition`, leaving `status` at
            // whatever `setup_sealed` gave it ('sealed').
            if status == "quarantined" {
                conn.execute(
                    "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                    params![vol_id],
                )
                .unwrap();
            } else {
                conn.execute(
                    "UPDATE volumes SET status = ?1 WHERE id = ?2",
                    params![status, vol_id],
                )
                .unwrap();
            }
            // assume_yes: this is a Tier-2 case (the unit reads zero-copy),
            // and Tier 2 is exactly what a flag is allowed to waive.
            volume_retire(
                &conn,
                &Config::default(),
                label,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap_or_else(|e| {
                panic!("a {status} volume removes nothing and must not hit the floor: {e}")
            });
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        #[test]
        fn tier3_does_not_fire_for_a_quarantined_volume() {
            tier3_does_not_fire_for_status("quarantined", "L6-QUAR-RETIRE");
        }

        #[test]
        fn tier3_does_not_fire_for_an_unsealed_volume() {
            tier3_does_not_fire_for_status("active", "L6-UNSEALED");
        }

        #[test]
        fn tier3_does_not_fire_for_an_already_retired_volume() {
            tier3_does_not_fire_for_status("retired", "L6-ALREADY");
        }

        /// Issue #544 part 2 (ADR-0012 item 249): the refusal's "give the
        /// version up" line is run, as printed, in the state that printed
        /// it. The version at stake is the unit's only current version, which
        /// `snapshot mark-reclaimable` releases only under `--force`; the
        /// line used to leave it out, so the command it named was refused.
        /// Run, it releases the version, and the retire then goes through.
        #[test]
        fn tier3_release_line_runs_in_the_state_that_printed_it() {
            use clap::Parser;
            let (conn, vol_id) = setup_sealed("L6-GIVEUP", 0);
            let msg = volume_retire(
                &conn,
                &Config::default(),
                "L6-GIVEUP",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("Tier 3 must fire")
            .to_string();
            assert!(msg.contains("There is no --force for this"), "{msg}");
            let line = crate::cli::operations::remedy_commands::named_commands(&msg, &[])
                .into_iter()
                .find(|c| c.starts_with("tapectl snapshot mark-reclaimable"))
                .unwrap_or_else(|| panic!("no release line in: {msg}"));
            let cli = crate::cli::Cli::try_parse_from(line.split_whitespace())
                .unwrap_or_else(|e| panic!("{line}: {e}"));
            let crate::cli::Commands::Snapshot {
                command:
                    crate::cli::snapshot::SnapshotCommands::MarkReclaimable {
                        name,
                        version,
                        force,
                    },
            } = cli.command
            else {
                panic!("{line} is not snapshot mark-reclaimable");
            };
            snapshot_mark_reclaimable(
                &conn,
                &Config::default(),
                &name,
                version,
                force,
                Globals::default(),
            )
            .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
            volume_retire(
                &conn,
                &Config::default(),
                "L6-GIVEUP",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("with the version given up, nothing is at stake");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// Issue #544 part 2, the other branch: where a newer current
        /// version supersedes the one at stake, `snapshot mark-reclaimable`
        /// needs no `--force`, and the line carries none, so the command
        /// keeps its own Tier-2 question about that newer version. Here the
        /// newer version has its copies, so the line, run as printed, needs
        /// no answer and releases the version.
        #[test]
        fn tier3_release_line_has_no_force_where_a_newer_version_supersedes() {
            use clap::Parser;
            let (conn, vol_id) = setup_sealed("L6-OLDER", 0);
            let unit_id: i64 = conn
                .query_row("SELECT id FROM units WHERE name = 'unitA'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 2, 'full', 'current', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snap2],
            )
            .unwrap();
            let set2 = conn.last_insert_rowid();
            for label in ["L6-NEW-A", "L6-NEW-B"] {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    params![label],
                )
                .unwrap();
                let other = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![set2, snap2, other],
                )
                .unwrap();
            }

            let msg = volume_retire(
                &conn,
                &Config::default(),
                "L6-OLDER",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("v1's last copy is Tier 3")
            .to_string();
            let line = crate::cli::operations::remedy_commands::named_commands(&msg, &[])
                .into_iter()
                .find(|c| c.starts_with("tapectl snapshot mark-reclaimable"))
                .unwrap_or_else(|| panic!("no release line in: {msg}"));
            assert_eq!(line, "tapectl snapshot mark-reclaimable unitA --version 1");
            let cli = crate::cli::Cli::try_parse_from(line.split_whitespace()).unwrap();
            let crate::cli::Commands::Snapshot {
                command:
                    crate::cli::snapshot::SnapshotCommands::MarkReclaimable {
                        name,
                        version,
                        force,
                    },
            } = cli.command
            else {
                panic!("{line} is not snapshot mark-reclaimable");
            };
            assert!(!force);
            snapshot_mark_reclaimable(
                &conn,
                &Config::default(),
                &name,
                version,
                force,
                Globals::default(),
            )
            .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
            volume_retire(
                &conn,
                &Config::default(),
                "L6-OLDER",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("with v1 given up, nothing is at stake");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// A RELEASED version is one the operator gave up on purpose. The
        /// floor does not protect it — `snapshot mark-reclaimable` IS the
        /// documented escape, so it must actually work.
        #[test]
        fn tier3_does_not_fire_for_a_released_version() {
            let (conn, vol_id) = setup_sealed("L6-RELEASED", 0);
            conn.execute("UPDATE snapshots SET status = 'reclaimable'", [])
                .unwrap();
            volume_retire(
                &conn,
                &Config::default(),
                "L6-RELEASED",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("mark-reclaimable is the escape the refusal names; it must work");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// The refusal is what the operator has to act on, so its content is
        /// part of the contract: the escapes are COMMANDS, not flags.
        #[test]
        fn tier3_refusal_names_the_escapes_and_denies_a_flag() {
            let (conn, _) = setup_sealed("L6-TEXT", 0);
            // EXPLICIT, not incidental: `setup_sealed` leaves the stage set
            // `staged`, and a still-staged version deliberately gets a
            // `volume write` line instead of a `stage create` one -- the
            // latter would be refused. This test is about the refusal naming
            // every escape, so it pins the released-staging shape and
            // `recipe_offers_a_plain_write_when_the_slices_are_still_staged`
            // pins the other. Before that split this assertion passed by
            // pinning the very defect it now guards against.
            set_all_stage_sets(&conn, "cleaned");
            let msg = volume_retire(
                &conn,
                &Config::default(),
                "L6-TEXT",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("must refuse")
            .to_string();
            for needle in [
                "tapectl volume read-slices unitA --from L6-TEXT",
                "tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>",
                "tapectl stage create unitA --version 1",
                "tapectl snapshot mark-reclaimable unitA --version 1",
                "tapectl volume verify L6-TEXT",
                // Issue #234: the escape is CONDITIONAL, and the refusal has
                // to say so. It used to promise "quarantines the volume when
                // it fails" — the blanket wording ADR-0012's 2026-09-17
                // amendment corrected. Both halves are pinned, because an
                // operator told only the first half would follow this recipe
                // with a dirty drive and get no explanation for why nothing
                // changed.
                "quarantines the volume when the failure PROVES the medium is bad",
                "read or transport failure the volume is left untouched",
                "no --force for this",
            ] {
                assert!(
                    msg.contains(needle),
                    "refusal must contain {needle:?}: {msg}"
                );
            }
            assert!(
                !msg.contains("re-run with --yes"),
                "the Tier-3 refusal must never suggest a flag: {msg}"
            );
        }

        /// ADR-0008 TIER 2, the gate that did not exist: one copy left
        /// against a policy of two is below policy and above zero.
        #[test]
        fn tier2_gates_when_a_version_is_left_below_min_copies() {
            let (conn, vol_id) = setup_sealed("L6-THIN", 1);
            let err = volume_retire(&conn, &Config::default(), "L6-THIN", Globals::default())
                .expect_err("one copy against min_copies = 2 must gate");
            assert!(err.to_string().contains("refused"), "got: {err}");
            assert_eq!(
                volume_status(&conn, vol_id),
                "sealed",
                "a refused retirement must not retire the volume"
            );
        }

        /// ...and Tier 2 is what a flag IS allowed to waive.
        #[test]
        fn tier2_below_policy_is_waived_by_assume_yes() {
            let (conn, vol_id) = setup_sealed("L6-THIN-YES", 1);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-THIN-YES",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes waives Tier 2, which is the whole distinction");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// No gate at all when every version stays at or above policy —
        /// ordinary retirement must not become a ceremony (ADR-0008's own
        /// warning).
        #[test]
        fn no_gate_at_all_when_every_version_stays_at_or_above_policy() {
            let (conn, vol_id) = setup_sealed("L6-FAT", 2);
            volume_retire(&conn, &Config::default(), "L6-FAT", Globals::default())
                .expect("two copies left against min_copies = 2 is within policy");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// ADR-0012 2026-10-12 item 43: the retire family's Tier-2 floor
        /// takes the tape-only multiplier like every other. The same two
        /// copies left that need no gate for an active unit (the test
        /// above, the positive control) leave a tape-only unit below
        /// `min_copies` x 3 = 6, and the fact says why.
        #[test]
        fn tier2_floor_takes_the_tape_only_multiplier() {
            let (conn, vol_id) = setup_sealed("L6-TO", 2);
            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            let msg = volume_retire(&conn, &config, "L6-TO", Globals::default())
                .expect_err("two copies left against 2 x 3 must gate")
                .to_string();
            assert!(
                msg.contains("would be left with 2 copies, below its policy of 6 (tape-only 3x)"),
                "{msg}"
            );
            assert_eq!(volume_status(&conn, vol_id), "sealed");
        }

        /// ADR-0004 Tier 1: evidence age is DISPLAYED and never gates. The
        /// testable form of "never gates" is that a within-policy
        /// retirement whose remaining coverage was last verified in 2011
        /// still needs no consent at all.
        #[test]
        fn tier1_evidence_age_is_displayed_and_never_gates() {
            let (conn, vol_id) = setup_sealed("L6-ANCIENT", 2);
            // Both survivors verified long ago, so the summary's WEAKEST
            // reading is the ancient one rather than a never-verified peer.
            conn.execute(
                "INSERT INTO verification_sessions (volume_id, completed_at, outcome)
                 SELECT id, '2011-08-01 00:00:00', 'passed' FROM volumes
                 WHERE label IN ('COPY-0', 'COPY-1')",
                [],
            )
            .unwrap();

            let impacts = retire_impacts(&conn, vol_id).unwrap();
            let summary = crate::policy::evidence::describe(
                &impacts[0].unit_name,
                &impacts[0].evidence,
                chrono::Utc::now().naive_utc(),
            )
            .expect("evidence must be described for a unit that retains coverage");
            assert!(
                summary.contains("days ago"),
                "the age must be rendered, not just the volume: {summary}"
            );

            volume_retire(&conn, &Config::default(), "L6-ANCIENT", Globals::default())
                .expect("ADR-0004: evidence age is shown, never a gate");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// `--dry-run` must say what the real run would do — a dry run that
        /// stayed silent about an absolute refusal would be worse than none.
        #[test]
        fn dry_run_names_the_versions_the_floor_would_refuse_on() {
            let (conn, vol_id) = setup_sealed("L6-DRY3", 0);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-DRY3",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run reports, it does not gate");
            assert_eq!(volume_status(&conn, vol_id), "sealed");
            let impacts = retire_impacts(&conn, vol_id).unwrap();
            let json = retire_impacts_json(&impacts);
            assert_eq!(
                json[0]["last_copy_versions"][0], 1,
                "the dry-run JSON must name the version the floor protects: {json:?}"
            );
        }

        /// Issue #357: the Tier-2 location fact names the required
        /// locations as a plain list — not Rust's `{:?}` of a Vec
        /// (`["home", "offsite"]`), which also contains `"home", "offsite"`,
        /// so the parenthesised form is what is asserted. Two copies stay
        /// elsewhere (min_copies is met), neither in a location, so the
        /// location fact is the one that gates.
        #[test]
        fn tier2_location_fact_lists_the_required_locations_in_words() {
            let (conn, _) = setup_sealed("L6-WHERE", 2);
            conn.execute(
                "INSERT INTO archive_sets (name, required_locations)
                 VALUES ('placed', '[\"home\",\"offsite\"]')",
                [],
            )
            .unwrap();
            let set_id = conn.last_insert_rowid();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1 WHERE name = 'unitA'",
                params![set_id],
            )
            .unwrap();

            let err = volume_retire(&conn, &Config::default(), "L6-WHERE", Globals::default())
                .expect_err("zero locations against two required must gate");
            let msg = err.to_string();
            // Issue #463: judged by NAME, the way `audit` judges it — not
            // the old "N location(s), below its policy of 2" count.
            assert!(
                msg.contains(
                    "no copy at required locations home, offsite \
                     (policy requires home, offsite)"
                ),
                "the required locations, listed plainly: {msg}"
            );
            assert!(
                !msg.contains("[\"home\""),
                "no Debug rendering of the location list: {msg}"
            );
        }

        /// ADR-0012 2026-10-12 item 46: the same unit tape-only at 3x. The
        /// copy fact takes the multiplier (2 left, below 2 x 3 = 6), but the
        /// distinct-place count does not: it stays the two names, and its
        /// fact carries no tape-only note.
        #[test]
        fn tier2_location_fact_is_not_multiplied_for_a_tape_only_unit() {
            let (conn, _) = setup_sealed("L6-WHERE-TO", 2);
            conn.execute(
                "INSERT INTO archive_sets (name, required_locations)
                 VALUES ('placed', '[\"home\",\"offsite\"]')",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1, status = 'tape_only'
                 WHERE name = 'unitA'",
                params![conn.last_insert_rowid()],
            )
            .unwrap();
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;

            let msg = volume_retire(&conn, &config, "L6-WHERE-TO", Globals::default())
                .expect_err("below both floors must gate")
                .to_string();
            assert!(
                msg.contains("copies, below its policy of 6 (tape-only 3x)"),
                "{msg}"
            );
            // Issue #463 rewrote the location facts from a count of places
            // to the by-name rule plus the `[defaults] min_locations` floor;
            // the item-46 pin survives on both: neither is multiplied.
            let named = msg
                .lines()
                .find(|l| l.contains("no copy at required location"))
                .unwrap_or_else(|| panic!("no by-name location fact: {msg}"));
            assert!(
                named.contains("home, offsite (policy requires home, offsite)"),
                "{named}"
            );
            assert!(!named.contains("3x"), "{named}");
            let floor = msg
                .lines()
                .find(|l| l.contains("[defaults] min_locations"))
                .unwrap_or_else(|| panic!("no place-floor fact: {msg}"));
            assert!(
                floor.contains("location, below the 2 that [defaults] min_locations")
                    || floor.contains("locations, below the 2 that [defaults] min_locations"),
                "the floor is min_locations as set, never 2 x 3: {floor}"
            );
            assert!(!floor.contains("3x"), "{floor}");
        }

        // ── Issue #463: the retire family's location facts are by NAME ──

        /// Locations `(volume label, location name)`, created as needed.
        fn shelve(conn: &Connection, placements: &[(&str, &str)]) {
            for (label, place) in placements {
                conn.execute(
                    "INSERT OR IGNORE INTO locations (name, kind) VALUES (?1, 'shelf')",
                    params![place],
                )
                .unwrap();
                conn.execute(
                    "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = ?1)
                     WHERE label = ?2",
                    params![place, label],
                )
                .unwrap();
            }
        }

        fn require(conn: &Connection, names: &str, unit_status: &str) {
            conn.execute(
                "INSERT INTO archive_sets (name, required_locations)
                 VALUES ('placed', ?1)",
                params![names],
            )
            .unwrap();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1, status = ?2 WHERE name = 'unitA'",
                params![conn.last_insert_rowid(), unit_status],
            )
            .unwrap();
        }

        fn facts_for(conn: &Connection, config: &Config, label: &str) -> Vec<String> {
            let vol_id: i64 = conn
                .query_row(
                    "SELECT id FROM volumes WHERE label = ?1",
                    params![label],
                    |r| r.get(0),
                )
                .unwrap();
            let impacts = retire_impacts(conn, vol_id).unwrap();
            below_policy_facts(conn, config, &impacts).unwrap()
        }

        /// The case from the issue: required `[home, offsite]`, min_copies 2,
        /// v1 on `home`, `garage` and `offsite`. Retiring the `offsite`
        /// volume leaves 2 copies in 2 PLACES — every count satisfied — and
        /// no copy at the required NAME `offsite`, which `audit` then
        /// reports. The old count-based fact said nothing and `volume
        /// retire` never asked.
        #[test]
        fn retiring_the_only_copy_at_a_required_name_is_named() {
            let (conn, vol_id) = setup_sealed("L6-OFF", 2);
            shelve(
                &conn,
                &[
                    ("L6-OFF", "offsite"),
                    ("COPY-0", "home"),
                    ("COPY-1", "garage"),
                ],
            );
            require(&conn, "[\"home\",\"offsite\"]", "active");

            let facts = facts_for(&conn, &Config::default(), "L6-OFF");
            assert_eq!(facts.len(), 1, "{facts:?}");
            assert_eq!(
                facts[0],
                "unit \"unitA\" v1 would be left with no copy at required location \
                 offsite (policy requires home, offsite)"
            );

            let err = volume_retire(&conn, &Config::default(), "L6-OFF", Globals::default())
                .expect_err("a required name left empty must prompt, and a script must refuse");
            assert!(err.to_string().contains("offsite"), "{err}");
            assert_eq!(volume_status(&conn, vol_id), "sealed");
            // Tier 2 is what `--yes` waives.
            volume_retire(
                &conn,
                &Config::default(),
                "L6-OFF",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes confirms a Tier-2 fact");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// The positive control: retiring a volume at a name that keeps
        /// another copy, with every required name still met, has no fact and
        /// no prompt — the same layout, the other volume.
        #[test]
        fn a_retirement_that_keeps_every_required_name_has_no_fact() {
            let (conn, vol_id) = setup_sealed("L6-GARAGE", 2);
            shelve(
                &conn,
                &[
                    ("L6-GARAGE", "garage"),
                    ("COPY-0", "home"),
                    ("COPY-1", "offsite"),
                ],
            );
            require(&conn, "[\"home\",\"offsite\"]", "active");

            assert_eq!(
                facts_for(&conn, &Config::default(), "L6-GARAGE"),
                Vec::<String>::new()
            );
            volume_retire(&conn, &Config::default(), "L6-GARAGE", Globals::default())
                .expect("a compliant retirement needs no consent");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// #493 (ADR-0012 items 149 and 156): the retire family judges the
        /// unit's resolved `copies_at` map, as `audit` does. The archive set
        /// requires `[home, offsite]`, so retiring the one copy at `home` is a
        /// fact; once the unit's dotfile map (frozen in the catalog: it has no
        /// path) is `garage = 1, offsite = 1`, it is not, and retiring the one
        /// at `garage` is. A count above 1 is named with its own target and,
        /// for an active unit, no tape-only note.
        #[test]
        fn the_retire_facts_judge_the_resolved_copies_at_map() {
            let (conn, _) = setup_sealed("L6-HOME", 2);
            shelve(
                &conn,
                &[
                    ("L6-HOME", "home"),
                    ("COPY-0", "garage"),
                    ("COPY-1", "offsite"),
                ],
            );
            require(&conn, "[\"home\",\"offsite\"]", "active");
            let config = Config::default();
            assert_eq!(
                facts_for(&conn, &config, "L6-HOME"),
                vec![
                    "unit \"unitA\" v1 would be left with no copy at required location \
                     home (policy requires home, offsite)"
                        .to_string()
                ],
                "the positive control: the set's names"
            );

            conn.execute(
                "UPDATE units SET copies_at_frozen = '{\"garage\":1,\"offsite\":1}'",
                [],
            )
            .unwrap();
            assert_eq!(facts_for(&conn, &config, "L6-HOME"), Vec::<String>::new());
            assert_eq!(
                facts_for(&conn, &config, "COPY-0"),
                vec![
                    "unit \"unitA\" v1 would be left with no copy at required location \
                     garage (policy requires garage, offsite)"
                        .to_string()
                ]
            );

            conn.execute("UPDATE units SET copies_at_frozen = '{\"offsite\":2}'", [])
                .unwrap();
            assert_eq!(
                facts_for(&conn, &config, "L6-HOME"),
                vec![
                    "unit \"unitA\" v1 would be left with 1 copy at required location offsite, \
                     needs 2 (policy requires 2 at offsite)"
                        .to_string()
                ]
            );
        }

        /// Item 34 reaches the retire family: a tape-only unit's names each
        /// need `multiplier` copies, so keeping ONE at `home` is a shortfall
        /// the fact states in the same words `audit` uses, with the note.
        #[test]
        fn a_tape_only_unit_is_asked_the_multiplier_per_name() {
            let (conn, _) = setup_sealed("L6-TO-NAME", 3);
            shelve(
                &conn,
                &[
                    ("L6-TO-NAME", "offsite"),
                    ("COPY-0", "home"),
                    ("COPY-1", "offsite"),
                    ("COPY-2", "offsite"),
                ],
            );
            require(&conn, "[\"home\",\"offsite\"]", "tape_only");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            config.defaults.min_copies = 1;

            let facts = facts_for(&conn, &config, "L6-TO-NAME");
            assert_eq!(
                facts,
                vec![
                    // #493 (ADR-0012 item 149): the two names are a copy each
                    // in the map, so the floor is max(1, 2) x 3 = 6, which
                    // the 3 copies left are below.
                    "unit \"unitA\" v1 would be left with 3 copies, below its policy of \
                     6 (tape-only 3x)"
                        .to_string(),
                    "unit \"unitA\" v1 would be left with 1 copy at required location home, \
                     2 copies at required location offsite, needs 3 at each (tape-only 3x) \
                     (policy requires home, offsite)"
                        .to_string()
                ],
                "home keeps 1 of 3 and offsite 2 of 3 (the retired volume was a third there), \
                 and the floor is the names' 2 times 3"
            );
        }

        /// ADR-0008 lists locations below `min_locations` as Tier 2; for a
        /// tape-only unit the retire family never asked. Two copies stay,
        /// both at `home`: copies are met, no names are required, and the
        /// distinct-place floor (`[defaults] min_locations` = 2) is not.
        #[test]
        fn a_tape_only_unit_left_below_min_locations_is_named() {
            let (conn, vol_id) = setup_sealed("L6-FLOOR", 2);
            shelve(
                &conn,
                &[
                    ("L6-FLOOR", "offsite"),
                    ("COPY-0", "home"),
                    ("COPY-1", "home"),
                ],
            );
            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 1;

            let facts = facts_for(&conn, &config, "L6-FLOOR");
            assert_eq!(
                facts,
                vec![
                    "unit \"unitA\" v1 would be left in 1 location, below the 2 that \
                     [defaults] min_locations requires of a tape-only unit"
                        .to_string()
                ]
            );
            volume_retire(&conn, &config, "L6-FLOOR", Globals::default())
                .expect_err("a place floor shortfall is a consent gate (item 47)");
            assert_eq!(volume_status(&conn, vol_id), "sealed");

            // The same unit while still `active` has no place floor.
            conn.execute("UPDATE units SET status = 'active'", [])
                .unwrap();
            assert_eq!(facts_for(&conn, &config, "L6-FLOOR"), Vec::<String>::new());
        }

        /// ...and a tape-only unit that keeps its places is not asked again.
        #[test]
        fn a_tape_only_unit_that_keeps_its_places_has_no_fact() {
            let (conn, _) = setup_sealed("L6-PLACES", 2);
            shelve(
                &conn,
                &[
                    ("L6-PLACES", "home"),
                    ("COPY-0", "home"),
                    ("COPY-1", "offsite"),
                ],
            );
            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 1;
            assert_eq!(facts_for(&conn, &config, "L6-PLACES"), Vec::<String>::new());
        }
    }

    /// What `main` makes of `err` for the command line `argv` (#618's pins,
    /// owed before R3 moves the command): the exit code its error contract
    /// gives, the JSON payload the error carries (`None` for a plain
    /// error), and the one document `--json` prints on stdout (ADR-0012
    /// item 212), built the way `main` builds it.
    pub(crate) fn as_main_reports_it(
        argv: &[&str],
        err: TapectlError,
    ) -> (i32, Option<serde_json::Value>, serde_json::Value) {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from(argv).expect("the command line parses");
        assert!(cli.json, "the pin is of the --json run: {argv:?}");
        let err = anyhow::Error::from(err);
        let code = crate::cli::error_contract(&cli.command).exit_code(&err);
        let payload = crate::error::json_payload(&err).cloned();
        let text = crate::error::render(&err, None);
        let document = crate::error::json_error_document(&text, code, payload.as_ref());
        (code, payload, document)
    }

    /// The keys of a JSON object, sorted.
    pub(crate) fn json_keys(value: &serde_json::Value) -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .unwrap_or_else(|| panic!("a JSON object: {value}"))
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// ADR-0011 / issue #148: `cartridge retire` — the writer
    /// `retired_permanent` never had.
    ///
    /// Same no-real-stdin discipline as `volume_retire_consent` above:
    /// `cartridge_retire` asks for consent on EVERY call (retiring a medium
    /// is a declaration, not merely a risk), so every test here passes
    /// `force` or `assume_yes`, both of which short-circuit `confirm()`
    /// before it can touch stdin — or asserts the non-interactive refusal,
    /// which `cli::consent`'s own tests prove never reads stdin either.
    /// ADR-0011, "Retiring a volume frees its cartridge": until ADR-0010's
    /// binding, no volume knew which cartridge it was on, so only
    /// `compact-finish` ever wrote `pending_erase`. `volume retire` is named
    /// as a writer of it in the lifecycle diagram and finally is one.
    /// A-2 with LC-1 (#613; ADR-0012 item 323): the retire family's
    /// last-copy floor is read again inside the transaction that commits the
    /// change. Each test answers the prompt (`--yes`), then, between the
    /// prompt and the commit, another connection on the same catalog file
    /// retires the unit's other copy with an ordinary `volume retire` (which
    /// passes its own floor, since this command's volume still counts). The
    /// command must then refuse and change nothing.
    pub(crate) mod floor_read_again {
        use super::*;

        /// A catalog on a file: `L6-A` (sealed) and `OTHER-VOL` (sealed)
        /// each hold `unitA` v1's only stage set; `L6-A` is mounted on
        /// cartridge `BC-RET` (`in_use`). Returns (conn, db file, L6-A's id,
        /// OTHER-VOL's id, the cartridge's id, the TempDir guard).
        pub(crate) fn world() -> (
            Connection,
            std::path::PathBuf,
            i64,
            i64,
            i64,
            tempfile::TempDir,
        ) {
            let tmp = tempfile::TempDir::new().unwrap();
            let db_file = tmp.path().join("tapectl.db");
            let conn = crate::db::open(&db_file).unwrap();
            let a = super::volume_retire_consent::seed_volume_with_one_unit(&conn, "L6-A", true);
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![a],
            )
            .unwrap();
            let other: i64 = conn
                .query_row(
                    "SELECT id FROM volumes WHERE label = 'OTHER-VOL'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC-RET', 'LTO-6', 2500000000000, 'in_use')",
                [],
            )
            .unwrap();
            let cart = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cart, a],
            )
            .unwrap();
            (conn, db_file, a, other, cart, tmp)
        }

        /// Between the prompt and the commit: `volume retire OTHER-VOL --yes`
        /// on a second connection, as another terminal would run it.
        fn retire_the_other_copy_before_the_commit(db_file: &Path) {
            let db_file = db_file.to_path_buf();
            BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    volume_retire(
                        &other,
                        &Config::default(),
                        "OTHER-VOL",
                        Globals {
                            yes: true,
                            ..Globals::default()
                        },
                    )
                    .expect("the other retirement passes its own floor: L6-A still counts");
                }));
            });
        }

        pub(super) fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        pub(super) fn events_on(conn: &Connection, entity_type: &str, id: i64) -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM events WHERE entity_type = ?1 AND entity_id = ?2",
                params![entity_type, id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// What the in-transaction refusal must say: that the catalog changed
        /// since the prompt, that a copy counted then and not now, that
        /// nothing was changed, and the floor's own reading (with its
        /// remedies).
        fn assert_says_what_changed(msg: &str) {
            assert!(
                msg.contains("since the question was answered")
                    && msg.contains("no longer counts")
                    && msg.contains("Nothing was changed")
                    && msg.contains("LAST eligible copy"),
                "{msg}"
            );
        }

        #[test]
        fn volume_retire_refuses_when_the_other_copy_went_before_the_commit() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            let run = volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let msg = run
                .expect_err("both last copies retired: the floor must be read again")
                .to_string();
            assert_says_what_changed(&msg);
            assert_eq!(
                status_of(&conn, "volumes", other),
                "retired",
                "the race ran"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events_on(&conn, "volume", a), 0, "no audit row either");
            assert_eq!(events_on(&conn, "cartridge", cart), 0);
        }

        #[test]
        fn cartridge_retire_refuses_when_the_other_copy_went_before_the_commit() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            let run = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let msg = run
                .expect_err("both last copies retired: the floor must be read again")
                .to_string();
            assert_says_what_changed(&msg);
            assert_eq!(
                status_of(&conn, "volumes", other),
                "retired",
                "the race ran"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            let notes: Option<String> = conn
                .query_row("SELECT notes FROM cartridges WHERE id = ?1", [cart], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(notes, None, "the reason is not appended either");
            assert_eq!(events_on(&conn, "volume", a), 0);
            assert_eq!(events_on(&conn, "cartridge", cart), 0);
        }

        #[test]
        fn cartridge_mark_erased_refuses_when_the_other_copy_went_before_the_commit() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            // `--force`: the cartridge is `in_use`, so the Tier-2 prompt is
            // asked and answered.
            let run = cartridge_mark_erased(&conn, "BC-RET", true, Globals::default());
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let msg = run
                .expect_err("both last copies gone: the floor must be read again")
                .to_string();
            assert_says_what_changed(&msg);
            assert_eq!(
                status_of(&conn, "volumes", other),
                "retired",
                "the race ran"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            let open: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                    [cart],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(open, 1, "the mount stays open");
            assert_eq!(events_on(&conn, "volume", a), 0);
            assert_eq!(events_on(&conn, "cartridge", cart), 0);
        }

        /// #618's pin, owed before R3 moves `cartridge retire`: under
        /// `--json`, the refusal from the floor read again at the commit
        /// carries the payload `{barcode, status, consent, reason}` and no
        /// more (no `affected_units` or `at_risk_units`, which the refusals
        /// before the prompt carry), `status` being what was read before the
        /// prompt, and `main` exits 2 with it.
        #[test]
        fn cartridge_retire_refusal_at_the_commit_under_json_is_pinned() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            let run = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    json: true,
                    yes: true,
                    ..Globals::default()
                },
            );
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let err = run.expect_err("both last copies retired: the floor must be read again");
            let reason = err.to_string();
            assert_says_what_changed(&reason);

            let (code, payload, document) = super::as_main_reports_it(
                &[
                    "tapectl",
                    "--json",
                    "--yes",
                    "cartridge",
                    "retire",
                    "BC-RET",
                    "--reason",
                    "worn",
                ],
                err,
            );
            assert_eq!(code, crate::error::EXIT_ERROR);
            assert_eq!(code, 2);
            let payload = payload.expect("the refusal carries a JSON payload");
            assert_eq!(
                super::json_keys(&payload),
                ["barcode", "consent", "reason", "status"]
            );
            assert_eq!(payload["barcode"], "BC-RET");
            assert_eq!(payload["status"], "in_use");
            assert_eq!(payload["consent"], "refused");
            assert_eq!(payload["reason"], reason.as_str());
            assert_eq!(
                super::json_keys(&document),
                [
                    "barcode",
                    "consent",
                    "error",
                    "exit_code",
                    "reason",
                    "status"
                ]
            );
            assert_eq!(document["exit_code"], 2);

            assert_eq!(
                status_of(&conn, "volumes", other),
                "retired",
                "the race ran"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events_on(&conn, "cartridge", cart), 0);
        }

        /// #618's pin, owed before R3 moves `cartridge mark-erased`: the same
        /// as `cartridge retire`'s above, `{barcode, status, consent,
        /// reason}`, exit 2.
        #[test]
        fn cartridge_mark_erased_refusal_at_the_commit_under_json_is_pinned() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            // `--force`: the cartridge is `in_use`, so the Tier-2 prompt is
            // asked and answered.
            let run = cartridge_mark_erased(
                &conn,
                "BC-RET",
                true,
                Globals {
                    json: true,
                    ..Globals::default()
                },
            );
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let err = run.expect_err("both last copies gone: the floor must be read again");
            let reason = err.to_string();
            assert_says_what_changed(&reason);

            let (code, payload, document) = super::as_main_reports_it(
                &[
                    "tapectl",
                    "--json",
                    "cartridge",
                    "mark-erased",
                    "BC-RET",
                    "--force",
                ],
                err,
            );
            assert_eq!(code, crate::error::EXIT_ERROR);
            assert_eq!(code, 2);
            let payload = payload.expect("the refusal carries a JSON payload");
            assert_eq!(
                super::json_keys(&payload),
                ["barcode", "consent", "reason", "status"]
            );
            assert_eq!(payload["barcode"], "BC-RET");
            assert_eq!(payload["status"], "in_use");
            assert_eq!(payload["consent"], "refused");
            assert_eq!(payload["reason"], reason.as_str());
            assert_eq!(
                super::json_keys(&document),
                [
                    "barcode",
                    "consent",
                    "error",
                    "exit_code",
                    "reason",
                    "status"
                ]
            );
            assert_eq!(document["exit_code"], 2);

            assert_eq!(
                status_of(&conn, "volumes", other),
                "retired",
                "the race ran"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events_on(&conn, "cartridge", cart), 0);
        }

        #[test]
        fn compact_finish_refuses_when_the_other_copy_went_before_the_commit() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            let run = crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true);
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let msg = run
                .expect_err("both last copies retired: the floor must be read again")
                .to_string();
            assert_says_what_changed(&msg);
            assert_eq!(
                status_of(&conn, "volumes", other),
                "retired",
                "the race ran"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events_on(&conn, "volume", a), 0);
        }

        /// The control: with nothing changed between the prompt and the
        /// commit, each command commits exactly as before.
        #[test]
        fn with_no_change_before_the_commit_each_command_commits_as_before() {
            let (conn, _db, a, other, cart, _tmp) = world();
            volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "volumes", other), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            assert_eq!(events_on(&conn, "volume", a), 1);

            let (conn, _db, a, _, cart, _tmp) = world();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");

            let (conn, _db, a, _, cart, _tmp) = world();
            cartridge_mark_erased(&conn, "BC-RET", true, Globals::default()).unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "erased");
            assert_eq!(status_of(&conn, "cartridges", cart), "available");

            let (conn, _db, a, _, cart, _tmp) = world();
            crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
        }
    }

    /// ADR-0012 item 331, "Restate every write": each R3 write is `… WHERE
    /// id = ? AND status = <the status read>`, and refuses, exit 2, when no
    /// row changed, nothing written. Each race changes, on a second
    /// connection between the question and the commit, the status of a row
    /// the command writes, in a way the floor read again at the commit (item
    /// 323) does not catch: the refusal is the row's, not the floor's.
    pub(crate) mod every_write_restates_the_status_it_read {
        use super::floor_read_again::{events_on, status_of, world};
        use super::*;
        use crate::cli::snapshot::command_tests::every_write_restates_the_status_it_read::snapshot_status;

        /// Between the question and the commit: `sql` on a second
        /// connection to the catalog file, which must change a row.
        pub(crate) fn before_the_commit_run(db_file: &Path, sql: &'static str) {
            let db_file = db_file.to_path_buf();
            BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    let changed = other.execute(sql, []).unwrap();
                    assert!(changed >= 1, "the race ran: {sql}");
                }));
            });
        }

        /// Between the question and the commit: `step` with a second
        /// connection to the catalog file, as another terminal would run a
        /// command.
        pub(crate) fn before_the_commit_on_another_connection(
            db_file: &Path,
            step: impl FnOnce(&Connection) + 'static,
        ) {
            let db_file = db_file.to_path_buf();
            BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    step(&other);
                }));
            });
        }

        pub(crate) fn take_the_hook() {
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
        }

        pub(crate) fn events(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap()
        }

        pub(crate) fn events_by_action(conn: &Connection, action: &str) -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM events WHERE action = ?1",
                params![action],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The refusal: the act, that the row changed since the question was
        /// answered, the row and the two statuses, and that nothing was
        /// changed; never the floor's words.
        pub(crate) fn assert_the_row_changed(
            msg: &str,
            act: &str,
            row: &str,
            read: &str,
            found: &str,
        ) {
            assert!(
                msg.starts_with(&format!(
                    "cannot {act}: the row changed since the question was answered. {row} (the "
                )),
                "{msg}"
            );
            assert!(
                msg.contains(&format!("was read as {read} and is {found} now")),
                "{msg}"
            );
            assert!(msg.ends_with("Nothing was changed."), "{msg}");
            assert!(!msg.contains("LAST eligible copy"), "not the floor: {msg}");
        }

        /// The exit code `main` gives the refusal, under `--json` (its
        /// document pinned where a test asks for it).
        pub(crate) fn exit_code_of(argv: &[&str], err: TapectlError) -> i32 {
            super::as_main_reports_it(argv, err).0
        }

        #[test]
        fn volume_retire_refuses_when_its_volume_changed_before_the_commit() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            take_the_hook();
            let err = run.expect_err("L6-A changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "retire volume \"L6-A\"",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            assert_eq!(status_of(&conn, "volumes", other), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events_on(&conn, "volume", a), 0, "no audit row");
            assert_eq!(events_on(&conn, "cartridge", cart), 0);
            assert_eq!(
                exit_code_of(&["tapectl", "--json", "volume", "retire", "L6-A"], err),
                2
            );
        }

        /// The new refusal's `--json` document: no payload of its own, so
        /// `main`'s `{error, exit_code}`, the refusal its `error`, exit 2.
        #[test]
        fn volume_retire_refusal_under_json_is_pinned() {
            let (conn, db_file, a, _, _, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    json: true,
                    yes: true,
                    ..Globals::default()
                },
            );
            take_the_hook();
            let err = run.expect_err("L6-A changed: the write matches nothing");
            let reason = err.to_string();
            let (code, payload, document) = super::as_main_reports_it(
                &["tapectl", "--json", "--yes", "volume", "retire", "L6-A"],
                err,
            );
            assert_eq!(code, crate::error::EXIT_ERROR);
            assert_eq!(code, 2);
            assert!(payload.is_none(), "{payload:?}");
            assert_eq!(super::json_keys(&document), ["error", "exit_code"]);
            assert_eq!(document["exit_code"], 2);
            let said = document["error"].as_str().expect("the error is text");
            assert!(said.contains(&reason), "{said}");
            assert_eq!(status_of(&conn, "volumes", a), "active");
            assert_eq!(events_on(&conn, "volume", a), 0);
        }

        #[test]
        fn cartridge_retire_refuses_when_its_cartridge_or_a_volume_changed() {
            // The cartridge's own row.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE cartridges SET status = 'pending_erase' WHERE barcode = 'BC-RET'",
            );
            let run = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            take_the_hook();
            let err = run.expect_err("BC-RET changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "retire cartridge \"BC-RET\" permanently",
                "cartridge \"BC-RET\"",
                "in_use",
                "pending_erase",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(events(&conn), 0);
            assert_eq!(
                exit_code_of(&["tapectl", "--json", "cartridge", "retire", "BC-RET"], err),
                2
            );

            // A volume's, written after the cartridge, its note and its
            // event: all three rolled back with it.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            take_the_hook();
            let msg = run.expect_err("L6-A changed").to_string();
            assert_the_row_changed(
                &msg,
                "retire cartridge \"BC-RET\" permanently",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            let notes: Option<String> = conn
                .query_row("SELECT notes FROM cartridges WHERE id = ?1", [cart], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(notes, None, "the note is rolled back");
            assert_eq!(events(&conn), 0, "the cartridge's event is rolled back");
        }

        #[test]
        fn cartridge_mark_erased_refuses_when_its_cartridge_or_a_volume_changed() {
            let open_mounts = |conn: &Connection, cart: i64| -> i64 {
                conn.query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                    [cart],
                    |r| r.get(0),
                )
                .unwrap()
            };
            // The cartridge's own row.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE cartridges SET status = 'pending_erase' WHERE barcode = 'BC-RET'",
            );
            let run = cartridge_mark_erased(&conn, "BC-RET", true, Globals::default());
            take_the_hook();
            let err = run.expect_err("BC-RET changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "mark cartridge \"BC-RET\" erased",
                "cartridge \"BC-RET\"",
                "in_use",
                "pending_erase",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(open_mounts(&conn, cart), 1);
            assert_eq!(events(&conn), 0);
            assert_eq!(
                exit_code_of(
                    &[
                        "tapectl",
                        "--json",
                        "cartridge",
                        "mark-erased",
                        "BC-RET",
                        "--force"
                    ],
                    err
                ),
                2
            );

            // A volume's, written after the cartridge and the mount.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = cartridge_mark_erased(&conn, "BC-RET", true, Globals::default());
            take_the_hook();
            let msg = run.expect_err("L6-A changed").to_string();
            assert_the_row_changed(
                &msg,
                "mark cartridge \"BC-RET\" erased",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            assert_eq!(open_mounts(&conn, cart), 1, "the mount stays open");
            assert_eq!(events(&conn), 0);
        }

        #[test]
        fn compact_finish_refuses_when_its_volume_changed_before_the_commit() {
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true);
            take_the_hook();
            let err = run.expect_err("L6-A changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "retire volume \"L6-A\" (compact-finish)",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events(&conn), 0);
            assert_eq!(
                exit_code_of(
                    &["tapectl", "--json", "volume", "compact-finish", "L6-A"],
                    err
                ),
                2
            );
        }

        /// `volume unretire` reads its plan again inside the IMMEDIATE
        /// transaction before its restated writes, so a race before the
        /// commit is refused by that reading ("is not retired"), nothing
        /// written; the restated writes behind it are the second guard.
        #[test]
        fn volume_unretire_refuses_when_its_volume_changed_before_the_commit() {
            let (conn, db_file, a, _, cart, _tmp) = world();
            volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            let events_before = events(&conn);
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'sealed' WHERE label = 'L6-A'",
            );
            let run = volume_unretire(&conn, "L6-A", Globals::default());
            take_the_hook();
            let err = run.expect_err("L6-A is no longer retired");
            let msg = err.to_string();
            assert!(
                msg.contains("is not retired (status: sealed)") && msg.contains("Nothing was"),
                "{msg}"
            );
            assert_eq!(status_of(&conn, "volumes", a), "sealed", "the race ran");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            assert_eq!(events(&conn), events_before, "no audit row");
            assert_eq!(
                exit_code_of(&["tapectl", "--json", "volume", "unretire", "L6-A"], err),
                2
            );
        }

        #[test]
        fn cartridge_unretire_refuses_when_its_cartridge_or_a_volume_changed() {
            let retired = || {
                let (conn, db_file, a, _, cart, tmp) = world();
                cartridge_retire(
                    &conn,
                    &Config::default(),
                    "BC-RET",
                    None,
                    false,
                    Globals {
                        yes: true,
                        ..Globals::default()
                    },
                )
                .unwrap();
                (conn, db_file, a, cart, tmp)
            };
            // Another `cartridge unretire` at the same time: since ADR-0012
            // item 339 (DELTA-2) each takes the session lock of every volume
            // mounted on the cartridge and holds it through its commit, so
            // the other is refused, exit 75, and this one commits.
            let (conn, db_file, a, cart, _tmp) = retired();
            before_the_commit_on_another_connection(&db_file, |other| {
                let busy = cartridge_unretire(other, "BC-RET", Globals::default())
                    .expect_err("the other unretire waits for the lock");
                assert!(
                    matches!(busy, TapectlError::VolumeBusy { .. }),
                    "the volume's lock refuses it: {busy}"
                );
            });
            let run = cartridge_unretire(&conn, "BC-RET", Globals::default());
            take_the_hook();
            run.expect("this one holds the locks and commits");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(
                events_by_action(&conn, "unretired"),
                2,
                "this one's two rows (cartridge, volume) only"
            );

            // The cartridge's own row, changed by a writer that takes no
            // volume lock.
            let (conn, db_file, a, cart, _tmp) = retired();
            let events_before = events(&conn);
            before_the_commit_run(
                &db_file,
                "UPDATE cartridges SET status = 'in_use' WHERE barcode = 'BC-RET'",
            );
            let run = cartridge_unretire(&conn, "BC-RET", Globals::default());
            take_the_hook();
            let err = run.expect_err("BC-RET changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "unretire cartridge \"BC-RET\"",
                "cartridge \"BC-RET\"",
                "retired_permanent",
                "in_use",
            );
            assert_eq!(
                status_of(&conn, "cartridges", cart),
                "in_use",
                "the other's"
            );
            assert_eq!(status_of(&conn, "volumes", a), "retired", "untouched");
            assert_eq!(events(&conn), events_before, "no audit row");
            assert_eq!(
                exit_code_of(
                    &["tapectl", "--json", "cartridge", "unretire", "BC-RET"],
                    err
                ),
                2
            );

            // A volume's, written after the cartridge's.
            let (conn, db_file, a, cart, _tmp) = retired();
            let events_before = events(&conn);
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'erased' WHERE label = 'L6-A'",
            );
            let run = cartridge_unretire(&conn, "BC-RET", Globals::default());
            take_the_hook();
            let msg = run.expect_err("L6-A changed").to_string();
            assert_the_row_changed(
                &msg,
                "unretire cartridge \"BC-RET\"",
                "volume \"L6-A\"",
                "retired",
                "erased",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", a), "erased", "the race ran");
            assert_eq!(events(&conn), events_before);
        }

        /// The control: with a change before the commit that leaves every
        /// status the commands read as it was (another table's row, on
        /// another connection), each command commits as before.
        #[test]
        fn with_the_statuses_unchanged_at_the_commit_each_command_commits() {
            let unrelated = "UPDATE tenants SET status = 'active'";

            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            before_the_commit_run(&db_file, unrelated);
            volume_unretire(&conn, "L6-A", Globals::default()).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");

            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            before_the_commit_run(&db_file, unrelated);
            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");

            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            cartridge_mark_erased(&conn, "BC-RET", true, Globals::default()).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "cartridges", cart), "available");
            assert_eq!(status_of(&conn, "volumes", a), "erased");

            let (conn, db_file, a, _, _, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "volumes", a), "retired");

            let (conn, db_file, _, _, _, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            unit_mark_tape_only(&conn, &Config::default(), "unitA", true, false).unwrap();
            take_the_hook();
            assert_eq!(status_of_unit(&conn, "unitA"), "tape_only");
            before_the_commit_run(&db_file, unrelated);
            snapshot_mark_reclaimable(
                &conn,
                &Config::default(),
                "unitA",
                1,
                true,
                Globals::default(),
            )
            .unwrap();
            take_the_hook();
            assert_eq!(snapshot_status(&conn), "reclaimable");
            before_the_commit_run(&db_file, unrelated);
            snapshot_purge(&conn, "unitA", 1, false).unwrap();
            take_the_hook();
            assert_eq!(snapshot_status(&conn), "purged");
        }
    }

    mod volume_retire_frees_its_cartridge {
        use super::*;

        /// `L6-CART` on cartridge `BC-FREE` (in_use, open mount), with
        /// another sealed copy of its unit elsewhere so retirement needs no
        /// consent gate.
        fn setup() -> (Connection, i64, i64) {
            let (conn, vol_id) =
                super::volume_retire_consent::setup_volume_with_one_unit("L6-CART", true);
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC-FREE', 'LTO-6', 2500000000000, 'in_use')",
                [],
            )
            .unwrap();
            let cart_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cart_id, vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        fn cartridge_status(conn: &Connection, id: i64) -> String {
            conn.query_row(
                "SELECT status FROM cartridges WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// Mount a second volume with `status` on the same cartridge.
        fn add_volume_on(conn: &Connection, cart_id: i64, label: &str, status: &str) -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2)",
                params![label, status],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cart_id, id],
            )
            .unwrap();
            id
        }

        /// The headline: the last live volume goes, the cartridge follows.
        #[test]
        fn retiring_the_last_live_volume_moves_the_cartridge_to_pending_erase() {
            let (conn, cart_id, _) = setup();
            volume_retire(&conn, &Config::default(), "L6-CART", Globals::default()).unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "pending_erase");

            // With an event, so the lifecycle is auditable rather than a
            // status that changed by itself.
            let events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events
                     WHERE entity_type = 'cartridge' AND entity_id = ?1
                       AND new_value = 'pending_erase'",
                    params![cart_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(events, 1, "the cartridge status change must be logged");
        }

        /// The mount stays OPEN: the bytes are still physically on the tape
        /// until someone erases it, and `cartridge mark-erased` is the step
        /// that says otherwise (ADR-0011).
        #[test]
        fn the_mount_is_left_open_for_mark_erased_to_close() {
            let (conn, cart_id, vol_id) = setup();
            volume_retire(&conn, &Config::default(), "L6-CART", Globals::default()).unwrap();
            let open: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND volume_id = ?2 AND unmounted_at IS NULL",
                    params![cart_id, vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(open, 1);
        }

        /// Another live volume remains: the cartridge still holds data
        /// someone could restore from, and nothing about it has changed.
        #[test]
        fn another_live_volume_on_the_cartridge_leaves_it_in_use() {
            let (conn, cart_id, _) = setup();
            add_volume_on(&conn, cart_id, "L6-OTHER", "sealed");
            volume_retire(&conn, &Config::default(), "L6-CART", Globals::default()).unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "in_use");
        }

        /// A volume that is already retired/erased is NOT live, so it does
        /// not hold the cartridge hostage — `coverage::in_service` is the
        /// predicate, not "is there any row".
        #[test]
        fn an_already_retired_neighbour_does_not_hold_the_cartridge() {
            let (conn, cart_id, _) = setup();
            add_volume_on(&conn, cart_id, "L6-DEAD", "retired");
            volume_retire(&conn, &Config::default(), "L6-CART", Globals::default()).unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "pending_erase");
        }

        /// `cartridge unretire` is the ONLY exit from `retired_permanent`
        /// (ADR-0011, corrected 2026-09-14) — "the operator saying they
        /// were wrong about the medium". Retiring a volume is not that
        /// statement and must not quietly undo a condemnation.
        #[test]
        fn a_retired_permanent_cartridge_is_never_reopened() {
            let (conn, cart_id, _) = setup();
            conn.execute(
                "UPDATE cartridges SET status = 'retired_permanent' WHERE id = ?1",
                params![cart_id],
            )
            .unwrap();
            volume_retire(&conn, &Config::default(), "L6-CART", Globals::default()).unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "retired_permanent");
        }

        /// A volume bound to nothing (pre-ADR-0010, or a drive with no
        /// readable medium serial) retires exactly as before.
        #[test]
        fn an_unbound_volume_retires_with_no_cartridge_to_free() {
            let (conn, vol_id) =
                super::volume_retire_consent::setup_volume_with_one_unit("L6-LOOSE", true);
            volume_retire(&conn, &Config::default(), "L6-LOOSE", Globals::default()).unwrap();
            let status: String = conn
                .query_row(
                    "SELECT status FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "retired");
        }

        /// `--dry-run` reports and changes nothing — including the
        /// cartridge, which is the half a new writer could easily forget.
        #[test]
        fn dry_run_does_not_free_the_cartridge() {
            let (conn, cart_id, _) = setup();
            volume_retire(
                &conn,
                &Config::default(),
                "L6-CART",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "in_use");
        }
    }

    mod cartridge_retire {
        use super::*;

        /// A `retirable` cartridge holding volume `L6-CART` (via an open
        /// `cartridge_volumes` mount) that carries `unitA`'s only completed
        /// write, plus — when `with_other_copy` — a second sealed volume on
        /// no cartridge carrying the same stage set. Returns
        /// (conn, cartridge_id, volume_id).
        /// `pub(super)` since issue #163: `cartridge_unretire`'s tests
        /// reuse this exact shape (retire it for real, then unretire it),
        /// rather than a second hand-seeded double that could drift.
        pub(super) fn setup(with_other_copy: bool) -> (Connection, i64, i64) {
            let (conn, vol_id) = super::volume_retire_consent::setup_volume_with_one_unit(
                "L6-CART",
                with_other_copy,
            );
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC-RET', 'LTO-6', 2500000000000, 'in_use')",
                [],
            )
            .unwrap();
            let cart_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cart_id, vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The headline: `retired_permanent` finally has a writer, and the
        /// volume on the cartridge is retired with it — without which
        /// ADR-0011's own justification for the Tier-2 gate ("removes a
        /// physical copy from every coverage count that policy computes")
        /// would be false, since every coverage count is a
        /// `volumes.status` predicate.
        #[test]
        fn retire_writes_the_status_and_retires_the_volume_on_it() {
            let (conn, cart_id, vol_id) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes must satisfy the gate");

            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "a volume on a permanently retired medium must stop counting as coverage"
            );
        }

        /// The `cartridge_volumes` mount stays OPEN: the volume is still
        /// physically on the cartridge. `cartridge mark-erased` closes it,
        /// because that is when the bytes actually go.
        #[test]
        fn retire_leaves_the_mount_open_because_the_bytes_are_still_there() {
            let (conn, cart_id, _) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let open: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                    params![cart_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(open, 1);
        }

        /// ADR-0008's non-hanging requirement, the half that matters most:
        /// a non-interactive session with no `--yes`/`--force` REFUSES
        /// rather than blocking on a prompt nobody can answer.
        #[test]
        fn non_interactive_without_consent_refuses_and_changes_nothing() {
            let (conn, cart_id, vol_id) = setup(false);
            // assume_yes=false, force=false. `confirm()` asks
            // `consent::stdin_is_terminal()`, which is false in a test build
            // whatever stdin is (cargo test does not capture stdin) -- and
            // `cli::consent`'s own tests prove that branch never reads.
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals::default(),
            )
            .expect_err("no consent in a non-interactive session must refuse");
            assert!(err.to_string().contains("refused"), "got: {err}");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "active",
                "a refused retirement must not retire the volume either"
            );
        }

        /// Tier 2, and the fixture is one for a reason worth stating
        /// (issue #147): the volume on this cartridge is `active`, never
        /// sealed, so under ADR-0012 it counts for nothing and retiring the
        /// cartridge REMOVES nothing. `--force` waives a Tier-2 prompt;
        /// `tier3_is_not_defeated_by_force` below proves it waives nothing
        /// when the cartridge actually carries the last copy.
        #[test]
        fn force_overrides_when_the_retirement_removes_nothing() {
            let (conn, cart_id, _) = setup(false);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals::default(),
            )
            .expect("--force must override a zero-copy impact");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
        }

        // ── ADR-0008 Tier 3, restored (ADR-0012, issue #147) ──

        /// `setup` with the cartridge's volume SEALED, so retiring the
        /// cartridge really does remove the catalog's last eligible copy of
        /// `unitA`'s current v1. ADR-0011's own justification for gating
        /// this command is that it "removes a physical copy from every
        /// coverage count that policy computes" — which is exactly the
        /// thing ADR-0008 puts an absolute floor under.
        fn setup_sealed_cartridge() -> (Connection, i64, i64) {
            let (conn, cart_id, vol_id) = setup(false);
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        #[test]
        fn tier3_refuses_when_the_cartridge_holds_the_last_eligible_copy() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals::default(),
            )
            .expect_err("the last eligible copy of a live version must be refused");
            assert!(err.to_string().contains("LAST eligible copy"), "got: {err}");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "sealed");
        }

        /// Neither `--force` nor `--yes` reaches the floor. Both are passed
        /// here because `cartridge_retire` ORs them into one waiver, and a
        /// waiver is precisely what Tier 3 does not accept.
        #[test]
        fn tier3_is_not_defeated_by_force() {
            let (conn, cart_id, _) = setup_sealed_cartridge();
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("no flag may defeat ADR-0008 Tier 3");
            assert!(
                err.to_string().contains("no --force for this"),
                "got: {err}"
            );
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
        }

        /// The refusal must name the VOLUME to copy off, not the cartridge:
        /// `volume read-slices` takes a volume label.
        #[test]
        fn tier3_refusal_names_the_volume_not_the_cartridge() {
            let (conn, _, _) = setup_sealed_cartridge();
            let msg = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("must refuse")
            .to_string();
            assert!(
                msg.contains("tapectl volume read-slices unitA --from L6-CART"),
                "recovery must name the volume: {msg}"
            );
        }

        /// The other direction: a quarantined volume on the cartridge
        /// counts for nothing, so retiring the cartridge removes nothing
        /// and the floor must stay out of the way.
        #[test]
        fn tier3_does_not_fire_for_a_quarantined_volume_on_the_cartridge() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            // Issue #242: quarantine is a condition now, not a status move.
            conn.execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals::default(),
            )
            .expect("a quarantined volume removes nothing; this must stay Tier 2");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
        }

        /// `--dry-run` still reports before any gate, floor included.
        #[test]
        fn tier3_dry_run_still_reports_and_changes_nothing() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run reports, it does not gate");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "sealed");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup(false);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed before any consent gate");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "active");
            let events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'retired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(events, 0);
        }

        /// The reason APPENDS. A retirement reason silently replacing an
        /// earlier maintenance note is how the one fact that explains a
        /// dead cartridge gets lost.
        #[test]
        fn reason_appends_to_notes_and_never_overwrites() {
            let (conn, _, _) = setup(true);
            conn.execute(
                "UPDATE cartridges SET notes = 'bought 2019' WHERE barcode = 'BC-RET'",
                [],
            )
            .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("read errors on 3 consecutive verifies"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let notes: String = conn
                .query_row(
                    "SELECT notes FROM cartridges WHERE barcode = 'BC-RET'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(notes.starts_with("bought 2019"), "got: {notes}");
            assert!(notes.contains("read errors on 3 consecutive verifies"));
        }

        /// A cartridge with no notes at all gets the reason as the whole
        /// note, not a stray leading newline.
        #[test]
        fn reason_on_an_empty_note_does_not_lead_with_a_newline() {
            let (conn, _, _) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let notes: String = conn
                .query_row(
                    "SELECT notes FROM cartridges WHERE barcode = 'BC-RET'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!notes.starts_with('\n'), "got: {notes:?}");
            assert!(notes.contains("worn"));
        }

        /// Re-retiring is a no-op, not a second event and not a second
        /// notes line.
        #[test]
        fn retiring_an_already_retired_cartridge_changes_nothing() {
            let (conn, _, _) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let before: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn again"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("a second retire is a no-op, not an error");
            let after: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(before, after);
            let notes: String = conn
                .query_row(
                    "SELECT notes FROM cartridges WHERE barcode = 'BC-RET'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!notes.contains("worn again"));
        }

        #[test]
        fn an_unknown_barcode_says_so() {
            let (conn, _, _) = setup(true);
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "NOPE",
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("NOPE"));
        }
    }

    /// Issue #163 / ADR-0012's consequences bullet: `cartridge unretire`
    /// reverses `cartridge retire`, recovering the prior statuses from the
    /// `events` audit trail that `cartridge_retire` already writes, rather
    /// than a new column.
    mod cartridge_unretire {
        use super::*;

        /// A retired cartridge `BC-RET` holding volume `L6-CART`, produced
        /// by actually calling `cartridge_retire` first -- so the `events`
        /// rows this command reads are the real ones that function writes,
        /// not hand-seeded doubles. Before retirement: cartridge `in_use`,
        /// volume `active` (see `cartridge_retire::setup`).
        fn setup_retired() -> (Connection, i64, i64) {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes must satisfy the gate");
            (conn, cart_id, vol_id)
        }

        fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The headline: both the cartridge and the volume retired with it
        /// come back to exactly what they were before `cartridge retire`
        /// touched them.
        #[test]
        fn unretire_restores_the_cartridge_and_volume_prior_statuses() {
            let (conn, cart_id, vol_id) = setup_retired();
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "in_use",
                "the cartridge was in_use before cartridge_retire touched it"
            );
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "active",
                "the volume was active before cartridge_retire touched it"
            );
        }

        /// The reversal is itself auditable: `events` gains rows that read
        /// forwards (`unretired`, old = retired-family value, new =
        /// recovered value), not just a status that changed by itself.
        #[test]
        fn unretire_logs_reversal_events_for_the_cartridge_and_the_volume() {
            let (conn, cart_id, vol_id) = setup_retired();
            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            let (action, old_value, new_value): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'cartridge' AND entity_id = ?1
                     ORDER BY id DESC LIMIT 1",
                    params![cart_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(action, "unretired");
            assert_eq!(old_value.as_deref(), Some("retired_permanent"));
            assert_eq!(new_value.as_deref(), Some("in_use"));

            let (v_action, v_old, v_new): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1
                     ORDER BY id DESC LIMIT 1",
                    params![vol_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(v_action, "unretired");
            assert_eq!(v_old.as_deref(), Some("retired"));
            assert_eq!(v_new.as_deref(), Some("active"));
        }

        /// Tier 1 under ADR-0008: refuses outright, naming the cartridge's
        /// ACTUAL status, rather than silently doing nothing or guessing.
        #[test]
        fn unretire_on_a_non_retired_cartridge_refuses_naming_the_status() {
            let (conn, _cart_id, _vol_id) = super::cartridge_retire::setup(true);
            let err = cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("in_use"), "must name the actual status: {msg}");
            assert!(msg.contains("BC-RET"));
        }

        /// The honest-partial-restore case (issue #163 item 3): a catalog
        /// rebuilt from tape since the retirement has no `events` history
        /// at all. The cartridge falls back to its ordinary pre-retirement
        /// state (`available`) rather than a guessed one, and the volume
        /// -- with no recoverable event either -- is left exactly as it
        /// is, not resurrected on a guess.
        #[test]
        fn unretire_with_events_removed_restores_available_and_leaves_the_volume() {
            let (conn, cart_id, vol_id) = setup_retired();
            conn.execute("DELETE FROM events", []).unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).expect(
                "a missing history must not be an error -- it is an honest partial restore",
            );

            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "available",
                "no recoverable event -- falls back to the ordinary pre-retirement state"
            );
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "left alone: no recoverable event means no guessed status"
            );
        }

        /// ADR-0012 item 339 (RV-3): `cartridge unretire` refuses a volume
        /// whose cartridge a `cartridge erase` began on after the volume's
        /// retirement and never recorded, as `volume unretire` does, and
        /// changes nothing. An erase that refused before it wrote does not
        /// block it (the positive control).
        #[test]
        fn an_erase_that_began_after_the_retirement_and_was_not_recorded_refuses_it() {
            use super::volume_unretire_inverse::{erase_contact, ERASE_BEGAN};
            let (conn, cart_id, vol_id) = setup_retired();
            erase_contact(&conn, cart_id, "+0 seconds", true, true);
            let events_before: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            for dry_run in [true, false] {
                let err = cartridge_unretire(
                    &conn,
                    "BC-RET",
                    Globals {
                        dry_run,
                        ..Globals::default()
                    },
                )
                .expect_err("the tape may be partly erased");
                let text = err.to_string();
                assert!(
                    text.contains(ERASE_BEGAN)
                        && text.contains("volume \"L6-CART\"")
                        && text.contains("Nothing was changed"),
                    "{text}"
                );
            }
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");
            let events_after: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(events_after, events_before, "no audit row");

            // Positive control: the same, the erase having refused before it
            // wrote.
            let (conn, cart_id, vol_id) = setup_retired();
            erase_contact(&conn, cart_id, "+0 seconds", true, false);
            cartridge_unretire(&conn, "BC-RET", Globals::default()).expect("nothing was written");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "active");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup_retired();
            cartridge_unretire(
                &conn,
                "BC-RET",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");
            let unretired_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'unretired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(unretired_events, 0, "dry-run must not write an audit event");
        }

        /// The recovered-quarantine branch (issue #250) adds a SECOND write
        /// on the real-run path -- `observed_condition` plus its own
        /// `unretired` event -- alongside the existing `status` write.
        /// `dry_run_mutates_nothing` above never seeds a legacy
        /// `'quarantined'` old_value, so nothing pinned that this second
        /// write is ALSO gated by `dry_run`'s early return. A refactor that
        /// hoisted it above that check would pass every other test here.
        #[test]
        fn dry_run_mutates_nothing_for_a_recovered_quarantine_case() {
            let (conn, cart_id, vol_id) = setup_retired();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("sealed"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(
                &conn,
                "BC-RET",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");

            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                condition, "ok",
                "dry-run must not recover the condition either"
            );
            let unretired_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'unretired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(unretired_events, 0, "dry-run must not write an audit event");
        }

        #[test]
        fn an_unknown_barcode_says_so() {
            let conn = crate::db::open_memory().unwrap();
            let err = cartridge_unretire(&conn, "NOPE", Globals::default()).unwrap_err();
            assert!(err.to_string().contains("NOPE"));
        }

        /// A volume that was independently `retired` (e.g. via `volume
        /// retire`) BEFORE the cartridge was retired has its own
        /// `retired -> retired` event from `cartridge_retire` (which does
        /// not skip already-retired volumes). Unretiring the cartridge
        /// must restore it to `retired`, not resurrect it into whatever
        /// came before that independent retirement.
        #[test]
        fn a_volume_already_retired_before_the_cartridge_stays_retired() {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(true);
            conn.execute(
                "UPDATE volumes SET status = 'retired' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "in_use",
                "the cartridge's own history is unaffected by the volume's"
            );
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "the volume's most recent 'retired' event says retired -> retired"
            );
        }

        /// Issue #250. Migration 017 removed `'quarantined'` from
        /// `volumes.status`'s CHECK, but pre-017 code (this exact command's
        /// own `cartridge_retire`, whose own logging loop records
        /// `old_value = prior` for EVERY mounted volume with no filter) can
        /// legally have left an `events` row recording `action = 'retired',
        /// field = 'status', old_value = 'quarantined'` for a volume that
        /// was `retired` -- NOT `'quarantined'` -- by the time 017 ran, so
        /// 017's own data migration never touched it (017 only rewrites
        /// rows whose status IS `'quarantined'` at migration time). The
        /// quarantine fact then survives ONLY in this trail entry. This
        /// seeds exactly that legacy shape directly against `events`
        /// (`events.old_value` is unconstrained TEXT, so nothing on
        /// today's schema stops it holding a value the CURRENT
        /// `volumes.status` CHECK no longer admits) via a real
        /// `cartridge_retire` call plus one extra `events` row for the
        /// transition INTO quarantine, never a hand-set `status =
        /// 'quarantined'` -- the CHECK makes that route unreachable now,
        /// which is the whole point.
        ///
        /// This is the CONTROL, run against the unfixed reader (no legal-
        /// set filter): `cartridge_unretire` must panic on the CHECK
        /// violation, not on some unrelated fixture mistake. It is written
        /// as the FIXED behavior on purpose (`.expect(...)`, then asserts
        /// on the recovered status/condition/events) so the exact same
        /// test source proves red before the fix and green after it --
        /// against unfixed code, `.expect` panics and the panic message
        /// carries the CHECK error itself.
        #[test]
        fn a_legacy_quarantined_old_value_restores_the_pre_quarantine_status_and_recovers_the_condition(
        ) {
            let (conn, cart_id, vol_id) = setup_retired();
            // The verify path's shape (`quarantine_on_medium_evidence`,
            // pre-017): an OLDER event recording the transition INTO
            // quarantine, `sealed -> quarantined`.
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("sealed"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            // The legacy shape itself: `cartridge_retire`'s pre-017
            // unconditional logging of `old_value = prior` overwrites the
            // real `setup_retired()` event (higher `id`, so `ORDER BY id
            // DESC` sees this one) with `old_value = 'quarantined'`.
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).expect(
                "a recovered 'quarantined' old_value must never be written back to \
                 volumes.status -- if this panics, read the panic message for \
                 'CHECK constraint failed'",
            );

            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "sealed",
                "the pre-quarantine status recovered from the INTO-quarantine event"
            );
            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "in_use",
                "the cartridge side of this reversal is unaffected by the volume's legacy shape"
            );
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                condition, "quarantined",
                "the quarantine fact must be recovered into observed_condition, not dropped"
            );

            let (s_action, s_old, s_new): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1 AND field = 'status'
                     ORDER BY id DESC LIMIT 1",
                    params![vol_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(s_action, "unretired");
            assert_eq!(s_old.as_deref(), Some("retired"));
            assert_eq!(s_new.as_deref(), Some("sealed"));

            let (c_action, c_old, c_new): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1
                       AND field = 'observed_condition'
                     ORDER BY id DESC LIMIT 1",
                    params![vol_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(c_action, "unretired");
            assert_eq!(
                c_old.as_deref(),
                Some("ok"),
                "the logged old_value must be the volume's true prior condition"
            );
            assert_eq!(c_new.as_deref(), Some("quarantined"));
        }

        /// The write-path-writer shape (issue #250 / migration 017's
        /// header): a `'quarantined'` old_value with NO recorded
        /// transition INTO quarantine at all. `session.rs`'s three
        /// write-path quarantine writers fire mid-session, before `seal`,
        /// and log no event -- pre-017 exactly as post-017. 017's own
        /// header gives this shape its documented fallback,
        /// `'initialized'`, and the same reasoning holds here:
        /// `observed_condition`, not `status`, is what blocks the write
        /// path, so `'initialized'` does not silently become writable
        /// again.
        #[test]
        fn a_legacy_quarantined_old_value_with_no_into_quarantine_event_falls_back_to_initialized()
        {
            let (conn, _cart_id, vol_id) = setup_retired();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default())
                .expect("must recover via the documented fallback, not hit the CHECK");

            assert_eq!(status_of(&conn, "volumes", vol_id), "initialized");
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(condition, "quarantined");
        }

        /// A second, MORE RECENT quarantine round-trip
        /// (`'quarantined' -> 'quarantined'`, migration 017's own header
        /// names this exact self-loop as legal pre-017 -- a verify against
        /// an already-quarantined tape) must not be mistaken for the real
        /// pre-quarantine status: the legal-set filter on the
        /// INTO-quarantine lookup must skip over it to the older, genuinely
        /// legal transition.
        #[test]
        fn a_quarantined_to_quarantined_self_loop_is_skipped_for_the_older_legal_transition() {
            let (conn, _cart_id, vol_id) = setup_retired();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("sealed"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("quarantined"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "sealed",
                "must skip the illegal 'quarantined' self-loop and land on the real prior status"
            );
        }

        /// A hand-edited or otherwise unrecognized `old_value` -- neither a
        /// legal status nor `'quarantined'` -- earns no guess and no
        /// invented quarantine fact: same honest treatment as a missing
        /// event.
        #[test]
        fn a_hand_edited_unrecognized_old_value_is_left_alone_not_treated_as_quarantine() {
            let (conn, cart_id, vol_id) = setup_retired();
            conn.execute(
                "UPDATE events SET old_value = 'bogus'
                 WHERE entity_type = 'volume' AND entity_id = ?1
                   AND action = 'retired' AND field = 'status'",
                params![vol_id],
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "left alone -- a garbage value is not assumed to mean quarantine"
            );
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                condition, "ok",
                "no invented quarantine fact from a garbage value"
            );
            let observed_condition_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE field = 'observed_condition'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(observed_condition_events, 0);
        }
    }

    /// Issue #38/H12: `cartridge_mark_erased`'s ADR-0008 Tier-2 lifecycle
    /// gate, plus the volume -> 'erased' transition (Change 5). Same
    /// no-real-stdin discipline as `volume_retire_consent` above: every
    /// test either avoids the gate (already `pending_erase`) or bypasses
    /// it via `force`/`assume_yes` (both short-circuit before stdin).
    mod cartridge_mark_erased_consent {
        use super::*;

        /// A cartridge in `status`, optionally with a volume currently
        /// mounted on it (`cartridge_volumes.unmounted_at IS NULL`).
        /// Returns (conn, cartridge_id, mounted_volume_id).
        fn setup_cartridge(status: &str, mount_volume: bool) -> (Connection, i64, Option<i64>) {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC001', 'LTO-6', 2500000000000, ?1)",
                params![status],
            )
            .unwrap();
            let cart_id = conn.last_insert_rowid();

            let vol_id = if mount_volume {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                     VALUES ('L6-MOUNTED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [],
                )
                .unwrap();
                let vid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                    params![cart_id, vid],
                )
                .unwrap();
                Some(vid)
            } else {
                None
            };

            (conn, cart_id, vol_id)
        }

        fn cartridge_status(conn: &Connection, id: i64) -> String {
            conn.query_row(
                "SELECT status FROM cartridges WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        fn volume_status(conn: &Connection, id: i64) -> String {
            conn.query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        #[test]
        fn pending_erase_proceeds_without_consent_and_moves_the_volume_to_erased() {
            // Safe with force=false, assume_yes=false: the cartridge is
            // already pending_erase (the expected end of the retire ->
            // erase -> mark-erased lifecycle), so the gate is never
            // reached.
            let (conn, cart_id, vol_id) = setup_cartridge("pending_erase", true);
            cartridge_mark_erased(&conn, "BC001", false, Globals::default())
                .expect("pending_erase must mark-erased without any consent gate");

            assert_eq!(cartridge_status(&conn, cart_id), "available");
            assert_eq!(
                volume_status(&conn, vol_id.unwrap()),
                "erased",
                "the volume that was mounted on this cartridge must move to erased"
            );
        }

        /// #606 R-2: marking a cartridge erased moves each mounted volume to
        /// `erased`, and an audit row names the volume and the status it
        /// had, as `cartridge retire` and `cartridge erase`'s unknown
        /// cartridge already record theirs. Before, only the cartridge's own
        /// row was written (details NULL), and the volume's old status was
        /// recorded nowhere.
        #[test]
        fn mark_erased_logs_each_volume_with_its_old_status() {
            let (conn, cart_id, vol_id) = setup_cartridge("in_use", true);
            let vol_id = vol_id.unwrap();
            cartridge_mark_erased(&conn, "BC001", true, Globals::default())
                .expect("--force passes the lifecycle gate; the volume holds nothing live");
            assert_eq!(volume_status(&conn, vol_id), "erased");
            let rows: Vec<(String, Option<String>, String, String, String, String)> = conn
                .prepare(
                    "SELECT action, entity_label, field, old_value, new_value, details
                     FROM events WHERE entity_type = 'volume' AND entity_id = ?1",
                )
                .unwrap()
                .query_map(params![vol_id], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
            assert_eq!(rows.len(), 1, "{rows:?}");
            let (action, label, field, old, new, details) = &rows[0];
            assert_eq!(action, "erased");
            assert_eq!(label.as_deref(), Some("L6-MOUNTED"));
            assert_eq!(field, "status");
            assert_eq!(old, "sealed");
            assert_eq!(new, "erased");
            assert!(details.contains("BC001"), "{details}");
            // The cartridge's own row is unchanged.
            let cartridge_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE entity_type = 'cartridge'
                       AND entity_id = ?1 AND action = 'erased'",
                    params![cart_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cartridge_rows, 1);
        }

        #[test]
        fn force_overrides_a_cartridge_not_in_pending_erase() {
            let (conn, cart_id, _vol_id) = setup_cartridge("in_use", false);
            cartridge_mark_erased(&conn, "BC001", true, Globals::default())
                .expect("--force must override the pending_erase precondition");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
        }

        #[test]
        fn global_yes_also_overrides_a_cartridge_not_in_pending_erase() {
            // Proves the OR: the global --yes suffices on its own, not
            // only the command-local --force.
            let (conn, cart_id, _vol_id) = setup_cartridge("in_use", false);
            cartridge_mark_erased(
                &conn,
                "BC001",
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("the global --yes must also override, not just --force");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup_cartridge("in_use", true);
            cartridge_mark_erased(
                &conn,
                "BC001",
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "in_use",
                "dry-run must not change the cartridge's status"
            );
            assert_eq!(
                volume_status(&conn, vol_id.unwrap()),
                "sealed",
                "dry-run must not change the mounted volume's status"
            );
        }

        /// Issue #163's merged audit finding: the Tier-2 consent facts must
        /// NAME the volume(s) about to be recorded erased, not just the
        /// cartridge's own status. Tests the exact function the gate
        /// calls, so production and test share one code path -- no stdout
        /// capture needed to prove the wording (the
        /// `destructive::retire_refusal_json` pattern).
        #[test]
        fn mark_erased_consent_facts_name_each_volume_by_label() {
            let facts = mark_erased_consent_facts(
                "BC001",
                "retired_permanent",
                &["L6-0001".to_string(), "L6-0002".to_string()],
            );
            assert_eq!(facts.len(), 3, "the status line plus one per volume");
            assert!(facts[0].contains("retired_permanent"));
            assert!(
                facts
                    .iter()
                    .any(|f| f.contains("L6-0001") && f.contains("erased")),
                "got: {facts:?}"
            );
            assert!(
                facts
                    .iter()
                    .any(|f| f.contains("L6-0002") && f.contains("erased")),
                "got: {facts:?}"
            );
            // #91: each fact must read true ALONE -- no bare label with no
            // context about what is about to happen to it.
            for f in &facts[1..] {
                assert!(
                    f.contains("cartridge \"BC001\""),
                    "must not be a bare label: {f}"
                );
            }
        }

        /// No mounted volume -- e.g. a cartridge whose volume was already
        /// moved on -- is just the status line, not a phantom entry.
        #[test]
        fn mark_erased_consent_facts_with_no_volumes_is_just_the_status_line() {
            let facts = mark_erased_consent_facts("BC001", "in_use", &[]);
            assert_eq!(facts.len(), 1);
        }

        /// End-to-end through the real gate, not just the pure builder
        /// above: a non-interactive refusal (no `--force`/`--yes`) still
        /// names the cartridge in its message. `cli::consent::confirm`
        /// echoes `action` (which names the cartridge), not `facts` (which
        /// names the volumes), into the refusal text it returns -- the
        /// volume-naming fix lives in what an interactive operator is
        /// shown before answering, proven by
        /// `mark_erased_consent_facts_name_each_volume_by_label` above.
        #[test]
        fn refusal_message_names_the_cartridge_being_marked_erased() {
            let (conn, _cart_id, _vol_id) = setup_cartridge("in_use", true);
            let err = cartridge_mark_erased(&conn, "BC001", false, Globals::default())
                .expect_err("non-interactive with no consent must refuse");
            assert!(err.to_string().contains("BC001"));
        }

        /// Issue #207: `cartridge_mark_erased` read the cartridge's status
        /// only to decide whether consent was needed, then wrote
        /// `status = 'available'` UNCONDITIONALLY -- including over
        /// `retired_permanent`. ADR-0011's dated correction (2026-09-14) is
        /// explicit that `cartridge unretire` REPLACED mark-erased as the
        /// way back from that state, and the lifecycle diagram draws no
        /// edge from `retired_permanent` through this command at all: one
        /// `cartridge mark-erased BC --yes` silently un-condemned a medium
        /// the operator had declared permanently unfit. This must FAIL
        /// against the unmodified code and pass once the guard mirrors
        /// `binding::refuse_retired`, which takes no `force` parameter for
        /// exactly this reason.
        #[test]
        fn retired_permanent_is_refused_and_never_becomes_available() {
            let (conn, cart_id, vol_id) = setup_cartridge("retired_permanent", true);
            let err = cartridge_mark_erased(&conn, "BC001", false, Globals::default())
                .expect_err("a retired_permanent cartridge must refuse mark-erased outright");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "retired_permanent",
                "must not silently un-condemn a medium declared permanently unfit"
            );
            assert_eq!(
                volume_status(&conn, vol_id.unwrap()),
                "sealed",
                "a refused mark-erased must not touch the mounted volume either"
            );
            assert!(
                err.to_string().contains("cartridge unretire"),
                "the refusal must name `cartridge unretire` (ADR-0011's correction), \
                 not mark-erased, as the way back: {err}"
            );
        }

        /// Not defeatable by `--force`/`--yes` -- like
        /// `binding::refuse_retired`, this guard takes no force parameter
        /// at all: no amount of consent makes a permanently unfit medium
        /// fit again.
        #[test]
        fn retired_permanent_is_refused_even_with_force_and_global_yes() {
            let (conn, cart_id, _vol_id) = setup_cartridge("retired_permanent", false);
            let err = cartridge_mark_erased(
                &conn,
                "BC001",
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("--force/--yes must not defeat the retired_permanent refusal");
            assert_eq!(cartridge_status(&conn, cart_id), "retired_permanent");
            assert!(err.to_string().contains("unretire"));
        }

        // ── ADR-0008 Tier 3, extended to `mark-erased` (issue #289) ──
        //
        // Before this, `cartridge_mark_erased` recorded every mounted volume
        // `status='erased'` behind a Tier-2 consent that `--force`/`--yes`
        // waived, and never called `retire_impacts`/`refuse_last_eligible_copy`
        // at all -- so `mark-erased --force` on an `in_use` cartridge could
        // take a unit's last live copy to zero with no refusal, the exact
        // outcome ADR-0008 Tier 3 makes structurally unreachable for `volume
        // retire` and `cartridge retire`.

        /// `cartridge_retire::setup(with_other_copy)` -- the exact "cartridge
        /// `in_use` mounting volume `L6-CART` carrying `unitA`'s only
        /// completed write" shape `cartridge_retire`'s own Tier-3 tests use
        /// -- with `L6-CART` additionally SEALED, so marking it erased
        /// really does discard a live copy (ADR-0012). Shared rather than
        /// re-typed, so this command's Tier-3 tests cannot silently drift
        /// from `cartridge_retire`'s on what "last copy" means.
        fn setup_sealed_for_mark_erased(with_other_copy: bool) -> (Connection, i64, i64) {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(with_other_copy);
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        /// THE headline of issue #289: `--force` must not discard the last
        /// eligible copy of a live version. Must FAIL against the
        /// unmodified code -- the coordinator's report quotes the observed
        /// RED transcript.
        #[test]
        fn mark_erased_refuses_at_tier3_when_force_would_discard_a_last_copy() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(false);
            let err = cartridge_mark_erased(&conn, "BC-RET", true, Globals::default())
                .expect_err("--force must not defeat ADR-0008 Tier 3 (issue #289)");
            let msg = err.to_string();
            assert!(msg.contains("LAST eligible copy"), "got: {msg}");
            assert!(
                msg.contains("tapectl volume read-slices unitA --from L6-CART"),
                "recovery must name the VOLUME, proof this routed through the shared \
                 `retire_impacts` -> `refuse_last_eligible_copy` derivation rather than a \
                 new inline one (issue #96): {msg}"
            );
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "in_use",
                "a refused mark-erased must not touch the cartridge"
            );
            assert_eq!(
                volume_status(&conn, vol_id),
                "sealed",
                "a refused mark-erased must not touch the volume either"
            );
        }

        /// The other flag half of the same proof: the global `--yes` must
        /// not reach Tier 3 either -- `--yes`'s own help text promises it
        /// "never reaches a Tier-3 refusal". Must FAIL against the
        /// unmodified code, same as (a).
        #[test]
        fn mark_erased_refuses_at_tier3_when_yes_would_discard_a_last_copy() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(false);
            let err = cartridge_mark_erased(
                &conn,
                "BC-RET",
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("--yes must not defeat ADR-0008 Tier 3 (issue #289)");
            let msg = err.to_string();
            assert!(msg.contains("LAST eligible copy"), "got: {msg}");
            assert!(
                msg.contains("tapectl volume read-slices unitA --from L6-CART"),
                "got: {msg}"
            );
            assert_eq!(cartridge_status(&conn, cart_id), "in_use");
            assert_eq!(volume_status(&conn, vol_id), "sealed");
        }

        /// The positive control for the floor's PLACEMENT, not just its
        /// existence (issue #289): on the ORDINARY retire -> erase ->
        /// mark-erased lifecycle, `volume_retire` already ran this same
        /// floor and, on success, left the volume `'retired'` and freed the
        /// cartridge to `pending_erase` (`free_cartridge_if_last_live`).
        /// `holds_sealed_bytes` excludes a `retired` volume, so
        /// `retire_impacts` returns no `at_stake` rows here and the floor
        /// falls straight through -- proving the unconditional placement
        /// did not make the ordinary reuse path unusable.
        #[test]
        fn mark_erased_still_completes_the_ordinary_pending_erase_lifecycle() {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(true);
            // `with_other_copy=true`: the unit keeps a copy elsewhere, so
            // retiring `L6-CART` removes nothing at Tier 3 and `--yes`
            // clears Tier 2 -- reaching `pending_erase` through the REAL
            // lifecycle, not a hand-set status.
            volume_retire(
                &conn,
                &Config::default(),
                "L6-CART",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("retiring the volume with a copy elsewhere must succeed");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "pending_erase",
                "retiring the cartridge's only live volume must free it via \
                 `free_cartridge_if_last_live`"
            );

            cartridge_mark_erased(&conn, "BC-RET", false, Globals::default()).expect(
                "the ordinary pending_erase lifecycle must still complete after the Tier-3 \
                 floor was made unconditional (issue #289)",
            );
            assert_eq!(cartridge_status(&conn, cart_id), "available");
            assert_eq!(
                volume_status(&conn, vol_id),
                "erased",
                "the volume already retired by `volume retire` must still move to erased"
            );
        }

        /// The positive control for the refusal itself (issue #289):
        /// without a second eligible copy, (a)/(b) above cannot distinguish
        /// "the floor fired correctly" from "this command now refuses
        /// everything". Same fixture as (a)/(b) plus a second `sealed`
        /// volume (`cartridge_retire::setup`'s own `with_other_copy` shape)
        /// carrying a `completed` write of the same stage set -- `--force`
        /// on the `in_use` cartridge must succeed.
        #[test]
        fn mark_erased_succeeds_when_another_eligible_copy_exists() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(true);
            cartridge_mark_erased(&conn, "BC-RET", true, Globals::default())
                .expect("a real other copy must let the floor pass through (issue #289)");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
            assert_eq!(volume_status(&conn, vol_id), "erased");
        }
    }

    /// ADR-0012 items 316 and 326: `volume unretire` is `volume retire`'s
    /// inverse while the cartridge is not erased. Retire then return puts
    /// every row back as it was, with an audit row for each change; each
    /// case it refuses changes nothing.
    mod volume_unretire_inverse {
        use super::*;

        const LABEL: &str = "L6-BACK";
        const BARCODE: &str = "BC-BACK";

        /// A volume `LABEL` of `status` on cartridge `BARCODE` (`in_use`),
        /// mounted; returns `(conn, volume_id, cartridge_id)`.
        fn setup(status: &str) -> (Connection, i64, i64) {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'uuid-back', 'lto', 'lto0', 'LTO-6', 2500000000000, ?2)",
                params![LABEL, status],
            )
            .unwrap();
            let v = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status,
                                         serial_number)
                 VALUES (?1, 'LTO-6', 2500000000000, 'in_use', 'SER-BACK')",
                params![BARCODE],
            )
            .unwrap();
            let c = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
                 VALUES (?1, ?2, 'mam')",
                params![c, v],
            )
            .unwrap();
            (conn, v, c)
        }

        /// Every row `volume retire` and `volume unretire` could touch:
        /// the volume's, the cartridge's and the mount's, whole.
        fn rows(conn: &Connection, v: i64, c: i64) -> Vec<String> {
            let mut out = Vec::new();
            for (table, id) in [("volumes", v), ("cartridges", c)] {
                let cols: Vec<String> = {
                    let mut stmt = conn
                        .prepare(&format!("SELECT * FROM {table} WHERE id = ?1"))
                        .unwrap();
                    let n = stmt.column_count();
                    stmt.query_row([id], |r| {
                        Ok((0..n)
                            .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                            .collect())
                    })
                    .unwrap()
                };
                out.push(format!("{table}: {}", cols.join(", ")));
            }
            let mount: String = conn
                .query_row(
                    "SELECT cartridge_id || '/' || volume_id || '/' || mounted_at || '/' ||
                            COALESCE(unmounted_at, 'open')
                     FROM cartridge_volumes WHERE volume_id = ?1",
                    [v],
                    |r| r.get(0),
                )
                .unwrap();
            out.push(format!("mount: {mount}"));
            out
        }

        /// One audit row: entity type, label, action, old and new value.
        type Audit = (String, String, String, Option<String>, Option<String>);

        fn events(conn: &Connection) -> Vec<Audit> {
            let mut stmt = conn
                .prepare(
                    "SELECT entity_type, COALESCE(entity_label, ''), action, old_value, new_value
                     FROM events ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
        }

        fn retire(conn: &Connection) {
            volume_retire(
                conn,
                &Config::default(),
                LABEL,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("retired");
        }

        fn refused(conn: &Connection, says: &str) {
            let before = events(conn).len();
            let status: String = conn
                .query_row(
                    "SELECT status FROM volumes WHERE label = ?1",
                    [LABEL],
                    |r| r.get(0),
                )
                .unwrap();
            let err = volume_unretire(conn, LABEL, Globals::default())
                .expect_err("refused")
                .to_string();
            assert!(err.contains(says), "{err}");
            assert!(err.contains("Nothing was changed"), "{err}");
            assert_eq!(events(conn).len(), before, "no audit row: {err}");
            let after: String = conn
                .query_row(
                    "SELECT status FROM volumes WHERE label = ?1",
                    [LABEL],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(after, status, "{err}");
        }

        /// Retire, then return: the volume, the cartridge and the mount are
        /// as they were before the retirement, and each change back has its
        /// audit row.
        #[test]
        fn retire_then_unretire_puts_every_row_back_with_its_audit_rows() {
            for status in ["sealed", "initialized"] {
                let (conn, v, c) = setup(status);
                let before = rows(&conn, v, c);
                retire(&conn);
                assert_ne!(rows(&conn, v, c), before, "the retire changed the rows");
                assert_eq!(status_of(&conn, "cartridges", c), "pending_erase");

                // A dry run says and changes nothing.
                let retired = rows(&conn, v, c);
                let n = events(&conn).len();
                volume_unretire(
                    &conn,
                    LABEL,
                    Globals {
                        dry_run: true,
                        ..Globals::default()
                    },
                )
                .expect("a dry run");
                assert_eq!(rows(&conn, v, c), retired);
                assert_eq!(events(&conn).len(), n);

                volume_unretire(&conn, LABEL, Globals::default()).expect("returned to service");
                assert_eq!(rows(&conn, v, c), before, "{status}");
                let audit = events(&conn);
                assert_eq!(
                    audit[n..],
                    [
                        (
                            "volume".to_string(),
                            LABEL.to_string(),
                            "unretired".to_string(),
                            Some("retired".to_string()),
                            Some(status.to_string()),
                        ),
                        (
                            "cartridge".to_string(),
                            BARCODE.to_string(),
                            "updated".to_string(),
                            Some("pending_erase".to_string()),
                            Some("in_use".to_string()),
                        ),
                    ],
                    "{status}"
                );
                // It is not retired any more: a second return is refused.
                refused(&conn, "is not retired");
            }
        }

        fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap()
        }

        #[test]
        fn a_volume_that_is_not_retired_is_refused() {
            let (conn, _, _) = setup("sealed");
            refused(&conn, "is not retired");
        }

        /// The cartridge was erased or marked erased: the volume is `erased`.
        #[test]
        fn a_volume_whose_cartridge_was_marked_erased_is_refused() {
            let (conn, _, _) = setup("sealed");
            retire(&conn);
            cartridge_mark_erased(&conn, BARCODE, true, Globals::default()).unwrap();
            refused(&conn, "is erased");
        }

        /// The mount closed since the retirement, or an `erased` event on
        /// the cartridge after it: the bytes are not there to return.
        #[test]
        fn a_cartridge_erased_since_the_retirement_is_refused() {
            let (conn, v, _) = setup("sealed");
            retire(&conn);
            conn.execute(
                "UPDATE cartridge_volumes SET unmounted_at = datetime('now') WHERE volume_id = ?1",
                [v],
            )
            .unwrap();
            refused(&conn, "mount was closed");

            let (conn, _, c) = setup("sealed");
            retire(&conn);
            crate::db::events::log_event(
                &conn,
                "cartridge",
                c,
                Some(BARCODE),
                "erased",
                Some("status"),
                Some("pending_erase"),
                Some("pending_erase"),
                None,
                None,
            )
            .unwrap();
            refused(&conn, "was erased or marked erased since the retirement");
        }

        /// Retired by another path: `cartridge retire`, `volume rewrite`,
        /// `volume compact-finish`, or with no record at all.
        #[test]
        fn a_volume_retired_by_another_path_is_refused_naming_it() {
            let (conn, _, _) = setup("sealed");
            cartridge_retire(
                &conn,
                &Config::default(),
                BARCODE,
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            refused(&conn, "`cartridge retire`");

            let (conn, _, _) = setup("sealed");
            crate::volume::write::compact_finish(&conn, &Config::default(), LABEL, true).unwrap();
            refused(&conn, "`volume compact-finish`");

            // `volume rewrite`'s own record of retiring its source.
            let (conn, v, _) = setup("sealed");
            conn.execute("UPDATE volumes SET status = 'retired' WHERE id = ?1", [v])
                .unwrap();
            crate::db::events::log_event(
                &conn,
                "volume",
                v,
                Some(LABEL),
                "retired",
                Some("status"),
                Some("sealed"),
                Some("retired"),
                Some(
                    &serde_json::json!({"by": "volume rewrite", "destination": "L6-NEW",
                                         "consent": "typed"})
                    .to_string(),
                ),
                None,
            )
            .unwrap();
            refused(&conn, "`volume rewrite`");

            // No record: a catalog rebuilt from tape keeps no history.
            let (conn, v, _) = setup("sealed");
            conn.execute("UPDATE volumes SET status = 'retired' WHERE id = ?1", [v])
                .unwrap();
            refused(&conn, "no record");
        }

        /// A `volume retire`d volume whose cartridge was then retired
        /// permanently: `cartridge unretire` is the cartridge's way back.
        #[test]
        fn a_volume_on_a_retired_permanent_cartridge_is_refused() {
            let (conn, _, _) = setup("sealed");
            retire(&conn);
            cartridge_retire(
                &conn,
                &Config::default(),
                BARCODE,
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            refused(&conn, "cartridge unretire");
        }

        #[test]
        fn an_unknown_label_is_volume_not_found() {
            let conn = crate::db::open_memory().unwrap();
            let err = volume_unretire(&conn, "NOPE", Globals::default()).unwrap_err();
            assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err}");
        }

        /// What the refusal of an erase tapectl began and did not record
        /// says (ADR-0012 item 339, RV-3).
        pub(super) const ERASE_BEGAN: &str = "began after the retirement and was not recorded";

        /// A `cartridge erase` contact on cartridge `c`, as
        /// `volume::erase::erase_with_showing` leaves one: opened at
        /// `datetime('now', opened)`; closed with outcome `failed` when
        /// `closed` (a process that died leaves it open); and, when
        /// `reached_the_erase`, with the chip re-read journalled that the
        /// erase takes just before it writes (`cartridge_erase_recheck`).
        /// Returns the contact's id.
        pub(super) fn erase_contact(
            conn: &Connection,
            c: i64,
            opened: &str,
            closed: bool,
            reached_the_erase: bool,
        ) -> i64 {
            conn.execute(
                "INSERT INTO cartridge_contacts
                     (cartridge_id, operation, device, opened_at, closed_at, outcome, detail)
                 VALUES (?1, 'cartridge erase', '/dev/nst-test', datetime('now', ?2),
                         CASE WHEN ?3 THEN datetime('now', ?2) END,
                         CASE WHEN ?3 THEN 'failed' END,
                         CASE WHEN ?3 THEN 'the erase failed part-way' END)",
                params![c, opened, closed],
            )
            .unwrap();
            let contact = conn.last_insert_rowid();
            if reached_the_erase {
                conn.execute(
                    "INSERT INTO mam_journal
                         (contact_id, device_sg, trigger, hook, ok, tool_argv, tapectl_version)
                     VALUES (?1, '/dev/sg-test', 'cartridge erase', 'cartridge_erase_recheck',
                             1, '[]', 'test')",
                    [contact],
                )
                .unwrap();
            }
            contact
        }

        /// ADR-0012 item 339 (RV-3), amending item 327's reading: an erase
        /// tapectl began after the retirement and never recorded (it stopped
        /// part-way, its read-back was inconclusive, its record failed) may
        /// have left the tape partly or wholly blank, so the volume does not
        /// come back as a counted copy. The refusal names the two ways on.
        #[test]
        fn an_erase_that_began_after_the_retirement_and_was_not_recorded_is_refused() {
            let (conn, v, c) = setup("sealed");
            retire(&conn);
            erase_contact(&conn, c, "+0 seconds", true, true);
            refused(&conn, ERASE_BEGAN);
            let err = volume_unretire(&conn, LABEL, Globals::default()).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains(&format!(
                    "load cartridge {BARCODE} and run `tapectl cartridge erase`"
                )) && text.contains(&format!("`tapectl volume verify {LABEL}`"))
                    && text.contains("partly or wholly erased"),
                "{text}"
            );
            let (code, payload, _) =
                as_main_reports_it(&["tapectl", "--json", "volume", "unretire", LABEL], err);
            assert_eq!(code, 2, "an ordinary refusal, as its siblings");
            assert_eq!(payload, None, "a plain error, as its siblings");
            // A dry run reads the same facts and refuses the same.
            let dry = volume_unretire(
                &conn,
                LABEL,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .unwrap_err();
            assert!(dry.to_string().contains(ERASE_BEGAN), "{dry}");
            assert_eq!(status_of(&conn, "volumes", v), "retired");
            assert_eq!(status_of(&conn, "cartridges", c), "pending_erase");
        }

        /// A process that died with its erase contact open proves nothing
        /// either way: refused, as an erase that reached the tape is.
        #[test]
        fn an_erase_contact_left_open_is_refused() {
            let (conn, _, c) = setup("sealed");
            retire(&conn);
            erase_contact(&conn, c, "+0 seconds", false, false);
            refused(&conn, ERASE_BEGAN);
        }

        /// The erase was then recorded: the existing rule refuses, with its
        /// own words.
        #[test]
        fn an_erase_recorded_after_the_contact_is_refused_by_the_erased_rule() {
            let (conn, _, c) = setup("sealed");
            retire(&conn);
            erase_contact(&conn, c, "+0 seconds", true, true);
            crate::db::events::log_event(
                &conn,
                "cartridge",
                c,
                Some(BARCODE),
                "erased",
                Some("status"),
                Some("pending_erase"),
                Some("available"),
                None,
                None,
            )
            .unwrap();
            refused(&conn, "was erased or marked erased since the retirement");
        }

        /// An erase that refused before the chip re-read it takes just
        /// before it writes (a wrong label, the catalog cross-check, a dry
        /// run) wrote nothing, and its contact closed: the volume returns.
        #[test]
        fn an_erase_that_refused_before_the_tape_was_written_does_not_block() {
            let (conn, _, c) = setup("sealed");
            retire(&conn);
            erase_contact(&conn, c, "+0 seconds", true, false);
            volume_unretire(&conn, LABEL, Globals::default()).expect("nothing was written");
            assert_eq!(status_of(&conn, "cartridges", c), "in_use");
        }

        /// An erase contact before the retirement is not this retirement's:
        /// item 327's reading holds for it.
        #[test]
        fn an_erase_contact_before_the_retirement_does_not_block() {
            let (conn, _, c) = setup("sealed");
            erase_contact(&conn, c, "-1 hour", true, true);
            retire(&conn);
            volume_unretire(&conn, LABEL, Globals::default()).expect("an older contact");
        }

        /// A full verify of the volume that passed, started after the erase
        /// contact closed, proves the tape whole: the volume returns. A
        /// quick one, a failed one, or one started before the erase proves
        /// no such thing.
        #[test]
        fn a_full_verify_that_passed_after_the_erase_lets_it_return() {
            let (conn, v, c) = setup("sealed");
            retire(&conn);
            erase_contact(&conn, c, "+0 seconds", true, true);
            for (started, verify_type, outcome) in [
                ("+0 seconds", "quick", "passed"),
                ("+0 seconds", "full", "failed"),
                ("-1 hour", "full", "passed"),
            ] {
                conn.execute(
                    "INSERT INTO verification_sessions
                         (volume_id, started_at, verify_type, outcome, completed_at)
                     VALUES (?1, datetime('now', ?2), ?3, ?4, datetime('now'))",
                    params![v, started, verify_type, outcome],
                )
                .unwrap();
                refused(&conn, ERASE_BEGAN);
            }

            conn.execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, completed_at)
                 VALUES (?1, 'full', 'passed', datetime('now'))",
                [v],
            )
            .unwrap();
            volume_unretire(&conn, LABEL, Globals::default()).expect("proved whole");
            assert_eq!(status_of(&conn, "volumes", v), "sealed");
        }
    }

    /// Issue #540: an `aborted` write whose seal is recorded is one `volume
    /// resume` re-confirms after a clean full verify, from these staged
    /// slices (#280, #325), so the delete refuses it too, naming the verify,
    /// the resume and the way to give that tape up; retired, the delete goes
    /// through.
    #[test]
    fn delete_is_refused_while_an_aborted_write_can_be_reconfirmed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, snap_id, slices) = setup_deletable_snapshot(tmp.path());
        let volume_id = insert_volume(&conn, "VOL-SEALED");
        conn.execute(
            "UPDATE volumes SET status = 'initialized', sealed_at = datetime('now') WHERE id = ?1",
            params![volume_id],
        )
        .unwrap();
        insert_write(&conn, snap_id, volume_id, "aborted", None);
        crate::db::events::log_event(
            &conn,
            "volume",
            volume_id,
            Some("VOL-SEALED"),
            "write_aborted",
            None,
            None,
            Some("operator abandoned the unfinished write session (`volume abort`)"),
            None,
            None,
        )
        .unwrap();
        assert!(
            crate::volume::session::aborted_session_reconfirmable_after_verify(&conn, volume_id)
                .unwrap(),
            "the fixture is a re-confirmable aborted session"
        );

        let msg = snapshot_delete(&conn, "unit1", 1, true, false)
            .expect_err("a re-confirmable write's slices must not be deleted")
            .to_string();
        assert!(
            msg.contains("aborted write on volume \"VOL-SEALED\"") && msg.contains("cannot delete"),
            "{msg}"
        );
        crate::cli::operations::remedy_commands::assert_names_parsing_commands(
            &msg,
            &[],
            &[
                "tapectl volume verify VOL-SEALED",
                "tapectl volume resume VOL-SEALED",
                "tapectl volume retire VOL-SEALED",
            ],
        );
        let dry = delete_dry_run(&conn, tmp.path()).unwrap_err().to_string();
        assert_eq!(dry, msg);
        assert!(slices.iter().all(|f| f.exists()));

        volume_retire(
            &conn,
            &Config::default(),
            "VOL-SEALED",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        snapshot_delete(&conn, "unit1", 1, true, false)
            .expect("once that tape is given up, the delete goes through");
        assert_eq!(snapshot_rows(&conn, snap_id), 0);
    }

    /// #606 C-3: `cartridge retire` and `cartridge mark-erased` judge the
    /// last-copy floor per mounted volume. Two open mounts on one cartridge,
    /// whose volumes were each other's only other copy, would each pass. That
    /// cannot arise: one cartridge never has two open mounts. These tests
    /// are the proof, in two halves.
    mod one_open_mount_per_cartridge {
        use super::*;

        /// Every production `.rs` file under `src/` (the files only
        /// `#[cfg(test)]` reaches skipped), every `#[cfg(test)]` module
        /// dropped wherever it stands (issue #654, the shared cut), and
        /// comment lines dropped: only statements count.
        fn production_sources() -> Vec<(String, String)> {
            crate::source_walk::production_sources()
                .into_iter()
                .map(|(path, text)| {
                    let production = text
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    (path, production)
                })
                .collect()
        }

        /// Each statement that writes `cartridge_volumes` in production
        /// code, by file, with its text from the keyword on.
        fn writers(verb: &str) -> Vec<(String, String)> {
            let mut found = Vec::new();
            for (file, text) in production_sources() {
                let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                for (at, _) in flat.match_indices(verb) {
                    let tail = &flat[at..(at + 160).min(flat.len())];
                    if tail.contains("cartridge_volumes")
                        && tail.find("cartridge_volumes").unwrap() < 40
                    {
                        found.push((file.clone(), tail.to_string()));
                    }
                }
            }
            found
        }

        /// The only production INSERT is `mount_and_record`'s, which closes
        /// every other open mount on the cartridge first (the UPDATE just
        /// above it); every other production write to the table only closes
        /// a mount (sets `unmounted_at` to now); nothing replaces a row or
        /// reopens one.
        #[test]
        fn the_only_production_insert_is_mount_and_records() {
            let inserts = writers("INSERT INTO");
            assert_eq!(
                inserts.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(),
                vec!["volume/binding.rs"],
                "{inserts:#?}"
            );
            for verb in ["INSERT OR", "REPLACE INTO", "DELETE FROM"] {
                assert!(writers(verb).is_empty(), "{verb}: {:#?}", writers(verb));
            }
            let updates = writers("UPDATE");
            assert!(
                updates.len() >= 2,
                "positive control: the scan sees the closing UPDATEs: {updates:#?}"
            );
            for (file, text) in &updates {
                assert!(
                    text.starts_with("UPDATE cartridge_volumes SET unmounted_at = datetime('now')"),
                    "{file}: a production UPDATE that does more than close a mount: {text}"
                );
            }
            // And in binding.rs, the close of the cartridge's other mounts
            // comes before the insert.
            let binding = production_sources()
                .into_iter()
                .find(|(f, _)| f == "volume/binding.rs")
                .unwrap()
                .1;
            let close = binding
                .find("WHERE cartridge_id = ?1 AND unmounted_at IS NULL AND volume_id != ?2")
                .expect("mount_and_record closes the cartridge's other open mounts");
            let insert = binding.find("INSERT INTO cartridge_volumes").unwrap();
            assert!(close < insert);
        }

        /// The behaviour: three volumes bound in turn onto one cartridge
        /// through `mount_and_record` (what `volume init`, the late binding
        /// and `catalog rebuild` call) leave one open mount after each.
        #[test]
        fn binding_volumes_in_turn_leaves_one_open_mount() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC-ONE', 'LTO-6', 2500000000000, 'available')",
                [],
            )
            .unwrap();
            let cart = conn.last_insert_rowid();
            let open = |conn: &Connection| -> i64 {
                conn.query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                    params![cart],
                    |r| r.get(0),
                )
                .unwrap()
            };
            for label in ["L6-A", "L6-B", "L6-C"] {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    params![label],
                )
                .unwrap();
                let vol = conn.last_insert_rowid();
                let status: String = conn
                    .query_row(
                        "SELECT status FROM cartridges WHERE id = ?1",
                        params![cart],
                        |r| r.get(0),
                    )
                    .unwrap();
                crate::volume::binding::mount_and_record(
                    &conn,
                    vol,
                    cart,
                    "BC-ONE",
                    &status,
                    None,
                    &crate::tape::mam::MamInfo::default(),
                    "volume init",
                    true,
                )
                .unwrap();
                assert_eq!(open(&conn), 1, "after binding {label}");
            }
        }
    }
}

/// Test support for remedy strings (#468): a message that tells the operator
/// to run a command is only right if the CLI's own definition accepts that
/// command line, and a substring pin cannot say so.
#[cfg(test)]
pub(crate) mod remedy_commands {
    use clap::Parser;

    /// Every `tapectl ...` command a message names, in order: each backtick
    /// span that starts with `tapectl `, and each line that is nothing but
    /// one (the indented recipe lines of a refusal). Each `<PLACEHOLDER>`
    /// (which may contain spaces) is filled by `fill` (matched by its text
    /// including the angle brackets) or, failing that, by the word
    /// `placeholder`.
    pub(crate) fn named_commands(msg: &str, fill: &[(&str, &str)]) -> Vec<String> {
        let spans = msg.split('`').skip(1).step_by(2);
        let lines = msg
            .lines()
            .map(str::trim)
            .filter(|line| !line.contains('`'));
        spans
            .chain(lines)
            .filter(|span| span.starts_with("tapectl "))
            .map(|span| {
                let mut out = String::new();
                let mut rest = span;
                while let Some(open) = rest.find('<') {
                    out.push_str(&rest[..open]);
                    let Some(len) = rest[open..].find('>') else {
                        out.push_str(&rest[open..]);
                        rest = "";
                        break;
                    };
                    let name = &rest[open..=open + len];
                    out.push_str(
                        fill.iter()
                            .find(|(from, _)| *from == name)
                            .map_or("placeholder", |(_, to)| *to),
                    );
                    rest = &rest[open + len + 1..];
                }
                out.push_str(rest);
                out.split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .collect()
    }

    /// Panics unless `command` (a whole `tapectl ...` line) is a command line
    /// the CLI parses.
    pub(crate) fn assert_parses(command: &str) {
        let argv: Vec<&str> = command.split_whitespace().collect();
        crate::cli::Cli::try_parse_from(&argv)
            .unwrap_or_else(|e| panic!("{command:?} is not a command line the CLI accepts: {e}"));
    }

    /// `msg` puts each of `expected` in backticks (placeholders already
    /// filled as `fill` fills them) and the CLI parses each. A message may
    /// also mention a command to explain it (`tapectl volume write` as the
    /// thing consuming a file), which is not a remedy and is not parsed.
    pub(crate) fn assert_names_parsing_commands(
        msg: &str,
        fill: &[(&str, &str)],
        expected: &[&str],
    ) {
        let named = named_commands(msg, fill);
        for want in expected {
            assert!(
                named.iter().any(|n| n == want),
                "{want:?} is not among the commands named: {named:?}\nin: {msg}"
            );
            assert_parses(want);
        }
    }
}
