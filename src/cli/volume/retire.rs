//! `volume retire` and `volume unretire`, the commands over
//! `destructive::volume`'s plan and apply halves: every print, the `--json`
//! and the prompt (moved from `cli/operations.rs`, A6).

use rusqlite::Connection;

use crate::cli::Globals;
use crate::config::Config;
use crate::destructive::{
    retire_impacts, retire_impacts_json, retire_refusal_json, Commit, RetireImpact, Tier,
};
use crate::error::{Result, TapectlError};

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
/// `--dry-run` reports the same impact analysis and changes nothing; a
/// retirement the Tier-3 floor refuses, it refuses as the real run does,
/// with the same text and exit (review 15 Q21; r24-delta cartridge-cli-9). A refusal is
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

    let action = &retire.action;
    // r33: the volume's open marks, in every `--json` object below.
    let with_conflicts = |mut json: serde_json::Value| {
        json["version_conflicts"] = serde_json::json!(retire.conflicts.1);
        json
    };

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147). First,
    // and structurally undefeatable -- `refuse_last_eligible_copy` takes no
    // `force`, so `assume_yes` is not even in scope for this decision.
    if let Err(e) = retire.refuse_tier_three(conn) {
        if json_output {
            return Err(TapectlError::with_json(
                with_conflicts(retire_refusal_json(label, impacts, at_risk, &e.to_string())),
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

    // --dry-run: report the impact analysis and stop, before any consent
    // prompt and before any mutation. After the floor, which the dry run
    // asks as the real run does (review 15 Q21; r24-delta cartridge-cli-9):
    // a retirement it refuses is refused here too, never one that "would ask".
    if dry_run {
        // ADR-0012 item 365 (Q21, review 15 G1-4): the below-policy facts
        // the real run asks with, and whether it would ask.
        let tier = retire.tier(conn, config)?;
        let would_ask = matches!(tier, Tier::Two { .. }) && !assume_yes;
        if json_output {
            crate::render::print_json(&with_conflicts(dry_run_json(
                label, impacts, at_risk, would_ask,
            )));
        } else {
            print_retire_impact(label, status, condition, impacts, at_risk);
            if let Tier::Two { below_policy } = &tier {
                for fact in below_policy {
                    println!("  {fact}");
                }
            }
            if would_ask {
                println!("  (the real run asks first: --yes answers it)");
            }
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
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
                    with_conflicts(retire_refusal_json(label, impacts, at_risk, &reason)),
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
        crate::render::print_json(&with_conflicts(retired_json(
            label,
            impacts,
            freed.as_deref(),
        )));
    } else {
        println!("  Volume \"{label}\" retired.");
        if let Some(barcode) = &freed {
            println!("{}", freed_cartridge_hint(barcode));
        }
    }
    Ok(())
}

/// `volume retire --dry-run --json`: the impact, and whether the real run
/// would ask (`would_ask`, ADR-0012 item 365, Q21).
fn dry_run_json(
    label: &str,
    impacts: &[RetireImpact],
    at_risk: &[String],
    would_ask: bool,
) -> serde_json::Value {
    serde_json::json!({
        "volume": label,
        "affected_units": retire_impacts_json(impacts),
        "at_risk_units": at_risk,
        "would_ask": would_ask,
        "dry_run": true,
    })
}

/// `volume retire --json` once the change is written: the cartridge the
/// retirement freed for erasing (`cartridge_freed`, null when none; ADR-0012
/// item 365, Q21, review 15 G1-4).
fn retired_json(label: &str, impacts: &[RetireImpact], freed: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "volume": label,
        "affected_units": retire_impacts_json(impacts),
        "cartridge_freed": freed,
    })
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
/// unretire`; `volume compact-finish`, which retires a source once its data
/// is on another volume; or no recorded retirement at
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
pub(crate) fn print_affected_units(impacts: &[RetireImpact], say_none: bool, last_copy: &str) {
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
        for version in impact.at_stake.iter().filter(|v| v.is_last_copy()) {
            println!(
                "      *** v{} — {last_copy} (ADR-0008 Tier 3) ***",
                version.version
            );
        }
        for (version, volumes) in impact
            .at_stake
            .iter()
            .filter_map(|v| Some((v.version, v.in_doubt()?)))
        {
            println!(
                "      *** v{version} — its only other copies are on {}, which an import not \
                 settled brought back into service; this is REFUSED until it is \
                 (ADR-0008 Tier 3) ***",
                crate::destructive::named_in_doubt(volumes)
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli::test_support::{as_main_reports_it, json_keys};
    use crate::destructive::{below_policy_facts, refuse_last_eligible_copy, BEFORE_THE_COMMIT};
    use rusqlite::params;
    use std::path::Path;

    /// ADR-0012 item 365 (Q21, review 15 G1-4): the dry run's JSON says
    /// whether the real run would ask (`would_ask`), and the success JSON
    /// names the cartridge the retirement freed (`cartridge_freed`, null
    /// when none).
    #[test]
    fn the_retire_json_says_would_ask_and_the_cartridge_freed() {
        let dry = dry_run_json("L6-0005", &[], &[], true);
        assert_eq!(dry["would_ask"], serde_json::json!(true), "{dry}");
        assert_eq!(dry["dry_run"], serde_json::json!(true), "{dry}");
        assert_eq!(dry_run_json("L6-0005", &[], &[], false)["would_ask"], false);
        let done = retired_json("L6-0005", &[], Some("BC-1"));
        assert_eq!(done["cartridge_freed"], serde_json::json!("BC-1"), "{done}");
        assert_eq!(done["volume"], serde_json::json!("L6-0005"), "{done}");
        assert!(retired_json("L6-0005", &[], None)["cartridge_freed"].is_null());
    }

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
    pub(crate) mod volume_retire_consent {
        use super::*;
        pub(crate) use crate::cli::test_support::volume_retire_consent::{
            seed_volume_with_one_unit, setup_volume_with_one_unit,
        };

        pub(crate) fn volume_status(conn: &Connection, vol_id: i64) -> String {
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
        pub(crate) fn setup_sealed(label: &str, copies_elsewhere: usize) -> (Connection, i64) {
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

        /// Review 15 Q21 (ADR-0012 item 365; r24-delta cartridge-cli-9): the
        /// dry run asks the Tier-3 floor as the real run does, so a
        /// retirement the real run refuses is refused by the dry run, with
        /// the same text and the same `--json` refusal, and never reported as
        /// one that would ask. The positive control: a dry run of a
        /// retirement that removes nothing still succeeds.
        #[test]
        fn the_dry_run_refuses_what_the_tier3_floor_refuses() {
            let (conn, vol_id) = setup_sealed("L6-LAST-DRY", 0);
            let real = volume_retire(
                &conn,
                &Config::default(),
                "L6-LAST-DRY",
                Globals {
                    json: true,
                    ..Globals::default()
                },
            )
            .expect_err("premise: the real run refuses");
            let dry = volume_retire(
                &conn,
                &Config::default(),
                "L6-LAST-DRY",
                Globals {
                    json: true,
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect_err("the dry run refuses what the real run refuses");
            assert_eq!(dry.to_string(), real.to_string());
            let payload = |e: &crate::error::TapectlError| match e {
                crate::error::TapectlError::WithJson { payload, .. } => (**payload).clone(),
                other => panic!("no --json document: {other:?}"),
            };
            assert_eq!(payload(&dry), payload(&real));
            assert!(payload(&dry).get("would_ask").is_none(), "{dry:?}");
            assert_eq!(volume_status(&conn, vol_id), "sealed");

            let (safe, _) = setup_volume_with_one_unit("L6-SAFE-DRY", true);
            volume_retire(
                &safe,
                &Config::default(),
                "L6-SAFE-DRY",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("positive control: nothing at the floor");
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
            crate::cli::remedy_commands::assert_names_parsing_commands(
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
        /// Since review 15 Q21 (r24-delta cartridge-cli-9) it refuses as the
        /// real run does, naming the version.
        #[test]
        fn dry_run_names_the_versions_the_floor_would_refuse_on() {
            let (conn, vol_id) = setup_sealed("L6-DRY3", 0);
            let err = volume_retire(
                &conn,
                &Config::default(),
                "L6-DRY3",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect_err("the dry run refuses at the floor, as the real run does");
            assert!(err.to_string().contains("LAST eligible copy"), "{err}");
            assert!(err.to_string().contains("v1"), "{err}");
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
        pub(crate) fn retire_the_other_copy_before_the_commit(db_file: &Path) {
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

        pub(crate) fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        pub(crate) fn events_on(conn: &Connection, entity_type: &str, id: i64) -> i64 {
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
        pub(crate) fn assert_says_what_changed(msg: &str) {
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
        fn compact_finish_refuses_when_the_other_copy_went_before_the_commit() {
            let (conn, db_file, a, other, cart, _tmp) = world();
            retire_the_other_copy_before_the_commit(&db_file);
            let run =
                crate::volume::recovery::compact_finish(&conn, &Config::default(), "L6-A", true);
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
    }

    pub(crate) mod every_write_restates_the_status_it_read {
        use super::floor_read_again::{events_on, status_of, world};
        use super::*;
        use crate::cli::test_support::every_write_restates_the_status_it_read::{
            assert_the_row_changed, before_the_commit_run, events, exit_code_of, take_the_hook,
        };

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
            crate::db::allow_two_open_mounts(&conn);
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
            crate::db::allow_two_open_mounts(&conn);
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

    /// ADR-0012 items 316 and 326: `volume unretire` is `volume retire`'s
    /// inverse while the cartridge is not erased. Retire then return puts
    /// every row back as it was, with an audit row for each change; each
    /// case it refuses changes nothing.
    pub(crate) mod volume_unretire_inverse {
        use super::*;
        use crate::cli::test_support::volume_unretire_inverse::{erase_contact, ERASE_BEGAN};

        pub(crate) const LABEL: &str = "L6-BACK";
        pub(crate) const BARCODE: &str = "BC-BACK";

        /// A volume `LABEL` of `status` on cartridge `BARCODE` (`in_use`),
        /// mounted; returns `(conn, volume_id, cartridge_id)`.
        pub(crate) fn setup(status: &str) -> (Connection, i64, i64) {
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
        pub(crate) type Audit = (String, String, String, Option<String>, Option<String>);

        pub(crate) fn events(conn: &Connection) -> Vec<Audit> {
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

        pub(crate) fn retire(conn: &Connection) {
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

        pub(crate) fn refused(conn: &Connection, says: &str) {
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

        /// DELTA-4 (#631): `cartridge retire`, then `volume retire` of the
        /// volume on it. Each way back takes back its own retirement, and
        /// after both the volume is in service; `volume unretire` used to
        /// refuse for good, naming the `cartridge unretire` already run. The
        /// other order, and a volume only its cartridge's retirement took
        /// out, are as they were: `cartridge unretire` never takes back a
        /// `volume retire`, nor `volume unretire` a `cartridge retire`.
        #[test]
        fn a_volume_retired_after_its_cartridge_comes_back_by_the_two_ways_back() {
            use crate::cli::cartridge::{cartridge_retire, cartridge_unretire};
            let retire_cartridge = |conn: &Connection| {
                cartridge_retire(
                    conn,
                    &Config::default(),
                    BARCODE,
                    None,
                    false,
                    Globals {
                        yes: true,
                        ..Globals::default()
                    },
                )
                .expect("the cartridge is retired")
            };
            for cartridge_first in [true, false] {
                let (conn, v, c) = setup("sealed");
                let before = rows(&conn, v, c);
                if cartridge_first {
                    retire_cartridge(&conn);
                    retire(&conn);
                } else {
                    retire(&conn);
                    retire_cartridge(&conn);
                }
                assert_eq!(status_of(&conn, "cartridges", c), "retired_permanent");
                // The refusal names the way, in order.
                let err = volume_unretire(&conn, LABEL, Globals::default())
                    .expect_err("its cartridge is retired_permanent")
                    .to_string();
                let first = err
                    .find(&format!("`tapectl cartridge unretire {BARCODE}`"))
                    .unwrap_or_else(|| panic!("{err}"));
                let then = err
                    .find(&format!("`tapectl volume unretire {LABEL}`"))
                    .unwrap_or_else(|| panic!("{err}"));
                assert!(first < then, "{err}");

                cartridge_unretire(&conn, BARCODE, Globals::default()).unwrap();
                assert_eq!(
                    status_of(&conn, "volumes", v),
                    "retired",
                    "cartridge first {cartridge_first}: the `volume retire` stands"
                );
                volume_unretire(&conn, LABEL, Globals::default()).unwrap_or_else(|e| {
                    panic!("cartridge first {cartridge_first}: {e}");
                });
                assert_eq!(rows(&conn, v, c), before, "{cartridge_first}");
            }

            // Only the cartridge's: its own way back is named, and is enough.
            let (conn, v, c) = setup("sealed");
            let before = rows(&conn, v, c);
            retire_cartridge(&conn);
            refused(
                &conn,
                "`tapectl cartridge unretire <barcode>` is that one's way back",
            );
            cartridge_unretire(&conn, BARCODE, Globals::default()).unwrap();
            assert_eq!(rows(&conn, v, c), before);
        }

        #[test]
        fn an_unknown_label_is_volume_not_found() {
            let conn = crate::db::open_memory().unwrap();
            let err = volume_unretire(&conn, "NOPE", Globals::default()).unwrap_err();
            assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err}");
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

    /// r33 ruling 4 (the CTO's ruling of 2026-12-22): a version the tape
    /// holds that a rebuild did not record as the catalog's is counted by no
    /// `writes` row, so the impact analysis cannot see it. Its open mark is
    /// an impact line and a Tier 2 fact wherever the volume is given up.
    /// An import not settled is a fact of the consent (the owner's ruling
    /// of 2026-12-23) when a volume that counts is given up while another
    /// one is in doubt, or while which ones are is not known; and no fact
    /// when nothing else is, when the volume no longer counts, or once the
    /// import is settled. The `--json` conflict list is not touched by it.
    #[test]
    fn retire_states_the_import_as_a_fact() {
        use super::tests::volume_unretire_inverse::{setup, LABEL};
        use crate::db::marks::{record_import, settle_imports, ImportRecord, ReturnedVolume};
        let config = Config::default();
        let import = |conn: &Connection, compared: bool, returned: &[(i64, &str)]| {
            let record = ImportRecord {
                compared,
                detail: "kept".into(),
                newest_record: None,
                replaced_newest_record: None,
                returned: returned
                    .iter()
                    .map(|(id, label)| ReturnedVolume {
                        volume_id: *id,
                        label: label.to_string(),
                        was: "erased".into(),
                    })
                    .collect(),
            };
            record_import(conn, "S1", "/b/old.db", &record).unwrap();
        };
        let world = || {
            let (conn, v, _) = setup("sealed");
            conn.execute_batch(
                "INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes,
                                      status)
                 VALUES ('R1', 'uuid-r1', 'lto', 'lto0', 1000, 'sealed');",
            )
            .unwrap();
            let r1 = conn.last_insert_rowid();
            (conn, v, r1)
        };
        let facts = |conn: &Connection| -> Vec<String> {
            let plan = crate::destructive::volume::plan_retire(conn, LABEL, true).unwrap();
            match plan.tier(conn, &config).unwrap() {
                Tier::Two { below_policy } => below_policy,
                Tier::One => Vec::new(),
            }
        };

        let (conn, _, r1) = world();
        assert!(facts(&conn).is_empty(), "control: no import");
        import(&conn, true, &[(r1, "R1")]);
        let (said, heard) = crate::progress::heard::during(|| facts(&conn));
        assert_eq!(said.len(), 1, "{said:?}");
        for part in [
            "from /b/old.db and the import is not settled",
            "\"R1\" (erased) out of service",
            "A copy this gives up may be the last real one",
        ] {
            assert!(said[0].contains(part), "{}", said[0]);
        }
        assert!(
            heard.stderr.contains(&format!("warning: {}", said[0])),
            "{:?}",
            heard.stderr
        );
        let asked = Globals {
            json: true,
            ..Globals::default()
        };
        let err = volume_retire(&conn, &config, LABEL, asked).expect_err("no consent");
        assert!(err.to_string().contains(&said[0]), "{err}");
        let (_, payload, _) =
            as_main_reports_it(&["tapectl", "--json", "volume", "retire", LABEL], err);
        assert_eq!(payload.unwrap()["version_conflicts"], serde_json::json!([]));
        // Given up already, the doubtful one is no fact any more.
        conn.execute("UPDATE volumes SET status = 'retired' WHERE id = ?1", [r1])
            .unwrap();
        assert!(facts(&conn).is_empty());
        conn.execute("UPDATE volumes SET status = 'sealed' WHERE id = ?1", [r1])
            .unwrap();
        settle_imports(&conn).unwrap();
        assert!(facts(&conn).is_empty(), "settled");

        // The only one in doubt is the one given up.
        let (conn, v, _) = world();
        import(&conn, true, &[(v, LABEL)]);
        assert!(facts(&conn).is_empty());

        // Compared with nothing: which came back is not known.
        let (conn, _, _) = world();
        import(&conn, false, &[]);
        let said = facts(&conn);
        assert!(
            said.len() == 1 && said[0].contains("what it brought back into service may be no copy"),
            "{said:?}"
        );
    }

    mod version_conflicts_given_up {
        use super::floor_read_again::status_of;
        use super::volume_unretire_inverse::{setup, BARCODE, LABEL};
        use super::*;
        use crate::volume::rebuild::{mark_for_test, version_conflicts_pending};

        const FACT: &str = "volume \"L6-BACK\" holds unit \"photos\" v3 with other content than \
                            the catalog's v3: it is not counted as a copy, and no other copy of \
                            that content is known";

        fn tier_two(tier: Tier) -> Vec<String> {
            match tier {
                Tier::Two { below_policy } => below_policy,
                Tier::One => panic!("Tier 2 expected"),
            }
        }

        /// `volume retire`: the dry run shows it, a run with no terminal and
        /// no `--yes` is refused with it (the key in its `--json`), `--yes`
        /// passes it. Given up, the mark is answered; returned to service by
        /// `volume unretire`, it is open again, with nothing written for
        /// either: the reader asks the volume's status.
        #[test]
        fn volume_retire_carries_the_fact_and_unretire_reopens_the_mark() {
            let (conn, v, _) = setup("sealed");
            let config = Config::default();
            // Control: no mark, no gate.
            let plan = crate::destructive::volume::plan_retire(&conn, LABEL, true).unwrap();
            assert!(matches!(plan.tier(&conn, &config).unwrap(), Tier::One));
            mark_for_test(&conn, LABEL, "differ");

            let (plan, heard) = crate::progress::heard::during(|| {
                crate::destructive::volume::plan_retire(&conn, LABEL, true).unwrap()
            });
            assert_eq!(
                heard.stderr,
                vec![format!("warning: {FACT}")],
                "the impact line"
            );
            assert_eq!(tier_two(plan.tier(&conn, &config).unwrap()), vec![FACT]);
            let dry = Globals {
                dry_run: true,
                ..Globals::default()
            };
            volume_retire(&conn, &config, LABEL, dry).expect("a dry run");
            assert_eq!(status_of(&conn, "volumes", v), "sealed");

            let json = Globals {
                json: true,
                ..Globals::default()
            };
            let err = volume_retire(&conn, &config, LABEL, json).expect_err("no consent");
            assert!(err.to_string().contains(FACT), "{err}");
            let (code, payload, _) =
                as_main_reports_it(&["tapectl", "--json", "volume", "retire", LABEL], err);
            let payload = payload.expect("the refusal's object");
            assert_eq!(code, 2);
            assert_eq!(
                payload["version_conflicts"][0]["unit"], "photos",
                "{payload}"
            );
            assert_eq!(payload["version_conflicts"][0]["verdict"], "differ");
            assert_eq!(payload["version_conflicts"][0]["reason"], FACT);
            assert_eq!(status_of(&conn, "volumes", v), "sealed");

            super::volume_unretire_inverse::retire(&conn);
            assert_eq!(status_of(&conn, "volumes", v), "retired");
            assert!(version_conflicts_pending(&conn, None).unwrap().is_empty());
            volume_unretire(&conn, LABEL, Globals::default()).expect("returned to service");
            let open = version_conflicts_pending(&conn, Some(v)).unwrap();
            assert_eq!(open.len(), 1, "open again: {open:?}");
            assert_eq!(open[0].fact(), FACT);
        }

        /// `cartridge retire` and `cartridge mark-erased` of the cartridge
        /// that volume is on: the same fact, and the same refusal without
        /// consent. A refused unit's mark is said in its own words.
        #[test]
        fn cartridge_retire_and_mark_erased_carry_the_fact() {
            let (conn, v, _) = setup("sealed");
            let config = Config::default();
            mark_for_test(&conn, LABEL, "refused");
            let refused = version_conflicts_pending(&conn, Some(v)).unwrap()[0].fact();
            assert!(
                refused.contains("refused as another unit of that name")
                    && refused.contains("no other copy of that content is known"),
                "{refused}"
            );
            let crate::destructive::cartridge::CartridgeRetirePlan::Retire(retire) =
                crate::destructive::cartridge::plan_retire(&conn, BARCODE, true).unwrap()
            else {
                panic!("a plan to retire");
            };
            assert!(tier_two(retire.tier(&conn, &config).unwrap()).contains(&refused));
            let erase =
                crate::destructive::cartridge::plan_mark_erased(&conn, BARCODE, true).unwrap();
            assert!(tier_two(erase.tier(&conn, &config).unwrap()).contains(&refused));

            let asked = Globals {
                json: true,
                ..Globals::default()
            };
            for err in [
                crate::cli::cartridge::cartridge_retire(
                    &conn, &config, BARCODE, None, false, asked,
                )
                .expect_err("no consent"),
                crate::cli::cartridge::cartridge_mark_erased(&conn, &config, BARCODE, false, asked)
                    .expect_err("no consent"),
            ] {
                assert!(err.to_string().contains(&refused), "{err}");
                let payload = crate::error::json_payload(&anyhow::Error::from(err))
                    .cloned()
                    .expect("the refusal's object");
                assert_eq!(payload["version_conflicts"][0]["verdict"], "refused");
            }
            assert_eq!(status_of(&conn, "volumes", v), "sealed");
            // `--yes` passes both; marked erased, the volume is given up.
            let yes = Globals {
                yes: true,
                ..Globals::default()
            };
            crate::cli::cartridge::cartridge_mark_erased(&conn, &config, BARCODE, false, yes)
                .expect("--yes passes it");
            assert_eq!(status_of(&conn, "volumes", v), "erased");
            assert!(version_conflicts_pending(&conn, None).unwrap().is_empty());
        }
    }
}
