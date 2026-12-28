use rusqlite::{params, Connection, OptionalExtension};

use crate::config::Config;
use crate::db::models::Unit;
use crate::error::Result;
use crate::policy::{self, ResolvedPolicy};

/// Run policy compliance audit. Returns exit code: 0=clean, 1=warnings, 2=violations.
pub fn run(
    conn: &Connection,
    config: &Config,
    keys_dir: &std::path::Path,
    unit_filter: Option<&str>,
    action_plan: bool,
    json_output: bool,
) -> Result<i32> {
    let (violations, warnings) = collect_findings_in(conn, config, Some(keys_dir), unit_filter)?;

    // Output
    let exit_code = if !violations.is_empty() {
        2
    } else if !warnings.is_empty() {
        1
    } else {
        0
    };

    print!(
        "{}",
        render(
            &violations,
            &warnings,
            exit_code,
            action_plan,
            json_output,
            unit_filter
        )
    );

    Ok(exit_code)
}

/// Render `audit`'s complete stdout as a string, so the output contract is
/// assertable without capturing stdout.
///
/// In `--json` mode the returned string is a *single* parseable JSON object
/// and nothing else — §2.20 specifies JSON "for scripting", so any extra
/// human-readable line makes the stream unparseable for every consumer that
/// pipes it. That is not hypothetical: extracting `collect_findings` out of
/// `run` (issue #56) hoisted the trailing summary line out of the non-JSON
/// branch and silently broke exactly this. `json_output_is_a_single_parseable_object`
/// pins it.
///
/// The human form lists the findings, then, with `--action-plan`, one `fix:`
/// line per distinct remedy, naming the units it is for: five staged units
/// owe one `volume write`, not five copies of it (ADR-0012 item 220). Without
/// `--action-plan`, an audit that found anything ends by naming it.
fn render(
    violations: &[AuditFinding],
    warnings: &[AuditFinding],
    exit_code: i32,
    action_plan: bool,
    json_output: bool,
    unit_filter: Option<&str>,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    if json_output {
        let findings: Vec<serde_json::Value> = violations
            .iter()
            .map(|f| finding_json(f, "violation"))
            .chain(warnings.iter().map(|f| finding_json(f, "warning")))
            .collect();
        // Pretty, as every --json document (ADR-0012 item 212).
        let doc = serde_json::json!({
            "exit_code": exit_code,
            "violations": violations.len(),
            "warnings": warnings.len(),
            "findings": findings,
        });
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&doc).expect("a JSON value renders")
        );
        return out;
    }

    let found = !(violations.is_empty() && warnings.is_empty());
    if !found {
        let _ = writeln!(out, "audit: clean");
    } else {
        if !violations.is_empty() {
            let _ = writeln!(out, "VIOLATIONS ({}):", violations.len());
            for f in violations {
                let _ = writeln!(out, "  [{}] {}: {}", f.check, f.unit, f.message);
            }
        }
        if !warnings.is_empty() {
            let _ = writeln!(out, "WARNINGS ({}):", warnings.len());
            for f in warnings {
                let _ = writeln!(out, "  [{}] {}: {}", f.check, f.unit, f.message);
            }
        }
        if action_plan {
            let fixes = distinct_fixes(violations.iter().chain(warnings));
            let _ = writeln!(
                out,
                "ACTION PLAN ({}):",
                crate::render::plural(fixes.len() as i64, "fix", "fixes")
            );
            for (action, subjects) in &fixes {
                let _ = writeln!(out, "  fix: {action} — for {}", subjects_phrase(subjects));
            }
        }
    }
    let _ = writeln!(
        out,
        "audit: {}, {} (exit {})",
        crate::render::plural(violations.len() as i64, "violation", "violations"),
        crate::render::plural(warnings.len() as i64, "warning", "warnings"),
        exit_code,
    );
    if found && !action_plan {
        let _ = writeln!(
            out,
            "for the fixes: tapectl audit --action-plan{}",
            unit_filter
                .map(|u| format!(" --unit {u}"))
                .unwrap_or_default()
        );
    }
    out
}

/// Each distinct remedy once, in the order first found, with the subjects
/// (units, `volume:L`, `archive`) whose findings it fixes, each named once.
fn distinct_fixes<'a>(
    findings: impl Iterator<Item = &'a AuditFinding>,
) -> Vec<(&'a str, Vec<&'a str>)> {
    let mut fixes: Vec<(&str, Vec<&str>)> = Vec::new();
    for f in findings {
        let (action, unit) = (f.action.as_str(), f.unit.as_str());
        match fixes.iter_mut().find(|fix| fix.0 == action) {
            Some(fix) => {
                if !fix.1.contains(&unit) {
                    fix.1.push(unit);
                }
            }
            None => fixes.push((action, vec![unit])),
        }
    }
    fixes
}

/// `photos`, `3 units: a, b, c`, or the subjects as the findings name them
/// when they are not all units (`volume:L6-0001, archive`, `drive:<serial>`).
fn subjects_phrase(subjects: &[&str]) -> String {
    let all_units = subjects.iter().all(|s| {
        *s != "archive"
            && !s.starts_with("volume:")
            && !s.starts_with("cartridge:")
            && !s.starts_with("drive:")
    });
    if subjects.len() > 1 && all_units {
        format!(
            "{}: {}",
            crate::render::plural(subjects.len() as i64, "unit", "units"),
            subjects.join(", ")
        )
    } else {
        subjects.join(", ")
    }
}

/// Every per-unit check's `statuses` except `dirty` (issue #138): `active`,
/// `tape_only` and `missing` -- every unit status there is (`retired`, which
/// no check audited, left the schema in migration 026, issue #362). `tape_only`
/// means "the source is deleted; the tape is all there is", which is the
/// moment coverage/encryption/verify-age/escrow matter most, and `missing`
/// ("source path gone, not yet declared tape-only") is the same situation
/// with less paperwork.
pub(crate) const ACTIVE_TAPE_ONLY_MISSING: &[&str] = &["active", "tape_only", "missing"];

/// Everything a check function reads, gathered once per [`collect_findings`]
/// call so no check needs its own `conn.prepare` boilerplate for context
/// that is identical across every check.
struct Ctx<'a> {
    conn: &'a Connection,
    config: &'a Config,
    /// The registered escrow public key (ADR-0005), if any.
    escrow: Option<&'a str>,
    /// `report::dirty_rows`'s scan, computed once for all units.
    dirty_rows: &'a [crate::cli::report::DirtyRow],
    /// Every tenant's name and keys (`policy::tenancy::tenant_directory`),
    /// read once for the `tenancy` check rather than per unit.
    tenants: &'a std::collections::BTreeMap<i64, (String, Vec<String>)>,
    /// Every unit's written stage sets
    /// (`policy::tenancy::written_stage_sets`), one read for all units.
    written_sets: &'a std::collections::BTreeMap<i64, Vec<crate::policy::tenancy::WrittenSet>>,
    unit_filter: Option<&'a str>,
    /// The CURRENT unit's resolved policy (issue #274), while
    /// `collect_findings`'s per-unit loop is running -- `None` outside it
    /// (the archive-wide `Scope::Archive` checks never resolve any single
    /// unit's policy, so they never read this). Always `Some` for every
    /// `Scope::PerUnit` check, regardless of that check's own
    /// `needs_policy`: a `policy::resolve` failure already `continue`s past
    /// the whole unit before any `CHECKS` row runs (see below), so the
    /// value exists whether or not a given check's own trigger condition
    /// depends on it. This exists so `check_escrow_coverage` -- whose own
    /// firing condition genuinely does not depend on policy, hence
    /// `needs_policy: false` -- can still pass the resolved `min_copies`
    /// through to `restage_action`'s remedy wording without a second
    /// `policy::resolve` call (issue #96).
    resolved: Option<&'a ResolvedPolicy>,
    /// The home's `keys/`, for `key_files`; `None` where a test of another
    /// check has no home.
    keys_dir: Option<&'a std::path::Path>,
    /// The configured collections' roots, read once (review 17 U3): a unit
    /// no tape holds that lies under one is fixed by that collection's run,
    /// the command `status` gives for it.
    collections: &'a crate::collection::Roots,
    /// Every open mark (`db::marks`), read once for the checks that show
    /// one, `version_conflict` and `catalog_imported`. Empty under `--unit`,
    /// where neither runs.
    marks: &'a [crate::db::marks::OpenMark],
    /// How many copies short of its floor `copy_count` found the CURRENT
    /// unit; 0 when it found none short, and outside the per-unit loop.
    /// `location_presence` runs after it and reads this, so that the copies
    /// the count asks beyond the named places are said in the one fix
    /// (review 17 U3) with no second count.
    copies_short: &'a std::cell::Cell<i64>,
}

/// One check's contribution to the audit's finding lists.
#[derive(Default)]
struct Findings {
    violations: Vec<AuditFinding>,
    warnings: Vec<AuditFinding>,
}

impl<'a> Ctx<'a> {
    /// The configured collection `unit` lies under, if any.
    fn collection_of(&self, unit: &Unit) -> Option<&'a str> {
        self.collections.collection_of(unit.current_path.as_deref())
    }

    /// [`Dest::ANYWHERE`] for `unit`: no place named, its collection known.
    fn anywhere(&self, unit: &Unit) -> Dest<'a> {
        Dest::ANYWHERE.in_collection(self.collection_of(unit))
    }
}

impl Findings {
    fn extend_into(self, violations: &mut Vec<AuditFinding>, warnings: &mut Vec<AuditFinding>) {
        violations.extend(self.violations);
        warnings.extend(self.warnings);
    }
}

type PerUnitFn = fn(&Ctx<'_>, &Unit, Option<&ResolvedPolicy>) -> Result<Findings>;
type ArchiveFn = fn(&Ctx<'_>) -> Result<Findings>;

/// The two shapes a check comes in (issue #138 / C4 architecture review):
/// most checks read one unit (and usually its resolved policy); three read
/// the whole archive and run once regardless of how many units exist.
enum Scope {
    PerUnit {
        /// Unit statuses this check runs for.
        statuses: &'static [&'static str],
        /// Whether the runner passes `Some(&resolved)` (true) or `None`
        /// (false) as the third argument — a check that never reads policy
        /// gets `None`, so its own signature honestly shows it does not
        /// depend on any particular resolved value.
        needs_policy: bool,
        run: PerUnitFn,
    },
    Archive {
        run: ArchiveFn,
    },
}

struct Check {
    // Read by `#[cfg(test)]` code (the table-shape tests below) and kept
    // for self-documentation and a future `--only <check>` filter (out of
    // scope here) — never by the production runner itself, so the plain
    // `--lib`/`--bins` build sees it as unread.
    #[allow(dead_code)]
    name: &'static str,
    scope: Scope,
}

/// The checks `audit` runs and their scope, as data. Before this table
/// existed, real per-check scope lived only in a comment here (issue #138:
/// the code instead selected units with one command-wide filter, which is
/// how every `tape_only` unit went invisible to every check for a whole
/// milestone) while [`collect_findings`] ran every check inline in one
/// per-unit loop. Now the table below IS the scope, and the loop in
/// [`collect_findings`] just reads it. `policy_unresolvable` is not a row:
/// it is what the runner itself emits when `policy::resolve` fails, in
/// place of running any row in this table for that unit — see
/// [`collect_findings`].
const CHECKS: &[Check] = &[
    Check {
        name: "copy_count",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: true,
            run: check_copy_count,
        },
    },
    Check {
        name: "warehouse_copies",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: true,
            run: check_warehouse_copies,
        },
    },
    Check {
        name: "location_presence",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: true,
            run: check_location_presence,
        },
    },
    Check {
        // Issue #425: the other half of `unit mark-tape-only`'s location
        // gate. `location_presence` is the per-location targets (the resolved
        // `copies_at` map, an archive set's `required_locations` folded in,
        // #493) and returns early without any; this is `[defaults] min_locations`, a
        // count of distinct places that applies to every tape-only unit, set
        // or not, and not multiplied (ADR-0012 2026-10-12 item 46) — the
        // sibling of `copy_count` for places. The row runs for every status
        // like its siblings; `policy::coverage::location_floor` is the one
        // place that says only a `tape_only` unit has a floor, so the rule
        // is not stated twice.
        name: "location_count",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: false,
            run: check_location_count,
        },
    },
    Check {
        name: "verify_age",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: true,
            run: check_verify_age,
        },
    },
    Check {
        name: "escrow_coverage",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: false,
            run: check_escrow_coverage,
        },
    },
    Check {
        name: "no_archive",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: false,
            run: check_no_archive,
        },
    },
    Check {
        name: "dirty",
        scope: Scope::PerUnit {
            // `report::dirty_rows` derives its own unit set from
            // `list_units(.., Some("active"))`, so this was already the
            // effective scope (a tape-only/missing unit was simply absent
            // from `dirty_rows` and the lookup found nothing) — now it is
            // the enforced one too.
            statuses: &["active"],
            needs_policy: false,
            run: check_dirty,
        },
    },
    Check {
        // Review 15 Q5 (B7-3, ADR-0012 item 365): a unit whose source folder
        // is gone. `collection sync` marks a collection's unit `missing`; a
        // unit from `unit init` outside any collection stays `active` with
        // its folder gone, and the dirty scan calls that clean. Either way
        // the tapes are all there is, and nothing else says so. A warning.
        // A `tape_only` unit has no source by design: the row names it for
        // the #138 scope rule and finds nothing there.
        name: "source_missing",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: false,
            run: check_source_missing,
        },
    },
    Check {
        name: "encryption",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: true,
            run: check_encryption,
        },
    },
    Check {
        // #383: units.tenant_id against the dotfile and the written copies'
        // recipient lists (`policy::tenancy`). Advisory: warnings only.
        name: "tenancy",
        scope: Scope::PerUnit {
            statuses: ACTIVE_TAPE_ONLY_MISSING,
            needs_policy: false,
            run: check_tenancy,
        },
    },
    Check {
        name: "compaction_candidate",
        scope: Scope::Archive {
            run: check_compaction_candidate,
        },
    },
    Check {
        // Umbrella name for a single check whose one function
        // (`escrow_kit_findings`) emits one of two mutually exclusive
        // finding names, `escrow_kit_missing` or `escrow_kit_stale`,
        // depending which condition it finds (see that function).
        name: "escrow_kit",
        scope: Scope::Archive {
            run: check_escrow_kit,
        },
    },
    Check {
        name: "escrow_identity_mismatch",
        scope: Scope::Archive {
            run: check_escrow_identity_mismatch,
        },
    },
    Check {
        // Issue #421 (ADR-0012 2026-10-06 item 12): a cartridge whose
        // corrected read errors per GiB climb verify over verify.
        name: "read_error_trend",
        scope: Scope::Archive {
            run: check_read_error_trend,
        },
    },
    Check {
        // #548 (D18, ADR-0012 item 247): the heir path is proven by a drill,
        // and a drill is a recorded event (`drill record`). None recorded, or
        // the newest older than `[defaults] drill_interval_days`, is a
        // warning; a catalog whose volumes hold no written bytes has nothing to drill.
        name: "drill_age",
        scope: Scope::Archive {
            run: check_drill_age,
        },
    },
    Check {
        name: "no_full_verify",
        scope: Scope::Archive {
            run: check_no_full_verify,
        },
    },
    Check {
        // Issue #454 (ADR-0012 2026-10-15 (later) item 67): the per-VOLUME
        // clock. `verify_age` judges a unit by its newest readback anywhere,
        // so a fresh home copy hides an offsite copy nobody has read for
        // years; this names the stale volume and where to fetch it.
        name: "volume_verify_age",
        scope: Scope::Archive {
            run: check_volume_verify_age,
        },
    },
    Check {
        // Review 15 Q5 (B7-2, ADR-0012 item 365): a volume whose newest full
        // readback failed, which an older pass would otherwise keep fresh.
        name: "last_verify_failed",
        scope: Scope::Archive {
            run: check_last_verify_failed,
        },
    },
    Check {
        // r33 (the CTO's ruling of 2026-12-22): a version a tape holds that
        // a rebuild did not record as the catalog's, until it is settled.
        name: "version_conflict",
        scope: Scope::Archive {
            run: check_version_conflict,
        },
    },
    Check {
        // The owner's ruling of 2026-12-23: a catalog put back from a backup
        // says so until `db settle-import`.
        name: "catalog_imported",
        scope: Scope::Archive {
            run: check_catalog_imported,
        },
    },
    Check {
        // C-1 (the owner's ruling of 2026-12-23): a key file under `keys/`
        // that is not the key the catalog records, or is gone. Scoped to
        // the archive: one finding per key.
        name: "key_files",
        scope: Scope::Archive {
            run: check_key_files,
        },
    },
    Check {
        // Issue #308 (ADR-0012, 2026-10-07 item 29): a raised TapeAlert
        // on a live volume's cartridge (`policy::tape_alerts`).
        name: "tape_alert",
        scope: Scope::Archive {
            run: check_tape_alert,
        },
    },
    Check {
        // #534 (ADR-0012 item 247): a folder under a collection root that is
        // not a unit has no copy, and nothing else sees it between
        // `collection sync` runs. A warning, scoped to the archive.
        name: "collection_unsynced",
        scope: Scope::Archive {
            run: check_collection_unsynced,
        },
    },
    Check {
        // #420 (layout-session.md, `volumes.ended_after`): the invariants of
        // a short-sealed volume's rows, and (#478, X27; ADR-0012 item 288)
        // those of a `range` row and of a `completed` one. Umbrella name for
        // one function (`short_seal_findings`) that emits
        // `completed_past_ending`, `completed_without_every_slice`,
        // `range_written_past_ending`, `range_not_one_run` or
        // `range_without_written_slice`, one finding per volume and kind.
        name: "short_seal",
        scope: Scope::Archive {
            run: check_short_seal,
        },
    },
    Check {
        // #478 (ADR-0012 item 128; layout-session.md, "Promotion and the
        // retire floor"): a spanning version not yet promoted, the slices it
        // is missing and the tapes holding the rest.
        name: "span_in_progress",
        scope: Scope::Archive {
            run: check_span_in_progress,
        },
    },
];

/// Collect every audit finding for `unit_filter` (or all active units),
/// split into (violations, warnings). Extracted from [`run`] so tests can
/// assert on the actual finding set — `check` names, counts, which unit —
/// rather than only the collapsed exit code, which two different finding
/// combinations can produce identically.
///
/// `keys_dir`: the home's `keys/`, for the `key_files` check; `None` leaves
/// that one check out.
fn collect_findings_in(
    conn: &Connection,
    config: &Config,
    keys_dir: Option<&std::path::Path>,
    unit_filter: Option<&str>,
) -> Result<(Vec<AuditFinding>, Vec<AuditFinding>)> {
    let mut warnings: Vec<AuditFinding> = Vec::new();
    let mut violations: Vec<AuditFinding> = Vec::new();

    // The escrow recipient every *new* encryption gets (ADR-0005). `None` means
    // none is registered, in which case escrow_coverage below has nothing to
    // compare against and is skipped — the missing-escrow condition itself is
    // caught earlier, at stage time (#115).
    let escrow_pubkey = crate::db::queries::escrow_public_key(conn)?;

    // Get units to audit. Scope is PER CHECK (issue #138) — see `CHECKS`
    // above. With no single unit named, the candidate set is the union of
    // every `PerUnit` check's `statuses`, so a unit invisible to every
    // check never even has its policy resolved. An explicitly named unit
    // (`--unit`) bypasses this filter entirely, as before: naming a unit
    // always resolves its policy, even if its status then matches none of
    // today's checks.
    let units = if let Some(name) = unit_filter {
        let unit = crate::db::queries::get_unit_by_name(conn, name)?
            .ok_or_else(|| crate::error::TapectlError::UnitNotFound(name.to_string()))?;
        vec![unit]
    } else {
        let audited: std::collections::BTreeSet<&str> = CHECKS
            .iter()
            .filter_map(|c| match &c.scope {
                Scope::PerUnit { statuses, .. } => Some(statuses.iter().copied()),
                Scope::Archive { .. } => None,
            })
            .flatten()
            .collect();
        let mut all = crate::db::queries::list_units(conn, None, None)?;
        all.retain(|u| audited.contains(u.status.as_str()));
        all
    };

    // Dirty scan (design §2.20): computed once for all units (or the one
    // filtered unit) and indexed per-unit below, reusing the exact same
    // `fingerprint::classify`-backed scan `report dirty` uses rather than a
    // second implementation (issue #56 / the #33/#36/#48/#49/#89/#96
    // discipline: one predicate, one place).
    let dirty_rows =
        crate::cli::report::dirty_rows(conn, unit_filter, &config.defaults.global_excludes)?;

    let tenants = crate::policy::tenancy::tenant_directory(conn)?;
    let written_sets = crate::policy::tenancy::written_stage_sets(conn, None)?;

    let collections = crate::collection::Roots::of(config);
    let copies_short = std::cell::Cell::new(0);
    let marks = match unit_filter {
        None => crate::db::marks::open(conn, None)?,
        Some(_) => Vec::new(),
    };

    let ctx = Ctx {
        conn,
        config,
        escrow: escrow_pubkey.as_deref(),
        dirty_rows: &dirty_rows,
        tenants: &tenants,
        written_sets: &written_sets,
        unit_filter,
        keys_dir,
        collections: &collections,
        marks: &marks,
        copies_short: &copies_short,
        // Set per-unit below, inside the loop -- see `Ctx::resolved`'s doc.
        // The archive-wide checks after the loop read this same base `ctx`
        // unshadowed, so `resolved` stays `None` for them, correctly.
        resolved: None,
    };

    for unit in &units {
        // `audit` is advisory, never blocking (design: exit 0=clean,
        // 1=warn, 2=violation) — so a `resolve` failure (issue #59: a
        // malformed `.tapectl-unit.toml` `[policy] slice_size`, the only
        // layer `resolve` parses at USE time rather than at config load)
        // must degrade to a finding, not propagate and abort the whole
        // audit run. But `audit` also must never report a unit it never
        // actually checked as clean: with no resolved policy, none of
        // min_copies/required_locations/verify_interval_days/encrypt are
        // known, so every policy-dependent check below (copy_count,
        // location_presence, verify_age, encryption) is skipped for this
        // unit — and that gap is itself reported as a VIOLATION (an
        // unreadable policy is strictly worse than a known-noncompliant
        // unit, because the tool cannot even tell). This skips every OTHER
        // per-unit check for the unit too, not only the policy-dependent
        // ones — that was already true before this change (a `continue`
        // out of the whole per-unit loop body) and stays true now: no
        // `CHECKS` row runs for this unit at all.
        let resolved = match policy::resolve(conn, config, unit) {
            Ok(r) => r,
            Err(e) => {
                violations.push(AuditFinding {
                    unit: unit.name.clone(),
                    check: "policy_unresolvable".into(),
                    message: format!(
                        "policy could not be resolved ({e}); no per-unit check ran for this unit"
                    ),
                    // Issue #114: the action is derived from WHICH layer
                    // failed, not assumed to be the dotfile. It used to say
                    // "fix the [policy] section in <unit>/.tapectl-unit.toml"
                    // unconditionally — advice that sends the operator to
                    // edit a file that is not the problem when the real
                    // fault is a dangling archive_set_id or a bad value in
                    // config.toml's [defaults]. Anything that is not a
                    // PolicyUnresolvable keeps the old wording, since the
                    // dotfile remains the likeliest culprit for an
                    // unclassified failure.
                    action: match &e {
                        crate::error::TapectlError::PolicyUnresolvable { layer, .. } => {
                            layer.remedy(unit.current_path.as_deref(), config.split_file())
                        }
                        _ => crate::error::PolicyLayer::Dotfile
                            .remedy(unit.current_path.as_deref(), None),
                    },
                });
                continue;
            }
        };

        // Issue #274: rebind `ctx` for this unit's checks only, carrying
        // its just-resolved policy -- see `Ctx::resolved`'s doc. Every
        // field here is `Copy` (references / `Option<&str>`), so this is a
        // cheap repackaging, not a second `policy::resolve` or a mutation
        // of the outer `ctx` the archive-wide checks read after the loop.
        let ctx = Ctx {
            resolved: Some(&resolved),
            ..ctx
        };

        ctx.copies_short.set(0);
        let (first, first_warning) = (violations.len(), warnings.len());
        for check in CHECKS {
            if let Scope::PerUnit {
                statuses,
                needs_policy,
                run,
            } = &check.scope
            {
                if statuses.contains(&unit.status.as_str()) {
                    let policy_arg = if *needs_policy { Some(&resolved) } else { None };
                    run(&ctx, unit, policy_arg)?.extend_into(&mut violations, &mut warnings);
                }
            }
        }
        one_fix_per_missing_copy(&mut violations[first..], &mut warnings[first_warning..]);
    }
    ctx.copies_short.set(0);

    // Archive-wide checks (volume-level or archive-level, not per-unit): run
    // once, in table order, and only when auditing the whole archive — an
    // explicitly named unit (`--unit`) must not also report on every other
    // unit's volumes (unchanged from before this table existed).
    if ctx.unit_filter.is_none() {
        for check in CHECKS {
            if let Scope::Archive { run } = &check.scope {
                run(&ctx)?.extend_into(&mut violations, &mut warnings);
            }
        }
    }

    Ok((violations, warnings))
}

/// Review 17 U3: one unit's `copy_count` and `location_presence` findings
/// are about the same missing copies, counted two ways. Each gave a fix of
/// its own (`--move-to <location>` and `--move-to offsite`), so the plan
/// told the operator to write two cartridges where one was missing.
///
/// `copy_count` takes the fix of the unit's first `location_presence`
/// finding, which says where the copy goes and names every further copy
/// once: the other places short, and the copies the count asks beyond them
/// ([`Dest::extra`], from [`Ctx::copies_short`]). The findings themselves
/// are untouched (their checks, messages and number), so `--json` keeps its
/// shape and the exit code its meaning; the plan, which lists each distinct
/// fix once, lists one. A `dirty` warning that gave `copy_count`'s own fix (a
/// unit no tape holds, changed since its snapshot: [`check_dirty`]) goes on
/// sharing it.
///
/// `found` and `warned`: the violations and the warnings of one unit.
fn one_fix_per_missing_copy(found: &mut [AuditFinding], warned: &mut [AuditFinding]) {
    let Some(fix) = found
        .iter()
        .find(|f| f.check == "location_presence")
        .map(|f| f.action.clone())
    else {
        return;
    };
    for f in found.iter_mut().filter(|f| f.check == "copy_count") {
        let counted = std::mem::replace(&mut f.action, fix.clone());
        for w in warned
            .iter_mut()
            .filter(|w| w.check == "dirty" && w.action == counted)
        {
            w.action = fix.clone();
        }
    }
}

// ── Action-plan remedies that actually run (issue #209) ──
//
// `check_copy_count`, `check_location_presence`, `check_escrow_coverage`,
// `check_encryption` and `check_no_archive` used to hand the operator a
// fixed string built on a pre-ADR-0012 assumption: that a bare
// `tapectl stage create <unit>` (no `--version`) always has something to
// stage. It does not — `cli/stage.rs`'s no-`--version` arm selects only a
// `status = 'created'` snapshot, and `session.rs` flips a snapshot's
// status to `'current'` the moment a write of it seals (never back). Once
// that has happened once, the ONLY way a bare `stage create` finds a
// `'created'` row again is for `snapshot create` to mint a fresh one — and
// ADR-0012 makes `snapshot create` mint nothing when the walk matches the
// existing content. An unchanged unit whose stage set has since been
// released (`stage clean`) then cycles between two commands that each
// report success and change nothing, exactly as issue #209 (and its
// precedent, `destructive::refuse_last_eligible_copy`, issue #147)
// describes.
//
// The remedies below read the unit's actual current-snapshot state and
// name whichever command that state will actually accept:
//   - a stage set still holds live slices (`staging`/`staged`) -> nothing
//     needs restaging, just write what is already there;
//   - the content is fine but staging was released -> `volume
//     read-slices` pulls the identical ciphertext back without touching
//     the source (`copy_count`/`location_presence`: another copy of
//     already-good bytes is all that is needed);
//   - the content itself must change (unencrypted, or encrypted to a
//     recipient list `escrow_coverage`/`encryption` flag) -> `read-slices`
//     is never offered, because it reproduces the exact bytes the finding
//     says are wrong; only a genuine `stage create <unit> --version <n>`
//     (which re-runs tar against the unit's source path) produces new
//     ciphertext, preceded by `stage clean` when a live stage set would
//     otherwise block it (`cli/stage.rs`'s re-stage arm refuses while any
//     live slices exist for that version).
// A genuine re-stage needs the source on disk, so it is only offered for
// an `active` unit; `tape_only`/`missing` units (whose source is gone by
// definition) get an honest "cannot be re-staged" line instead of a
// command that would fail.

/// A unit's CURRENT-snapshot version numbers, each paired with whether
/// ANY of its stage sets still has live slices
/// ([`crate::staging::stage_set_has_live_slices`]). Grouped by version
/// rather than by stage-set row because #153 permits more than one
/// `'current'` snapshot per unit at once, and each is a distinct thing an
/// action string must address.
fn current_versions_live(conn: &Connection, unit_id: i64) -> Result<Vec<(i64, bool)>> {
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT s.version, ss.status FROM snapshots s
             JOIN stage_sets ss ON ss.snapshot_id = s.id
             WHERE s.unit_id = ?1 AND s.status = 'current'",
        )?
        .query_map(params![unit_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut live_by_version: std::collections::BTreeMap<i64, bool> = Default::default();
    for (version, status) in rows {
        let entry = live_by_version.entry(version).or_insert(false);
        *entry = *entry || crate::staging::stage_set_has_live_slices(&status);
    }
    Ok(live_by_version.into_iter().collect())
}

/// Where a copy recipe's new copy goes, its last step, and the further
/// copies its note names after the whole recipe.
#[derive(Clone, Copy)]
struct Dest<'a> {
    /// The location the new volume is moved to: a location's name, a
    /// placeholder (`<OTHER-LOCATION>`), or `None` when any place will do.
    location: Option<&'a str>,
    /// The places of the copies owed after the one the recipe's command
    /// writes, one new copy each (a place owed two is named twice):
    /// `location_presence`'s other short places.
    further: &'a [String],
    /// Copies owed beyond those, kept anywhere: what the copy floor asks
    /// that no named place does (review 17 U3).
    extra: i64,
    /// The configured collection the unit lies under. A unit no tape holds
    /// is then fixed by that collection's run, as `status` says (review 17
    /// U3), not by a `snapshot create && stage create && volume write` of
    /// its own.
    collection: Option<&'a str>,
}

impl Dest<'static> {
    /// No place named: `copy_count`'s remedy.
    const ANYWHERE: Self = Dest {
        location: None,
        further: &[],
        extra: 0,
        collection: None,
    };
}

impl<'a> Dest<'a> {
    fn at(location: &'a str) -> Self {
        Dest {
            location: Some(location),
            ..Dest::ANYWHERE
        }
    }

    /// `self`, for a unit under `collection` (if any).
    fn in_collection(self, collection: Option<&'a str>) -> Self {
        Dest { collection, ..self }
    }

    /// The note after a recipe that can be run again as it stands (a write
    /// of what is staged; a copy pulled back and written): each further copy
    /// named once.
    fn again(&self) -> String {
        let anywhere = match self.extra {
            0 => String::new(),
            n => format!(
                "for {}, kept wherever you choose",
                crate::render::plural(n, "more copy", "more copies")
            ),
        };
        match (self.further.is_empty(), anywhere.is_empty()) {
            (true, true) => String::new(),
            (false, true) => format!(
                " (then the same again, one new copy each, for: {})",
                self.further.join(", ")
            ),
            (true, false) => format!(" (then the same again {anywhere})"),
            (false, false) => format!(
                " (then the same again, one new copy each, for: {}; and {anywhere})",
                self.further.join(", ")
            ),
        }
    }

    /// The note after a FIRST copy's recipe. That recipe cannot be run again
    /// (the unit is by then snapshotted, staged and on one tape): each
    /// further copy is a write of the same staged data, which stays staged
    /// while the unit is short of its copies (`staging::release`). A re-stage's
    /// recipe is the same.
    fn then_writes(&self) -> String {
        let mut owed: Vec<String> = Vec::new();
        if !self.further.is_empty() {
            owed.push(format!("one each for: {}", self.further.join(", ")));
        }
        if self.extra > 0 {
            owed.push(format!("{} more, kept wherever you choose", self.extra));
        }
        if owed.is_empty() {
            return String::new();
        }
        format!(
            " (then each further copy is `tapectl volume write <NEW-LABEL> --init \
             --full-confirm --move-to <ITS-LOCATION>`, from the same staged data: {})",
            owed.join("; and ")
        )
    }

    /// The collection's run, the first copy of every pending unit under it:
    /// the command `status` gives, word for word when no place is named.
    fn collection_run(&self, collection: &str) -> String {
        let place = match self.location {
            None => "<LOCATION>".to_string(),
            Some(_) => self.place(),
        };
        // A run takes every pending unit of its collection, whatever place
        // each wants, so a second line running it finds nothing left.
        let whole = match self.location {
            None => "",
            Some(_) => {
                " (it takes every pending unit of the collection: where another fix here runs \
                 it too, run one, then audit again)"
            }
        };
        format!(
            "tapectl collection run {} --label <NEW-LABEL> --init --full-confirm --move-to \
             {place}{whole}{}",
            crate::unit::shell_word(collection),
            self.then_writes()
        )
    }

    /// The destination as one shell word: a real location's name quoted when
    /// it holds a space or another shell character (review round 9 W3), a
    /// `<PLACEHOLDER>` as it is.
    fn place(&self) -> String {
        match self.location {
            None => "<location>".to_string(),
            Some(l) if l.starts_with('<') && l.ends_with('>') => l.to_string(),
            Some(l) => crate::unit::shell_word(l),
        }
    }

    /// The one copy loop (ADR-0012 item 218) onto a second cartridge for a
    /// unit that has a copy already: init, write, full readback and the
    /// move to the named place in one command, then the note.
    fn write_other(&self) -> String {
        format!("{}{}", self.write_other_once(), self.again())
    }

    /// [`Dest::write_other`] with no note: the last step of a re-stage, whose
    /// note is [`Dest::then_writes`].
    fn write_other_once(&self) -> String {
        format!(
            "tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to {}",
            self.place()
        )
    }

    /// The one-command copy of everything staged onto a new cartridge
    /// (`volume write --init --full-confirm --move-to`, the form `collection
    /// status` and `volume write`'s help give), then the note. It names no
    /// unit, so the same remedy for several units collapses into one line.
    fn write_new(&self) -> String {
        format!("{}{}", self.write_new_once(), self.again())
    }

    /// [`Dest::write_new`] with no note: the last step of a chain whose note
    /// is [`Dest::then_writes`].
    fn write_new_once(&self) -> String {
        format!(
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to {}",
            self.place()
        )
    }
}

/// The remedy for "this unit needs another copy of its CURRENT-snapshot
/// content" — `copy_count`, `location_presence` and `location_count`. The
/// content itself is not in question, so a live stage set can be written
/// as-is and a released one can be pulled back byte-for-byte with
/// `read-slices`. `dest` says where the new copy goes.
fn additional_copy_action(conn: &Connection, unit: &Unit, dest: &Dest<'_>) -> Result<String> {
    let versions = current_versions_live(conn, unit.id)?;
    if versions.is_empty() {
        // No current snapshot: no tape holds the unit yet, so this is its
        // first copy, and the remedy is the one `no_archive` gives — for a
        // staged unit the write alone, never a `stage create` that finds
        // nothing to stage (ADR-0012 item 220).
        return first_copy_action(conn, unit, dest);
    }

    let gone = source_gone(unit);
    let mut steps: Vec<String> = Vec::new();
    let mut stuck: Vec<i64> = Vec::new();
    let mut any_ready = false;
    let mut restaged = false;

    for (version, live) in &versions {
        if *live {
            any_ready = true;
            continue;
        }
        match policy::coverage::in_service_copy_of_version(conn, unit.id, *version)? {
            Some(label) => {
                steps.push(format!(
                    "tapectl volume read-slices {} --from {label} --version {version}",
                    unit.name
                ));
                any_ready = true;
            }
            None if unit.status == "active" && !gone => {
                steps.push(format!(
                    "tapectl stage create {} --version {version}",
                    unit.name
                ));
                restaged = true;
                any_ready = true;
            }
            None => stuck.push(*version),
        }
    }

    if !any_ready {
        if gone {
            return put_source_back(conn, unit);
        }
        let vs = stuck
            .iter()
            .map(|v| format!("v{v}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(format!(
            "no recoverable copy of {vs} was found in staging or on any in-service volume, \
             and unit \"{}\" is not active — investigate with `tapectl catalog locate {}`",
            unit.name, unit.name
        ));
    }

    // Not "the same again" after a re-stage: `stage create --version` refuses
    // a version whose staged data is there, as it is once this has run.
    steps.push(if restaged {
        format!("{}{}", dest.write_other_once(), dest.then_writes())
    } else {
        dest.write_other()
    });
    let mut action = steps.join(" && ");

    if !stuck.is_empty() {
        let vs = stuck
            .iter()
            .map(|v| format!("v{v}"))
            .collect::<Vec<_>>()
            .join(", ");
        action.push_str(&format!(
            " (this does not cover {vs}, which has no recoverable copy and cannot be \
             re-staged because {})",
            if gone {
                format!("the source folder of unit \"{}\" is not there", unit.name)
            } else {
                format!("unit \"{}\" is not active", unit.name)
            }
        ));
    }
    Ok(action)
}

/// `copy_count`'s remedy for `unit`, for `status`'s next command (#539): one
/// source of the command, so the home screen never suggests what `audit`
/// would not. `collection`: the configured collection the unit lies under,
/// as [`Ctx::collection_of`] finds it, whose run is the first copy of a unit
/// no tape holds.
pub(crate) fn under_copied_remedy(
    conn: &Connection,
    unit: &Unit,
    collection: Option<&str>,
) -> Result<String> {
    additional_copy_action(conn, unit, &Dest::ANYWHERE.in_collection(collection))
}

/// The run of `collection`, no place named: `status`'s command for a pending
/// unit under it, and [`under_copied_remedy`]'s for one no tape holds, word
/// for word.
pub(crate) fn collection_run(collection: &str) -> String {
    Dest::ANYWHERE.collection_run(collection)
}

/// The remedy for "this unit's CURRENT-snapshot content at version
/// `versions` must be re-encrypted" — `escrow_coverage` (one gapped
/// volume, one version) and `encryption` (every current version still
/// carrying an unencrypted stage set). Never offers `read-slices`: it
/// would reproduce the exact ciphertext/recipient list the finding says
/// is wrong.
///
/// `tapectl stage clean --unit <name> --version <v>` is prefixed, one
/// invocation per live version, exactly when that named version still has
/// live slices blocking a re-stage — every stage set that can reach this
/// function already has a completed write (that is how the finding fired),
/// so releasing it is always safe for the write this same recipe ends
/// with. Issue #278: the clean is scoped to this unit AND this one
/// version (`CleanScope::UnitVersion`, `src/staging/clean.rs`), not the
/// whole unit (issue #274's earlier, unit-only scoping) — a pasted recipe
/// can therefore never reach past the version it names into a DIFFERENT,
/// possibly never-written version of the SAME unit. It is `--force`d
/// exactly when this unit is itself below its own resolved `min_copies` —
/// the one case where a bare `stage clean` would retain rather than
/// release (ADR-0012's 2026-09-21 amendment, issue #262), which would
/// otherwise leave the following `stage create --version` refusing on a
/// still-live stage set. Forcing it here is deliberately narrower than
/// both the archive-wide `--force` and issue #274's unit-wide `--force`:
/// it can only ever touch the one (unit, version) pair named in scope, and
/// the copy this recipe's final `volume write` step produces is exactly
/// the copy that shortfall requires — so releasing early costs nothing.
fn restage_action(
    conn: &Connection,
    unit: &Unit,
    versions: &[i64],
    extra: &str,
    resolved: &ResolvedPolicy,
) -> Result<String> {
    if unit.status != "active" {
        let vs = versions
            .iter()
            .map(|v| format!("v{v}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(format!(
            "unit \"{}\" is not active, so {vs} cannot be re-staged from source — \
             investigate with `tapectl catalog locate {}`",
            unit.name, unit.name
        ));
    }

    let live_by_version: std::collections::HashMap<i64, bool> =
        current_versions_live(conn, unit.id)?.into_iter().collect();
    let live_versions: Vec<i64> = versions
        .iter()
        .copied()
        .filter(|v| live_by_version.get(v).copied().unwrap_or(false))
        .collect();
    let any_live = !live_versions.is_empty();

    // Issue #274: the same `copy_count_for_unit` derivation
    // `check_copy_count`/`under_copied_release_candidates` use (issue
    // #96) — never a second count — against the same floor (#493, ADR-0012
    // item 149: the larger of `min_copies` and the `copies_at` sum). The
    // unit is active here, so the tape-only multiplier is 1 and the floor
    // is its base.
    let floor = resolved.copy_floor_base();
    let under_copied = copy_count_for_unit(conn, unit.id)? < floor;

    let mut steps: Vec<String> = Vec::new();
    for v in &live_versions {
        if under_copied {
            steps.push(format!(
                "tapectl stage clean --unit {} --version {v} --force",
                unit.name
            ));
        } else {
            steps.push(format!(
                "tapectl stage clean --unit {} --version {v}",
                unit.name
            ));
        }
    }
    for v in versions {
        steps.push(format!("tapectl stage create {} --version {v}", unit.name));
    }
    steps.push(format!("{}{extra}", Dest::ANYWHERE.write_other()));
    let mut action = steps.join(" && ");

    if any_live && under_copied {
        action.push_str(&format!(
            " (\"{}\" is below its policy's copy floor of {floor}, so a bare clean would \
             retain its staged bytes -- --force releases them here because the write below \
             creates the required copy)",
            unit.name
        ));
    }
    Ok(action)
}

// Check copy count. Routes through the same ADR-0004 eligibility predicate
// (issue #89) the gates use, so `audit` and `unit
// mark-tape-only`/`snapshot mark-reclaimable` can never disagree about how
// many copies a unit has. The floor is `policy::coverage::copy_floor`'s, the one
// tape-only rule those gates ask too (ADR-0012 2026-10-12 item 43): a
// tape-only unit needs `min_copies` times the multiplier.
fn check_copy_count(
    ctx: &Ctx<'_>,
    unit: &Unit,
    policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let resolved = policy.expect("copy_count is a needs_policy check");
    let mut f = Findings::default();
    let copy_count = copy_count_for_unit(ctx.conn, unit.id)?;
    let needed = policy::coverage::copy_floor(ctx.config, resolved.copy_floor_base(), &unit.status);

    if copy_count < needed {
        // For `location_presence`, which runs next (review 17 U3).
        ctx.copies_short.set(needed - copy_count);
        // A real plural (ADR-0012 item 212): "has 1 copy", "has 2 copies".
        let mut message = format!(
            "has {}, needs {needed}{}",
            crate::render::plural(copy_count, "copy", "copies"),
            policy::coverage::tape_only_note(ctx.config, &unit.status)
        );
        // ADR-0012 item 220: a unit no tape holds a current version of is
        // reported here once, saying why, rather than here and again as
        // `no_archive`. Asked only at zero copies, so a covered unit pays
        // nothing for it. The `has N copy`/`has N copies` start stays:
        // scripts read it.
        if copy_count == 0 {
            if let Some(unwritten) = Unwritten::of(ctx.conn, unit)? {
                message.push_str(&format!(": {}", unwritten.describe()));
            }
        }
        f.violations.push(AuditFinding {
            unit: unit.name.clone(),
            check: "copy_count".into(),
            message,
            action: additional_copy_action(ctx.conn, unit, &ctx.anywhere(unit))?,
        });
    }
    Ok(f)
}

// Check warehouse copies (ADR-0006, issue #73). VIOLATION, not warning, and
// for the same reason the copy-count shortfall above is one: it is the
// identical failure -- fewer durable copies than policy demands -- and it
// can only fire when an operator has explicitly set `warehouse_copies > 0`
// somewhere in the chain (the default is 0, so an all-tape fleet never sees
// this check). ADR-0004 is not weakened: `audit` remains advisory, exit
// code 2 as before, nothing is gated or refused.
fn check_warehouse_copies(
    ctx: &Ctx<'_>,
    unit: &Unit,
    policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let resolved = policy.expect("warehouse_copies is a needs_policy check");
    let mut f = Findings::default();
    if resolved.warehouse_copies > 0 {
        let deposits = deposit_count_for_unit(ctx.conn, unit.id)?;
        if deposits < resolved.warehouse_copies {
            f.violations.push(AuditFinding {
                unit: unit.name.clone(),
                check: "warehouse_copies".into(),
                message: format!(
                    "has {}, needs {}",
                    crate::render::plural(deposits, "warehouse deposit", "warehouse deposits"),
                    resolved.warehouse_copies
                ),
                action: "copy the volume's bytes out by the documented external procedure, then: tapectl volume deposit add <LABEL> --to <warehouse-location>"
                    .to_string(),
            });
        }
    }
    Ok(f)
}

// Check location presence BY NAME (issue #348). Copies at two places that
// are not the two the policy names do not satisfy it — the check used to
// compare only the count. Since #493 (ADR-0012 items 149, 156 and 160) the
// names and their counts are the resolved `copies_at` map, the one source of
// per-location targets (an archive set's `required_locations` is folded into
// it at one copy each), so a location the map asks 2 copies of needs 2, and a
// name a dotfile's map replaced is not asked for. The predicate is
// `policy::coverage::short_of_copies_at`, the one `--policy-aware` and
// `report needs` judge by.
fn check_location_presence(
    ctx: &Ctx<'_>,
    unit: &Unit,
    policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let resolved = policy.expect("location_presence is a needs_policy check");
    let mut f = Findings::default();
    if resolved.copies_at.values().all(|n| *n <= 0) {
        return Ok(f);
    }

    // ADR-0012 2026-10-07 item 34, item 149: a tape-only unit needs the
    // multiplier's copies at each location, as `snapshot mark-reclaimable`
    // asks.
    let short = policy::coverage::short_of_copies_at(
        ctx.conn,
        ctx.config,
        policy::coverage::NamedScope::Unit(unit.id),
        resolved,
        &unit.status,
        None,
    )?;
    let requires = policy::coverage::describe_targets(&resolved.copies_at);
    // Review 17 U3: the copies the count asks beyond what the named places
    // are short of. They are owed too, and said once: in the note of this
    // unit's first fix here, which `copy_count`'s finding then shares
    // (`one_fix_per_missing_copy`).
    let places_short: i64 = short.iter().map(|s| s.short_by()).sum();
    let mut extra = (ctx.copies_short.get() - places_short).max(0);
    // A fix writes one copy to its first place; every other copy a place is
    // short of is named after it, a place owed two named twice.
    let owed = |places: &[&policy::coverage::LocationShort]| -> Vec<String> {
        places
            .iter()
            .flat_map(|s| std::iter::repeat_n(s.location.clone(), s.short_by().max(1) as usize))
            .skip(1)
            .collect()
    };
    let none_there: Vec<&policy::coverage::LocationShort> =
        short.iter().filter(|s| s.copies == 0).collect();
    let missing: Vec<&str> = none_there.iter().map(|s| s.location.as_str()).collect();
    if !missing.is_empty() {
        let location_count = location_count_for_unit(ctx.conn, unit.id)?;
        // The remedy's last step says where the new copy goes. One copy can
        // only be shelved at one place, so with several names missing the
        // recipe is repeated per location, which the note says.
        let further = owed(&none_there);
        let dest = Dest {
            location: Some(missing[0]),
            further: &further,
            extra: std::mem::take(&mut extra),
            collection: ctx.collection_of(unit),
        };
        f.violations.push(AuditFinding {
            unit: unit.name.clone(),
            check: "location_presence".into(),
            message: format!(
                "no copy at required {} {} (policy requires {requires}; copies are in {})",
                if missing.len() == 1 {
                    "location"
                } else {
                    "locations"
                },
                missing.join(", "),
                crate::render::plural(location_count, "location", "locations"),
            ),
            action: additional_copy_action(ctx.conn, unit, &dest)?,
        });
    }
    // The locations that hold some copies but too few are named whether or
    // not another location holds none: one finding each, so neither speaks
    // for the other.
    let thin: Vec<policy::coverage::LocationShort> =
        short.iter().filter(|s| s.copies > 0).cloned().collect();
    if !thin.is_empty() {
        let further = owed(&thin.iter().collect::<Vec<_>>());
        let dest = Dest {
            location: Some(&thin[0].location),
            further: &further,
            extra,
            collection: ctx.collection_of(unit),
        };
        f.violations.push(AuditFinding {
            unit: unit.name.clone(),
            check: "location_presence".into(),
            message: format!(
                "has {}{} (policy requires {requires})",
                policy::coverage::describe_short_locations(&thin),
                policy::coverage::tape_only_note(ctx.config, &unit.status),
            ),
            action: additional_copy_action(ctx.conn, unit, &dest)?,
        });
    }
    Ok(f)
}

// Check the distinct-place count (issue #425, ADR-0012 2026-10-12 items 46
// and 47). A tape-only unit's current version must sit in at least `[defaults]
// min_locations` different places, as set: the tape-only multiplier raises
// copy floors, never this one. The predicate is `policy::coverage`'s, shared
// with `unit mark-tape-only`'s location gate and `snapshot mark-reclaimable`'s
// superseding-version gate, so the three cannot disagree. A VIOLATION, as
// `copy_count` is: the same failure for places — a unit whose source is gone
// and whose every copy shares one fire, flood or theft. `needs_policy` is
// false: the floor is not a layer of the resolved policy.
fn check_location_count(
    ctx: &Ctx<'_>,
    unit: &Unit,
    _policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let mut f = Findings::default();
    if let Some(short) = policy::coverage::short_of_location_floor(
        ctx.conn,
        ctx.config,
        policy::coverage::NamedScope::Unit(unit.id),
        &unit.status,
    )? {
        // A new copy, shelved elsewhere: always available, and the remedy
        // every other coverage shortfall names.
        f.violations.push(AuditFinding {
            unit: unit.name.clone(),
            check: "location_count".into(),
            message: format!("has {}", short.describe()),
            action: additional_copy_action(ctx.conn, unit, &Dest::at("<OTHER-LOCATION>"))?,
        });
    }
    Ok(f)
}

// Check verification age.
fn check_verify_age(
    ctx: &Ctx<'_>,
    unit: &Unit,
    policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let resolved = policy.expect("verify_age is a needs_policy check");
    let mut f = Findings::default();
    if let Some(verify_days) = resolved.verify_interval_days {
        let copy_count = copy_count_for_unit(ctx.conn, unit.id)?;
        // A FULL readback only (ADR-0012 2026-10-06 items 1 and 24): a quick
        // confirm or quick verify reads File 0, the front index and the
        // seal — none of the unit's bytes — so it is no evidence they still
        // read, and must not refresh this clock. Dated by its START
        // (ADR-0012 2026-10-07 item 30): a continued readback's start is its
        // oldest checkpoint, when some of its files were last read.
        //
        // Only a readback of a volume that still counts as a copy of this
        // unit (#454): one holding the unit's bytes (a `completed` write, or
        // a `range` with the slice `written`) and `coverage::eligible` (not
        // retired, erased or quarantined). Without them a fresh verify of a
        // copy since retired kept the clock fresh while the only live copy
        // went unread — the same gate `evidence::tape_rows(only_eligible:
        // true)` applies. Per slice from 1.7.0: [`verify_age_sql`].
        //
        // Review 15 #46 (B7-6, B7-7): the unit's date is its least-read
        // current version's, and the same statement names that version's
        // eligible holder read longest ago (or never), the fix's label.
        let (last_verify, label): (Option<String>, Option<String>) = ctx
            .conn
            .query_row(&verify_age_sql(), params![unit.id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?
            .unwrap_or((None, None));

        let overdue = if let Some(ref last) = last_verify {
            if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(last, "%Y-%m-%d %H:%M:%S") {
                let age = chrono::Utc::now().naive_utc() - dt;
                age.num_days() > verify_days
            } else {
                true
            }
        } else {
            copy_count > 0 // only warn if there are copies to verify
        };

        if overdue {
            f.warnings.push(AuditFinding {
                unit: unit.name.clone(),
                check: "verify_age".into(),
                message: format!(
                    "not verified within {verify_days} days (last: {})",
                    last_verify.as_deref().unwrap_or("never")
                ),
                action: format!(
                    "tapectl volume verify {}",
                    label.as_deref().unwrap_or("<LABEL>")
                ),
            });
        }
    }
    Ok(f)
}

/// `verify_age`'s one statement for the unit `?1`: the newest passing FULL
/// readback that still speaks for every byte of some stage set of it (#478,
/// coordinator fork X26; ADR-0012 item 127, "audit's verify age is the oldest
/// of each range's newest readback").
///
/// Per stage set:
/// - a slice's date is the newest full readback among the [`eligible`]
///   volumes holding it (a `completed` write of the set, or a `range` write
///   with the slice `written`), dated by its start
///   ([`policy::evidence::full_readback_date`]);
/// - the set's date is the OLDEST of its slices' dates, and a slice no
///   eligible holder has read back in full (or no eligible volume holds at
///   all, a span in progress) makes the set read never (NULL): a range read
///   yesterday says nothing about the slices on another tape;
/// - a set with no `range` row on an eligible volume is judged by its whole
///   holders alone, as 1.6.0 judged every set (every slice of it has the same
///   holders), and so is a set with no slice rows (item 138's fallback).
///
/// A version's date is the NEWEST of its sets' dates, as it was the newest of
/// its copies' before: with whole writes only this is exactly 1.6.0's figure.
/// The unit's date is the OLDEST of its CURRENT versions' dates, a never-read
/// one (NULL) first (review 15 #46, B7-6): a released version's readback no
/// longer speaks for the unit, and a freshly read v1 tape does not hide an
/// unread v2 tape. Only a current version some eligible volume holds is
/// judged (one with nothing to read back must not hide another's overdue
/// date); a unit with none has no row.
///
/// The second column is the label `verify_age`'s fix names (B7-7): of that
/// version's eligible holders (a `completed` or `range` write), the one whose
/// newest full readback is oldest, never-read first, then by label.
///
/// [`eligible`]: policy::coverage::eligible
fn verify_age_sql() -> String {
    // The newest full readback of an eligible holder `hw` of the set `css`
    // that also satisfies `holds`.
    let newest = |holds: &str| {
        format!(
            "(SELECT MAX({dated})
                FROM writes hw
                JOIN volumes hv ON hv.id = hw.volume_id
                JOIN verification_sessions vs
                  ON vs.volume_id = hv.id AND vs.outcome = 'passed'
                 AND vs.verify_type = 'full'
               WHERE hw.stage_set_id = css.id AND {eligible} AND {holds})",
            dated = policy::evidence::full_readback_date("vs"),
            eligible = policy::coverage::eligible("hv"),
        )
    };
    let whole = newest("hw.status = 'completed'");
    let at_slice = newest(
        "(hw.status = 'completed'
          OR (hw.status = 'range'
              AND EXISTS (SELECT 1 FROM write_positions hp
                           WHERE hp.write_id = hw.id AND hp.stage_slice_id = cl.id
                             AND hp.status = 'written')))",
    );
    // `ORDER BY n IS NOT NULL, n`: a never-read slice (NULL) sorts first, so
    // it is the set's date; otherwise the oldest slice's.
    format!(
        "SELECT ver_date,
                (SELECT lv.label
                   FROM writes lw
                   JOIN volumes lv ON lv.id = lw.volume_id
                   JOIN stage_sets ls ON ls.id = lw.stage_set_id
                  WHERE ls.snapshot_id = v.sid AND {label_holds}
                    AND {label_eligible}
                  ORDER BY {label_read} IS NOT NULL, {label_read}, lv.label
                  LIMIT 1)
         FROM (
         SELECT d.snapshot_id AS sid, MAX(d.set_date) AS ver_date FROM (
           SELECT css.snapshot_id AS snapshot_id, CASE
                    WHEN EXISTS (SELECT 1 FROM writes rw JOIN volumes rv ON rv.id = rw.volume_id
                                  WHERE rw.stage_set_id = css.id AND rw.status = 'range'
                                    AND {range_eligible})
                    THEN (SELECT {at_slice} AS n FROM stage_slices cl
                           WHERE cl.stage_set_id = css.id
                           ORDER BY n IS NOT NULL, n LIMIT 1)
                    ELSE {whole}
                  END AS set_date
             FROM snapshots s JOIN stage_sets css ON css.snapshot_id = s.id
            WHERE s.unit_id = ?1 AND s.status = 'current'
              AND EXISTS (SELECT 1 FROM writes ew
                            JOIN volumes ev ON ev.id = ew.volume_id
                            JOIN stage_sets es ON es.id = ew.stage_set_id
                           WHERE es.snapshot_id = s.id AND {exists_holds}
                             AND {exists_eligible})) d
          GROUP BY d.snapshot_id) v
         ORDER BY ver_date IS NOT NULL, ver_date
         LIMIT 1",
        range_eligible = policy::coverage::eligible("rv"),
        label_eligible = policy::coverage::eligible("lv"),
        label_holds = policy::coverage::holds_slices("lw"),
        exists_holds = policy::coverage::holds_slices("ew"),
        exists_eligible = policy::coverage::eligible("ev"),
        label_read = format!(
            "(SELECT MAX({dated}) FROM verification_sessions lvs
               WHERE lvs.volume_id = lv.id AND lvs.outcome = 'passed'
                 AND lvs.verify_type = 'full')",
            dated = policy::evidence::full_readback_date("lvs"),
        ),
    )
}

// ESCROW COVERAGE (#125, follow-up to #115).
//
// #115 stops new writes from sealing slices the escrow key cannot open.
// It cannot help volumes already written — and ADR-0005 explicitly
// permits swapping in a fresh escrow recipient, which by design orphans
// every volume written to the old one. Nothing otherwise tells the
// operator which volumes those are, and the failure stays silent until
// the escrow key is the only key left.
//
// The evidence is already recorded: stage_sets.key_fingerprints is the
// exact recipient list each stage set was encrypted to (fingerprint ==
// public_key by construction, src/staging/mod.rs). No tape access and
// no key material needed.
//
// WARNING, never a violation (ADR-0004): the remedy is operational —
// re-stage and rewrite, or accept the orphaning the swap intended — so
// audit reports it and does not block.
fn check_escrow_coverage(
    ctx: &Ctx<'_>,
    unit: &Unit,
    _policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let mut f = Findings::default();
    if let Some(escrow) = ctx.escrow {
        // The query (which stage sets, on which volumes, with what
        // recorded recipient list) lives in `policy::escrow` so this
        // check, `catalog locate`, `report copies` and the write
        // pre-flight cannot disagree. A rebuilt row (#137) gets the
        // same verdict with a different explanation.
        let rows = crate::policy::escrow::stage_set_coverage(
            ctx.conn,
            crate::policy::escrow::Scope::Unit(unit.id),
            escrow,
        )?;

        for row in rows {
            let stage_set_id = row.stage_set_id;
            let label = row.volume_label.as_deref().unwrap_or("?");
            let reason = match row.coverage {
                crate::policy::escrow::Coverage::Covered => None,
                crate::policy::escrow::Coverage::Unknown => {
                    Some(crate::policy::escrow::UNKNOWN_REASON.to_string())
                }
                crate::policy::escrow::Coverage::Gap(reason) => Some(reason),
            };

            if let Some(reason) = reason {
                // Issue #209: this stage set is already written and
                // already has a completed write, so its `snapshot_id`
                // resolves to a real version whether or not that
                // snapshot's status has since moved past `'created'`.
                let version: i64 = ctx.conn.query_row(
                    "SELECT s.version FROM stage_sets ss
                     JOIN snapshots s ON s.id = ss.snapshot_id
                     WHERE ss.id = ?1",
                    params![stage_set_id],
                    |row| row.get(0),
                )?;
                // Issue #274: `escrow_coverage`'s own trigger never depends
                // on policy (hence `needs_policy: false` in `CHECKS`), but
                // `restage_action`'s remedy needs the resolved min_copies
                // -- `Ctx::resolved` carries it in without a second
                // `policy::resolve` call.
                let resolved = ctx.resolved.expect(
                    "collect_findings sets Ctx::resolved for every per-unit check before running it",
                );
                let action = restage_action(ctx.conn, unit, &[version], "", resolved)?;
                f.warnings.push(AuditFinding {
                    unit: unit.name.clone(),
                    check: "escrow_coverage".into(),
                    message: format!(
                        "volume {label} (stage set {stage_set_id}): {reason} \
                         — the current escrow key cannot recover it"
                    ),
                    action: format!(
                        "re-stage and rewrite this unit to a new volume, or accept \
                         that {label} is recoverable only by its original recipients: \
                         {action}"
                    ),
                });
            }
        }
    }
    Ok(f)
}

/// #383: where the unit's tenancy disagrees with `units.tenant_id` — its
/// dotfile, or a written copy none of the tenant's keys opens. The verdict
/// and the query are `policy::tenancy`'s; this only words them.
fn check_tenancy(ctx: &Ctx<'_>, unit: &Unit, _policy: Option<&ResolvedPolicy>) -> Result<Findings> {
    use crate::policy::tenancy::Disagreement;
    let mut f = Findings::default();
    let Some((tenant, keys)) = ctx.tenants.get(&unit.tenant_id) else {
        return Ok(f);
    };
    let written = ctx
        .written_sets
        .get(&unit.id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for d in crate::policy::tenancy::disagreements(unit, tenant, keys, written) {
        let (message, action) = match d {
            Disagreement::Dotfile {
                path,
                dotfile_tenant,
            } => (
                format!(
                    "the catalog says tenant \"{tenant}\" owns this unit, but {path} \
                     names tenant \"{dotfile_tenant}\""
                ),
                format!(
                    "the catalog is the authority: set `tenant = \"{tenant}\"` under [unit] \
                     in {path} (the dotfile is not content, so this mints no version); a \
                     catalog rebuilt without this unit's ownership would otherwise adopt it \
                     for \"{dotfile_tenant}\""
                ),
            ),
            Disagreement::StageSet {
                stage_set_id,
                version,
                volume_label,
            } => (
                format!(
                    "volume {volume_label} (stage set {stage_set_id}, v{version}) is encrypted \
                     to none of tenant \"{tenant}\"'s keys — only its original recipients \
                     (with the operator and escrow keys) can open it"
                ),
                format!(
                    "if \"{tenant}\" has a key the catalog does not list (a rebuilt catalog), \
                     `tapectl key import` its public key and audit again; otherwise, if \
                     \"{tenant}\"'s key holders must be able to open it, re-stage v{version} \
                     and write it to a new volume, or accept that {volume_label} opens only \
                     for its original recipients"
                ),
            ),
        };
        f.warnings.push(AuditFinding {
            unit: unit.name.clone(),
            check: "tenancy".into(),
            message,
            action,
        });
    }
    Ok(f)
}

// Check if current snapshot exists. Since ADR-0012 item 220 this fires only
// where `copy_count` cannot: a unit whose copy floor is 0. Under any floor
// above 0 a unit with no copy is a `copy_count` violation, which now says it
// was never written (`Unwritten`), so the unit is reported once, not twice.
fn check_no_archive(
    ctx: &Ctx<'_>,
    unit: &Unit,
    _policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let mut f = Findings::default();
    // `Ctx::resolved` is set for every per-unit check. Read before any
    // statement, so the common case (a floor above 0) costs none.
    if let Some(resolved) = ctx.resolved {
        let floor =
            policy::coverage::copy_floor(ctx.config, resolved.copy_floor_base(), &unit.status);
        if floor > 0 {
            return Ok(f);
        }
    }
    let copy_count = copy_count_for_unit(ctx.conn, unit.id)?;
    if copy_count > 0 {
        return Ok(f);
    }
    if let Some(unwritten) = Unwritten::of(ctx.conn, unit)? {
        f.warnings.push(AuditFinding {
            unit: unit.name.clone(),
            check: "no_archive".into(),
            message: unwritten.describe(),
            action: first_copy_action(ctx.conn, unit, &ctx.anywhere(unit))?,
        });
    }
    Ok(f)
}

/// What a unit with no current snapshot has instead: the facts behind
/// `copy_count`'s and `no_archive`'s wording for a unit no tape holds
/// (ADR-0012 item 220), and behind [`first_copy_action`]'s remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unwritten {
    /// No snapshot at all: CONTEXT.md's Never Archived.
    NeverArchived,
    /// The latest snapshot is `created`: walked, not yet staged.
    Snapshotted { version: i64 },
    /// The latest snapshot is `staged` and its stage set holds live slices:
    /// a write is all it waits for.
    Staged { version: i64 },
    /// The latest snapshot is `staged` but its staging was released (`stage
    /// clean --force`) before any write.
    StagingReleased { version: i64 },
    /// The latest snapshot is dead (`reclaimable`, `purged`).
    NotCurrent { version: i64, status: String },
}

impl Unwritten {
    /// `None` when the unit has a `current` snapshot: some tape holds (or
    /// held) it, and a shortfall is a copy count, not a first copy.
    fn of(conn: &Connection, unit: &Unit) -> Result<Option<Unwritten>> {
        let has_current: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM snapshots WHERE unit_id = ?1 AND status = 'current')",
            params![unit.id],
            |row| row.get(0),
        )?;
        if has_current {
            return Ok(None);
        }
        let Some((snapshot_id, version, status)) =
            crate::unit::content_match::latest_snapshot(conn, unit.id)?
        else {
            return Ok(Some(Unwritten::NeverArchived));
        };
        Ok(Some(match status.as_str() {
            "created" => Unwritten::Snapshotted { version },
            "staged" => {
                let statuses: Vec<String> = conn
                    .prepare("SELECT status FROM stage_sets WHERE snapshot_id = ?1")?
                    .query_map(params![snapshot_id], |row| row.get(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if statuses
                    .iter()
                    .any(|s| crate::staging::stage_set_has_live_slices(s))
                {
                    Unwritten::Staged { version }
                } else {
                    Unwritten::StagingReleased { version }
                }
            }
            _ => Unwritten::NotCurrent { version, status },
        }))
    }

    /// The finding's words: `never archived`, or `never written to tape`
    /// with what there is instead.
    fn describe(&self) -> String {
        match self {
            Unwritten::NeverArchived => "never archived".to_string(),
            Unwritten::Snapshotted { version } => {
                format!("never written to tape (v{version} snapshotted, not yet staged)")
            }
            Unwritten::Staged { version } => {
                format!("never written to tape (v{version} staged, awaiting a write)")
            }
            Unwritten::StagingReleased { version } => format!(
                "never written to tape (v{version} was staged, and its staging released \
                 unwritten)"
            ),
            Unwritten::NotCurrent { version, status } => {
                format!("no current version on tape (v{version} is {status})")
            }
        }
    }
}

/// The remedy for a unit no tape holds a current version of: its first copy
/// (`no_archive`, and `copy_count` / `location_presence` / `location_count`
/// through [`additional_copy_action`]'s fallback). Issue #209 and ADR-0012
/// item 220: the recipe must work from the state the unit is in.
///   - Never archived, snapshotted, or a dead latest snapshot: the chain
///     from the start. `snapshot create` mints the first version (or,
///     ADR-0012's dead-row arm, a fresh one despite unchanged content), or
///     finds the `created` row, which the bare `stage create` then stages.
///   - Staged, with live slices: the write alone. `snapshot create` is a
///     guaranteed no-op here (ADR-0012's `"staged"` short-circuit) and a bare
///     `stage create` finds no `created` row, so the old chain failed at its
///     second command.
///   - Staged, its staging released before any write (the only way a
///     `staged` snapshot loses its live set, since `current` needs a
///     completed write): a re-stage of that version, gated on `active` for
///     the same reason [`restage_action`] gates on it.
///
/// The write is [`Dest::write_new`]'s one-command copy.
///
/// All but the staged state's read the source, so with its folder gone the
/// remedy is to put it back ([`put_source_back`]), never a snapshot, a stage
/// or a collection's run of a folder that is not there.
///
/// Review 17 U3: a unit under a configured collection that has nothing
/// staged gets that collection's run ([`Dest::collection_run`]), the one
/// command `status` gives for it, which snapshots, stages and writes every
/// pending unit under the collection: three such units are one fix, not
/// three chains. And a chain is not "the same again" for a second copy (its
/// `stage create` finds nothing to stage once the first copy is written), so
/// the further copies a chain or a run owes are said as what they are,
/// writes of the same staged data ([`Dest::then_writes`]).
fn first_copy_action(conn: &Connection, unit: &Unit, dest: &Dest<'_>) -> Result<String> {
    let write = dest.write_new();
    let from_the_start = || match dest.collection {
        Some(collection) => dest.collection_run(collection),
        None => format!(
            "tapectl snapshot create {0} && tapectl stage create {0} && {1}{2}",
            unit.name,
            dest.write_new_once(),
            dest.then_writes()
        ),
    };
    let unwritten = Unwritten::of(conn, unit)?;
    if !matches!(unwritten, Some(Unwritten::Staged { .. })) && source_gone(unit) {
        return put_source_back(conn, unit);
    }
    Ok(match unwritten {
        Some(Unwritten::Staged { .. }) => write,
        Some(Unwritten::StagingReleased { version }) if unit.status == "active" => format!(
            "tapectl stage create {} --version {version} && {}{}",
            unit.name,
            dest.write_new_once(),
            dest.then_writes()
        ),
        Some(Unwritten::StagingReleased { version }) => format!(
            "unit \"{}\" is not active, so v{version} cannot be re-staged from source — \
             investigate with `tapectl catalog locate {}`",
            unit.name, unit.name
        ),
        Some(
            Unwritten::NeverArchived | Unwritten::Snapshotted { .. } | Unwritten::NotCurrent { .. },
        )
        | None => from_the_start(),
    })
}

// Check dirty status (design §2.20). MUST NOT fire for `PendingReason::New`
// — a never-archived unit is already reported by `copy_count` (or, at a copy
// floor of 0, `no_archive`) above, and
// firing both would double-report the same condition (`dirty_rows`'s "new"
// state, distinct from "dirty", exists for exactly this reason).
//
// The action chain below is NOT an instance of issue #209, unlike its
// neighbours: `state == "dirty"` means the walk DIFFERS from the latest
// snapshot, so `snapshot create` always mints a fresh `'created'` row here
// (ADR-0012 only short-circuits on a match) and the bare `stage create`
// that follows always finds it.
//
// A collection's unit no tape holds, with nothing staged of it, has the
// collection's run for its first copy (`first_copy_action`), and the run
// snapshots what is there now: the same command is the fix here, so the plan
// says it once. Followed after the run, a chain of its own would stage the
// version the run superseded. With a version staged, that fix is the write of
// what is staged, which does not carry the change, and the chain stands.
fn check_dirty(ctx: &Ctx<'_>, unit: &Unit, _policy: Option<&ResolvedPolicy>) -> Result<Findings> {
    let mut f = Findings::default();
    if let Some(row) = ctx.dirty_rows.iter().find(|r| r.name == unit.name) {
        if row.state == "dirty" {
            let the_run = ctx.collection_of(unit).is_some()
                && matches!(
                    Unwritten::of(ctx.conn, unit)?,
                    Some(Unwritten::Snapshotted { .. } | Unwritten::NotCurrent { .. })
                );
            f.warnings.push(AuditFinding {
                unit: unit.name.clone(),
                check: "dirty".into(),
                message: format!(
                    "source has drifted since last archive ({} added, {} removed, {} modified)",
                    row.added.len(),
                    row.removed.len(),
                    row.modified.len(),
                ),
                action: if the_run {
                    first_copy_action(ctx.conn, unit, &ctx.anywhere(unit))?
                } else {
                    format!(
                        "tapectl snapshot create {0} && tapectl stage create {0} && {1}",
                        unit.name,
                        Dest::ANYWHERE.write_new()
                    )
                },
            });
        } else if row.state == "unstaged" && Unwritten::of(ctx.conn, unit)?.is_none() {
            // #529: the newest snapshot matches the source but was never
            // staged, and an older version is on tape, so `copy_count` is
            // satisfied and nothing else names it. A unit with no current
            // version is `copy_count`'s (or `no_archive`'s), as `new` is.
            let version = crate::unit::content_match::latest_live_snapshot(ctx.conn, unit.id)?
                .map(|(_, v, _)| v)
                .unwrap_or_default();
            f.warnings.push(AuditFinding {
                unit: unit.name.clone(),
                check: "dirty".into(),
                message: format!(
                    "v{version}, the newest version, was never staged: the source matches it \
                     but no tape holds it"
                ),
                action: format!(
                    "tapectl stage create {0} && {1}",
                    unit.name,
                    Dest::ANYWHERE.write_new()
                ),
            });
        } else if row.state == "clean" {
            match newest_unwritten(ctx.conn, unit)? {
                Some(NewestUnwritten::Released { version }) => f.warnings.push(AuditFinding {
                    unit: unit.name.clone(),
                    check: "released_unwritten".into(),
                    message: format!(
                        "v{version}, the newest version, was staged and its staging released \
                         before any write: the source matches it but no tape holds it, and \
                         `snapshot create` makes nothing new for it"
                    ),
                    action: format!(
                        "tapectl stage create {0} --version {version} && {1}",
                        unit.name,
                        Dest::ANYWHERE.write_new()
                    ),
                }),
                Some(NewestUnwritten::Staged {
                    version,
                    interrupted_on,
                }) => f.warnings.push(AuditFinding {
                    unit: unit.name.clone(),
                    check: "dirty".into(),
                    message: format!(
                        "v{version}, the newest version, is staged and on no tape: what is \
                         staged is not a copy"
                    ),
                    action: write_what_is_staged(interrupted_on.as_deref()),
                }),
                None => {}
            }
        } else if row.state == "unreadable" {
            // Issue #263: the dirty scan itself failed for this unit — a
            // dotfile present but not valid TOML, or one `deny_unknown_fields`
            // now refuses by name (`[excludes] pattern` singular, an
            // unrecognized `[policy]` key, a misspelled top-level table).
            // `policy::resolve` may have succeeded for this same unit (it
            // validates a different, narrower slice of the same file), so
            // this can fire even when `policy_unresolvable` did not — the
            // dotfile is still unusable and must not read as clean.
            f.violations.push(AuditFinding {
                unit: unit.name.clone(),
                check: "dirty".into(),
                message: format!(
                    "dirty scan could not run ({})",
                    row.error.as_deref().unwrap_or("unknown error")
                ),
                action: unreadable_scan_remedy(
                    row.error.as_deref().unwrap_or(""),
                    unit.current_path.as_deref(),
                ),
            });
        }
    }
    Ok(f)
}

/// The write of what is staged: the interrupted write's own continuation, or
/// the one-command copy, which writes every staged set.
fn write_what_is_staged(interrupted_on: Option<&str>) -> String {
    match interrupted_on {
        Some(label) => format!("tapectl volume resume {}", crate::unit::shell_word(label)),
        None => Dest::ANYWHERE.write_new(),
    }
}

/// `unit`'s newest live version, `staged`, while an older one is on tape and
/// no write of the newest holds slices on any tape ([`newest_unwritten`]).
enum NewestUnwritten {
    /// Its slices are staged and wait for a write, `interrupted_on` that
    /// volume when one began.
    Staged {
        version: i64,
        interrupted_on: Option<String>,
    },
    /// Its staging was released (`stage clean --force`) before any write.
    Released { version: i64 },
}

/// Review 15 Q5 (B7-1, ADR-0012 item 365), and its staged half: what the
/// newest live version waits for when it is on no tape and an older version
/// is `current` (with none current, it is the first copy's: `copy_count` or
/// `no_archive` names it through [`Unwritten`]). A version a range of which
/// is on a tape is `span_in_progress`'s, and one being written now needs
/// nothing. A released one is `None` when the source folder is gone
/// (`source_missing`'s; a re-stage reads the source); a staged one is said
/// all the same. Asked only for a unit the dirty scan calls clean, so a
/// changed unit costs no statement here: its fix writes the staged one too.
fn newest_unwritten(conn: &Connection, unit: &Unit) -> Result<Option<NewestUnwritten>> {
    let Some((snapshot_id, version, status)) =
        crate::unit::content_match::latest_live_snapshot(conn, unit.id)?
    else {
        return Ok(None);
    };
    if status != "staged" || Unwritten::of(conn, unit)?.is_some() {
        return Ok(None);
    }
    let sets: Vec<(i64, String)> = conn
        .prepare("SELECT id, status FROM stage_sets WHERE snapshot_id = ?1 ORDER BY id")?
        .query_map(params![snapshot_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let live: Vec<i64> = sets
        .iter()
        .filter(|(_, s)| crate::staging::stage_set_has_live_slices(s))
        .map(|(id, _)| *id)
        .collect();
    let (on_tape, being_written): (bool, bool) = conn.query_row(
        &format!(
            "SELECT COALESCE(MAX({}), 0), COALESCE(MAX(w.status = 'in_progress'), 0)
               FROM writes w JOIN stage_sets ss ON ss.id = w.stage_set_id
              WHERE ss.snapshot_id = ?1",
            crate::policy::coverage::holds_slices("w")
        ),
        params![snapshot_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if on_tape || being_written || sets.iter().any(|(_, s)| s == "staging") {
        return Ok(None);
    }
    if live.is_empty() {
        let source_there = unit.current_path.as_deref().is_some_and(|p| {
            crate::collection::fingerprint::unit_dir_present(std::path::Path::new(p))
                .unwrap_or(true)
        });
        return Ok(source_there.then_some(NewestUnwritten::Released { version }));
    }
    let mut interrupted_on = None;
    for set in live {
        interrupted_on = interrupted_on.or(crate::policy::only_copy::interrupted_on(conn, set)?);
    }
    Ok(Some(NewestUnwritten::Staged {
        version,
        interrupted_on,
    }))
}

/// Whether `unit`'s source folder is gone. A `missing` unit (`collection
/// sync` found its folder gone) always; an `active` one when its recorded
/// folder is not there. A folder that cannot be looked at is the dirty scan's
/// `unreadable`, not this, and a `tape_only` unit has no source by design.
fn source_gone(unit: &Unit) -> bool {
    match unit.status.as_str() {
        "missing" => true,
        "active" => unit.current_path.as_deref().is_some_and(|p| {
            !crate::collection::fingerprint::unit_dir_present(std::path::Path::new(p))
                .unwrap_or(true)
        }),
        _ => false,
    }
}

/// The remedy for a unit whose folder is gone and that no tape can give
/// back: `source_missing`'s, and every copy fix that would have to read the
/// folder. The one place it is worded. For a unit the catalog has no tape of,
/// `unit remove` ends the state when the folder is gone for good; it is
/// named only where it takes the unit ([`crate::destructive::remove::holders`]),
/// and never while a version of it, the newest or not, is staged with no copy
/// in service: those slices are then all there is of its data, and writing
/// them is the way on, which is named instead. (With the newest one staged,
/// [`first_copy_action`] names the write itself.)
fn put_source_back(conn: &Connection, unit: &Unit) -> Result<String> {
    let folder = match unit.current_path.as_deref() {
        Some(p) => format!("the folder {p}"),
        None => "its folder".to_string(),
    };
    let staged = crate::policy::only_copy::staged_unwritten(conn, unit.id)?;
    if !staged.is_empty() {
        let write = if matches!(Unwritten::of(conn, unit)?, Some(Unwritten::Staged { .. })) {
            String::new()
        } else {
            format!(
                "; {} of it {} staged and on no tape in service, and that may be all there is of \
                 its data: write it with {}",
                crate::cli::unit::version_list(&staged),
                if staged.len() == 1 { "is" } else { "are" },
                Dest::ANYWHERE.write_new_once()
            )
        };
        return Ok(format!(
            "put {folder} back (or mount its disk) and run tapectl collection sync if it is a \
             collection's{write}"
        ));
    }
    let for_good = if crate::destructive::remove::holders(conn, unit.id)?.is_empty() {
        format!(
            "; if it is gone for good, tapectl unit remove {} takes the unit out of the catalog \
             (first, if this catalog came from a backup or a Heir Kit, rebuild it from each tape \
             written since)",
            unit.name
        )
    } else {
        String::new()
    };
    Ok(format!(
        "put {folder} back (or mount its disk) and run tapectl collection sync if it is a \
         collection's{for_good}"
    ))
}

// Review 15 Q5 (B7-3, ADR-0012 item 365): the source folder is gone
// ([`source_gone`]), which the dirty scan reads as clean. A warning: where a
// tape holds the unit, its copies are all there is, and `unit
// mark-tape-only` is the way out if the folder is gone for good; but not
// while a version of it is only in staging, whose write comes first. Where none
// does (that command's own predicate, so the fix never names it where it
// refuses), the folder is all there is.
fn check_source_missing(
    ctx: &Ctx<'_>,
    unit: &Unit,
    _policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let mut f = Findings::default();
    if !source_gone(unit) {
        return Ok(f);
    }
    let path = unit
        .current_path
        .as_deref()
        .unwrap_or("its recorded folder");
    let (message, action) =
        if policy::coverage::has_a_copy_of_a_version_in_service(ctx.conn, unit.id)? {
            let staged =
                crate::policy::only_copy::staged_only_copies(ctx.conn, Some(unit.id), None)?;
            match staged.first() {
                Some(first) => (
                    format!(
                        "the source folder {path} is not there, and {} {} only in staging: what \
                         is staged may be all there is of that data, so write it first. The \
                         copies on tape are all there is of the unit's other versions",
                        crate::cli::unit::version_list(
                            &staged.iter().map(|o| o.version).collect::<Vec<_>>()
                        ),
                        if staged.len() == 1 { "is" } else { "are" },
                    ),
                    write_what_is_staged(first.interrupted_on()),
                ),
                None => (
                    format!(
                        "the source folder {path} is not there: the copies on tape are all there \
                         is of this unit, and nothing new can be staged from it"
                    ),
                    format!(
                        "put the folder back (or mount its disk) and run tapectl collection sync \
                         if it is a collection's; if it is gone for good, tapectl unit \
                         mark-tape-only {}",
                        unit.name
                    ),
                ),
            }
        } else {
            let instead = Unwritten::of(ctx.conn, unit)?
                .map(|u| format!(" ({})", u.describe()))
                .unwrap_or_default();
            (
                format!(
                    "the source folder {path} is not there, and this unit has no copy in service \
                     on any tape{instead}: nothing new can be staged from it"
                ),
                put_source_back(ctx.conn, unit)?,
            )
        };
    f.warnings.push(AuditFinding {
        unit: unit.name.clone(),
        check: "source_missing".into(),
        message,
        action,
    });
    Ok(f)
}

/// The fix line for a dirty scan that could not run. A walk error's text
/// starts "unreadable: " and is a file or folder in the source, not the
/// dotfile (review round 9 U2, ADR-0012 item 359); `name/` in the dotfile's
/// excludes prunes a folder, so that is the second way out.
fn unreadable_scan_remedy(error: &str, unit_path: Option<&str>) -> String {
    if error.starts_with("unreadable: ") {
        format!(
            "make the unreadable file or folder readable, or exclude its folder in {}/.tapectl-unit.toml",
            unit_path.unwrap_or("<unit path>")
        )
    } else {
        crate::error::PolicyLayer::Dotfile.remedy(unit_path, None)
    }
}

// Check encryption compliance (design §2.20). Fires when policy requires
// encryption but at least one `stage_sets` row written to an in-service
// volume for the unit's current snapshot is unencrypted. The join mirrors
// `copy_count_for_unit` (writes -> stage_sets -> snapshots,
// `s.status = 'current'`, a `completed` write or a `range` of one, #478:
// a range's slices are on the tape as surely as a whole write's), scoped
// the same way every other per-unit check in this file is.
//
// Known and accepted gap: a plaintext stage_set written under a
// now-superseded (non-`current`) snapshot is still plaintext on a tape but
// will not be reported here, because this check scopes to the current
// snapshot like its neighbours. Widening that is deliberately out of scope
// for this task.
//
// Uses `policy::coverage::in_service`, not `eligible`: this is an inventory
// question ("is unencrypted data sitting on media we still account for?"),
// not a durability/copy-count claim, so the wider in-service set
// (active/full/sealed) is correct here — see `in_service`'s doc comment.
// Routing through the shared predicate rather than inlining a status list
// is the discipline issue #96 established.
fn check_encryption(
    ctx: &Ctx<'_>,
    unit: &Unit,
    policy: Option<&ResolvedPolicy>,
) -> Result<Findings> {
    let resolved = policy.expect("encryption is a needs_policy check");
    let mut f = Findings::default();
    if resolved.encrypt {
        let unencrypted_count: i64 = {
            let sql = format!(
                "SELECT COUNT(*)
                 FROM writes w
                 JOIN stage_sets ss ON ss.id = w.stage_set_id
                 JOIN snapshots s ON s.id = ss.snapshot_id
                 JOIN volumes v ON v.id = w.volume_id
                 WHERE s.unit_id = ?1 AND s.status = 'current'
                   AND {holds_w}
                   AND ss.encrypted = 0 AND {}",
                policy::coverage::in_service("v"),
                holds_w = crate::policy::coverage::holds_slices("w")
            );
            ctx.conn
                .query_row(&sql, params![unit.id], |row| row.get(0))?
        };

        if unencrypted_count > 0 {
            // Issue #209: name the actual affected version(s) rather than
            // a bare `stage create <unit>`, which finds nothing once the
            // current snapshot's status has moved past `'created'` (see
            // `restage_action`'s doc comment).
            let versions: Vec<i64> = {
                let sql = format!(
                    "SELECT DISTINCT s.version
                     FROM writes w
                     JOIN stage_sets ss ON ss.id = w.stage_set_id
                     JOIN snapshots s ON s.id = ss.snapshot_id
                     JOIN volumes v ON v.id = w.volume_id
                     WHERE s.unit_id = ?1 AND s.status = 'current'
                       AND {holds_w}
                       AND ss.encrypted = 0 AND {}
                     ORDER BY s.version",
                    policy::coverage::in_service("v"),
                    holds_w = crate::policy::coverage::holds_slices("w")
                );
                ctx.conn
                    .prepare(&sql)?
                    .query_map(params![unit.id], |row| row.get(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            f.violations.push(AuditFinding {
                unit: unit.name.clone(),
                check: "encryption".into(),
                message: format!(
                    "{} on tape, policy requires encryption",
                    crate::render::plural(
                        unencrypted_count,
                        "unencrypted stage set",
                        "unencrypted stage sets"
                    )
                ),
                action: restage_action(ctx.conn, unit, &versions, "", resolved)?,
            });
        }
    }
    Ok(f)
}

/// Heir Kit staleness (ADR-0009, issue #69) — archive-wide, so the caller
/// gates it on `unit_filter.is_none()` exactly like the compaction check.
///
/// ADR-0005 names this failure precisely — "paper keeps decrypting old tapes
/// and quietly misses new ones" — and then rejects *enforced* re-escrow
/// discipline, which leaves a line printed on a cover sheet as the only
/// defence: discipline-by-memory, which the same paragraph calls "not a
/// mechanism". This closes that gap without crossing the rejection, because
/// an advisory warning is neither enforcement nor memory.
///
/// It WARNS and never violates, so `audit`'s exit code can still only reach 1
/// here (ADR-0004: the audit is advisory and must never block). Two distinct
/// conditions, both worth saying out loud rather than collapsing:
///   - sealed volumes exist and no kit was ever generated;
///   - a kit exists but volumes were sealed after it.
///
/// One finding, not N, when the archive was encrypted to an escrow key that
/// is not the current one (issue #137, CTO grilling Q4/Q12).
///
/// The situation this exists for: a machine rebuilt after a disaster. `init`
/// creates a NEW escrow identity; every tape was encrypted to the old one;
/// and every surviving receipt then reads "encrypted without the current
/// escrow recipient" — technically true, practically "you have not run
/// `key import --escrow` with the original key yet". Per-unit findings say
/// it N times without ever saying *that*. This says it once, and names the
/// key.
///
/// Rule: over the stage sets the current escrow key cannot open (recorded
/// list present, key absent), intersect their recipient lists, then subtract
/// the current escrow key and every public key `encryption_keys` knows —
/// tenant and operator keys are recipients too, and are not candidates. If
/// exactly one key survives it is almost certainly the former escrow
/// recipient; if several survive (tenant keys not re-registered either) none is
/// named as the original: they are not told apart here, and the kit's cover
/// sheet says which is the escrow identity. Fires on
/// **one or more** such stage sets, not "all": the realistic case has the
/// operator already writing new tapes under the new identity.
///
/// Advisory (exit 1). Never suppresses the per-unit findings, which remain
/// true; it prints ahead of them because it explains them.
fn escrow_identity_findings(conn: &Connection, escrow: Option<&str>) -> Result<Vec<AuditFinding>> {
    let Some(escrow) = escrow else {
        return Ok(Vec::new()); // nothing registered; nothing to compare against
    };

    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT ss.id, ss.key_fingerprints
           FROM stage_sets ss
           JOIN writes w ON w.stage_set_id = ss.id AND {holds_w}
           JOIN volumes v ON v.id = w.volume_id
          WHERE ss.encrypted = 1 AND ss.key_fingerprints IS NOT NULL AND {}",
        crate::policy::coverage::eligible("v"),
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;

    let mut uncovered: Vec<std::collections::BTreeSet<String>> = Vec::new();
    for row in rows {
        let (_, json) = row?;
        let Ok(keys) = serde_json::from_str::<Vec<String>>(&json) else {
            continue; // unreadable lists are reported per unit; no identity to infer
        };
        if keys.iter().any(|k| k == escrow) {
            continue;
        }
        uncovered.push(keys.into_iter().collect());
    }
    if uncovered.is_empty() {
        return Ok(Vec::new());
    }

    let mut shared = uncovered[0].clone();
    for set in &uncovered[1..] {
        shared = shared.intersection(set).cloned().collect();
    }
    shared.remove(escrow);

    let mut known = conn.prepare("SELECT public_key FROM encryption_keys")?;
    for key in known.query_map([], |r| r.get::<_, String>(0))? {
        shared.remove(&key?);
    }
    if shared.is_empty() {
        return Ok(Vec::new());
    }

    // Shortened (item 336): a post-quantum key is 1959 characters, and the
    // whole one is on the heir kit's cover sheet, where the action sends the
    // operator for it.
    let candidates: Vec<String> = shared
        .iter()
        .map(|k| crate::crypto::recipient::shorten(k))
        .collect();
    // One survivor is almost certainly the former escrow key and is named in
    // the action. Several are not told apart here (a plain `init` and a
    // rebuild with the old escrow secret leave the old operator key beside the
    // old escrow key): none is named as "the original"; the kit's cover sheet
    // says which (review round 10 C1).
    let several = candidates.len() > 1;
    let which = if several {
        "the ORIGINAL escrow identity (the kit's cover sheet gives its FINGERPRINT; the \
         unrecognised keys above are not told apart here)"
            .to_string()
    } else {
        format!(
            "the ORIGINAL escrow identity ({}, shortened here)",
            candidates[0]
        )
    };
    Ok(vec![AuditFinding {
        unit: "archive".into(),
        check: "escrow_identity_mismatch".into(),
        message: format!(
            "{} the current escrow key cannot open {} {} \
             this catalog does not recognise: {} — if this machine was rebuilt after \
             a disaster, {} the original escrow key, and the current \
             identity is a replacement `init` created",
            crate::render::plural(uncovered.len() as i64, "stage set", "stage sets"),
            if uncovered.len() == 1 {
                "names"
            } else {
                "all name"
            },
            if several { "recipients" } else { "a recipient" },
            candidates.join(", "),
            if several {
                "one of them is probably"
            } else {
                "that is probably"
            },
        ),
        action: format!(
            "no command replaces a registered escrow identity (ADR-0005) — re-initialise a \
             fresh tapectl home with {which}, \
             a public key that is derived, never typed: with the secret from the heir \
             kit's paper in a file escrow.key, `age-keygen -y escrow.key > escrow.pub` \
             (age 1.3 or newer), then \
             `tapectl init --escrow-public-key escrow.pub`; its sha256 (`sha256sum \
             escrow.pub`) is the FINGERPRINT on the kit's cover sheet. Then re-run \
             `tapectl catalog rebuild`"
        ),
    }])
}

/// Deliberately silent when there are no sealed volumes at all: a fresh
/// install nagging about a kit for an archive that does not yet exist is
/// noise, and noise is how advisory checks get ignored.
fn escrow_kit_findings(conn: &Connection) -> Result<Vec<AuditFinding>> {
    let sealed_total: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM volumes v WHERE {}",
            crate::policy::coverage::eligible("v")
        ),
        [],
        |r| r.get(0),
    )?;
    if sealed_total == 0 {
        return Ok(Vec::new());
    }

    // `MAX()` over an empty set still returns one row holding NULL, so this
    // is an `Option<String>` column read rather than an optional query.
    let last_kit: Option<String> = conn.query_row(
        "SELECT MAX(timestamp) FROM events WHERE action = 'escrow_kit_generated'",
        [],
        |r| r.get(0),
    )?;

    let Some(last_kit) = last_kit else {
        return Ok(vec![AuditFinding {
            unit: "archive".into(),
            check: "escrow_kit_missing".into(),
            message: format!(
                "{} but no heir kit has ever been generated — nothing off-site can decrypt {}",
                if sealed_total == 1 {
                    "1 sealed volume exists".to_string()
                } else {
                    format!("{sealed_total} sealed volumes exist")
                },
                if sealed_total == 1 { "it" } else { "them" },
            ),
            action: "tapectl key escrow-kit <DIR>".to_string(),
        }]);
    };

    // Sealed AFTER the last kit. `sealed_at` is not a column, so this uses the
    // completion time of the write that sealed the volume — the moment the
    // bytes the kit cannot reach came into existence. A `range` write (#478)
    // is confirm's too, with its `completed_at` set in the same statement, so
    // a volume holding only ranges is dated the same way.
    //
    // Every `completed` or `range` row has a `completed_at`: confirm sets it in
    // the statement that sets the status, and `catalog rebuild` stamps the
    // rows it records. Only a 1.x catalog could hold one without, and 2.x
    // does not open those (ADR-0012 item 258).
    let stale_count: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(DISTINCT v.id) FROM volumes v
             JOIN writes w ON w.volume_id = v.id AND {holds_w}
             WHERE {} AND w.completed_at > ?1",
            crate::policy::coverage::eligible("v"),
            holds_w = crate::policy::coverage::holds_slices("w")
        ),
        rusqlite::params![last_kit],
        |r| r.get(0),
    )?;

    // Issue #448 item 5: the kit also lists WHERE the sealed volumes are
    // (COVER.txt's places, and the locations inside catalog.db.age), so a
    // `volume move` or `cartridge move` after the kit leaves it wrong with no
    // sign. The movers (`crate::location::move_together`) write one `moved`
    // event per volume and per cartridge, field `location`, in the same
    // transaction as the move; a cartridge's event is attributed to the sealed
    // volumes on it, and a volume moved by both counts once. Only volumes that
    // count as copies matter: a retired or erased one is not on the sheet.
    // Strictly newer than the kit's own event, as for a write.
    let moved_count: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(DISTINCT vid) FROM (
                 SELECT v.id AS vid
                   FROM events e
                   JOIN volumes v ON e.entity_type = 'volume' AND v.id = e.entity_id
                  WHERE e.action = 'moved' AND e.field = 'location'
                    AND e.timestamp > ?1 AND {elig}
                 UNION ALL
                 SELECT v.id
                   FROM events e
                   JOIN cartridge_volumes cv
                     ON e.entity_type = 'cartridge' AND cv.cartridge_id = e.entity_id
                   JOIN volumes v ON v.id = cv.volume_id
                  WHERE e.action = 'moved' AND e.field = 'location'
                    AND e.timestamp > ?1 AND {elig}
             )",
            elig = crate::policy::coverage::eligible("v")
        ),
        rusqlite::params![last_kit],
        |r| r.get(0),
    )?;

    // Issue #351: what goes stale is the kit's CATALOG, never its key. The
    // escrow identity is a recipient of every tape ever written (ADR-0005),
    // so the kit's secret opens these volumes too; only `catalog.db.age`, the
    // snapshot taken at generation time, does not list them. Saying the kit
    // "misses" new tapes tells an heir not to try the one key that works.
    let mut reasons: Vec<String> = Vec::new();
    // The kit's time as every message says one (ADR-0012 item 212): in UTC.
    let last_kit = crate::render::table_time(&last_kit);
    if stale_count > 0 {
        let (n, them, those) = match stale_count {
            1 => ("1 volume was".to_string(), "it", "that tape"),
            n => (format!("{n} volumes were"), "them", "those tapes"),
        };
        reasons.push(format!(
            "{n} sealed after the last heir kit ({last_kit}): \
             the kit's escrow secret still opens {them} (it is a recipient of every tape), \
             but the kit's encrypted catalog (catalog.db.age) does not list {them} — \
             regenerate the kit, or rebuild the catalog from {those} with \
             `tapectl catalog rebuild --from-volume`"
        ));
    }
    if moved_count > 0 {
        reasons.push(format!(
            "{} moved to another place after the last heir kit \
             ({last_kit}): the cover sheet's list of places and the locations inside \
             catalog.db.age still show the old ones — regenerate the kit, reprint \
             COVER.txt and correct its \"Tapes are at\" box",
            if moved_count == 1 {
                "1 volume was".to_string()
            } else {
                format!("{moved_count} volumes were")
            }
        ));
    }
    if reasons.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![AuditFinding {
        unit: "archive".into(),
        check: "escrow_kit_stale".into(),
        message: reasons.join("; and "),
        action: "tapectl key escrow-kit <DIR>".to_string(),
    }])
}

/// A unit's current copy count for `audit`'s `copy_count` check.
///
/// `pub(crate)` (not private) so other modules' tests (`cli::unit`'s,
/// `volume::rebuild`'s) can call this
/// directly against the same fixture a gate (`unit mark-tape-only`,
/// `snapshot mark-reclaimable`) is tested with, proving `audit` and the
/// gates agree on the number rather than merely asserting each in
/// isolation — that equality is the property issue #89 exists to
/// establish.
///
/// Routes through the shared ADR-0004 predicate
/// (`policy::coverage::eligible`): a write's own `status = 'completed'`
/// only proves its volume was sealed at write time, not that it still is.
/// The audit's volume-level compaction check: every volume whose live data
/// has fallen below `threshold` of the archive data written to it, AND
/// which holds some reclaimable data, yields one `compaction_candidate`
/// warning.
///
/// Group-A (issue #96): compaction targets a *finished* volume, so the
/// candidate set is the ADR-0004 `sealed` predicate. Before that fix this
/// query filtered `status IN ('active','full')` — a set no v2 write has ever
/// left behind (`SealedPending::confirm` writes `sealed`) — so the loop
/// iterated nothing and the audit passed *silently*, which is
/// indistinguishable from a clean result. That is the failure ADR-0001
/// exists to prevent.
///
/// Issue #353: the ratio and the candidate rule are
/// [`crate::cli::report::CompactionRow`]'s — the same derivation `report
/// compaction-candidates` prints — measured over slice data only, never
/// `volumes.bytes_written` (which includes the fixed per-volume metadata
/// and made every small fresh volume look half dead).
///
/// A volume holding a `range` is a candidate like any other, sized by the
/// slices it holds (T5.3; ADR-0012 item 288 over item 133).
///
/// The caller keeps the `unit_filter.is_none()` gate: this is a volume-level
/// check and must not start firing for `audit --unit X`.
fn compaction_findings(conn: &Connection, threshold: f64) -> Result<Vec<AuditFinding>> {
    Ok(crate::cli::report::compaction_candidate_rows(conn)?
        .into_iter()
        .filter(|row| row.is_candidate(threshold))
        .map(|row| AuditFinding {
            unit: format!("volume:{}", row.label),
            check: "compaction_candidate".into(),
            message: format!(
                "{}, below the {:.0}% compaction threshold",
                row.describe_utilization(),
                threshold * 100.0
            ),
            action: format!("tapectl volume compact-read {}", row.label),
        })
        .collect())
}

// `Scope::Archive` adapters for the three archive-wide functions above: same
// bodies, same call signatures (existing tests call
// `escrow_identity_findings`/`escrow_kit_findings`/`compaction_findings`
// directly), just wrapped to the `ArchiveFn` shape `CHECKS` needs. All three
// only ever produce warnings (ADR-0004: none of these are violations).

fn check_compaction_candidate(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: compaction_findings(ctx.conn, ctx.config.compaction.utilization_threshold)?,
    })
}

fn check_escrow_kit(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: escrow_kit_findings(ctx.conn)?,
    })
}

fn check_read_error_trend(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: read_error_trend_findings(ctx.conn, ctx.config.health().read_error_rise_factor)?,
    })
}

/// Issue #421: one warning per cartridge whose corrected read errors per
/// GiB rose past `factor` between its last two recorded verifies in the
/// same drive, or, with no earlier verify in the newest one's drive, across
/// two drives (T6, item 347 Q23). A warning, never a violation: the data still verified (ADR-0004's
/// advisory audit), and the factor is provisional (ADR-0012 item 12).
fn read_error_trend_findings(conn: &Connection, factor: f64) -> Result<Vec<AuditFinding>> {
    Ok(crate::tape::read_errors::trends(conn)?
        .into_iter()
        .filter_map(|t| {
            let volume = t
                .points
                .last()
                .map(|p| p.volume.clone())
                .unwrap_or_default();
            // T6 (item 347 Q23): the trend compares only verifies in the
            // same drive. A rise from a verify in another drive, with none
            // earlier in the newest one's, is not the cartridge's: still a
            // warning (the same check, the same exit), its fix a verify
            // again in the first drive.
            let (message, action) = match t.rising(factor) {
                Some(rise) => (
                    crate::tape::read_errors::rise_message(&t, rise, factor),
                    // #468 item 4: `volume write` of a label no `volume init`
                    // made is `VolumeNotFound`, so the fresh cartridge is
                    // initialised as that volume by the write itself
                    // (`--init`, ADR-0012 2026-10-15 item 59) or by `volume
                    // init` first, which a cartridge needing `--generation`
                    // or `--cartridge` must do.
                    format!(
                        "tapectl volume read-slices <UNIT> --from {volume} for each unit on \
                         it, then load a fresh cartridge and run tapectl volume write \
                         <NEW_LABEL> --init (or tapectl volume init <NEW_LABEL> first, if the \
                         cartridge needs --generation or --cartridge)"
                    ),
                ),
                None => {
                    let across = t.across_drives(factor)?;
                    (
                        crate::tape::read_errors::across_drives_message(&t, &across, factor),
                        format!(
                            "load the cartridge in drive {} and run tapectl volume verify \
                             {volume}",
                            across.first
                        ),
                    )
                }
            };
            Some(AuditFinding {
                unit: if t.cartridge.starts_with("volume:") {
                    t.cartridge.clone()
                } else {
                    format!("cartridge:{}", t.cartridge)
                },
                check: "read_error_trend".into(),
                message,
                action,
            })
        })
        .collect())
}

fn check_escrow_identity_mismatch(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: escrow_identity_findings(ctx.conn, ctx.escrow)?,
    })
}

// NO FULL VERIFY (#387, ADR-0012 2026-10-06 item 1).
//
// A write's confirm is quick by default, and a passing quick confirm seals:
// the volume counts as a copy with its front index and seal read back but
// none of its bytes. Every such volume is named, once, until a full
// `volume verify` passes on it — the readback the write no longer does.
// A warning, never a violation (ADR-0004): the copy is real, only its
// end-to-end evidence is missing. Archive-wide, because the gap is a
// volume's, whatever units it holds.
/// The folders under each configured collection root that no unit holds, as
/// `collection sync` discovers them (`collection::sync::unregistered_folders`:
/// the same walk, never a second one). One warning per collection naming
/// them, with `collection sync` as the next command. An audit of one unit has
/// no archive to judge, so it reads none (#534).
fn check_collection_unsynced(ctx: &Ctx<'_>) -> Result<Findings> {
    let mut f = Findings::default();
    if ctx.unit_filter.is_some() {
        return Ok(f);
    }
    for lib in &ctx.config.collections {
        let folders = crate::collection::sync::unregistered_folders(ctx.conn, lib)?;
        if folders.is_empty() {
            continue;
        }
        let root = crate::collection::canonical_root(lib)?;
        let names: Vec<String> = folders
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap_or(p).display().to_string())
            .collect();
        let shown = names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let more = match names.len() {
            n if n > 5 => format!(", and {} more", n - 5),
            _ => String::new(),
        };
        f.warnings.push(AuditFinding {
            unit: "archive".into(),
            check: "collection_unsynced".into(),
            message: format!(
                "{} under collection \"{}\" {} not a unit, so no tape holds {}: {shown}{more}",
                crate::render::plural(names.len() as i64, "folder", "folders"),
                lib.name,
                if names.len() == 1 { "is" } else { "are" },
                if names.len() == 1 { "it" } else { "them" },
            ),
            // `collection sync` takes no NAME: it syncs every collection (U1).
            action: "tapectl collection sync".to_string(),
        });
    }
    Ok(f)
}

fn check_drill_age(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: drill_age_findings(ctx.conn, ctx.config.defaults.drill_interval_days())?,
    })
}

/// One warning when no heir drill is recorded, or the newest is older than
/// `interval_days`. Silent when no volume holds written bytes: nothing
/// could be drilled yet. A warning, never a violation (ADR-0004).
fn drill_age_findings(conn: &Connection, interval_days: i64) -> Result<Vec<AuditFinding>> {
    // `coverage` owns every `volumes.status` predicate: a volume that holds
    // bytes a verify could read is one an heir could drill.
    let drillable: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM volumes v WHERE {})",
            policy::coverage::holds_bytes_to_verify("v")
        ),
        [],
        |r| r.get(0),
    )?;
    if !drillable {
        return Ok(Vec::new());
    }
    let (newest, age): (Option<String>, Option<i64>) = conn.query_row(
        "SELECT MAX(recorded_at),
                CAST(julianday('now') - julianday(MAX(recorded_at)) AS INTEGER)
         FROM drills",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let message = match (newest, age) {
        (Some(when), Some(days)) if days > interval_days => format!(
            "the newest recorded heir drill is from {when}, {days} days ago (more than the \
             {interval_days} days of drill_interval_days)"
        ),
        (Some(_), _) => return Ok(Vec::new()),
        (None, _) => "no heir drill is recorded: nothing shows that RESTORE.sh restores \
                      a tape with the stock tools alone"
            .to_string(),
    };
    Ok(vec![AuditFinding {
        unit: "archive".into(),
        check: "drill_age".into(),
        message,
        action: "run RESTORE.sh from a sealed tape as an heir would (the operator guide's \
                 \"Annually — the heir-path restore drill\"), then tapectl drill record LABEL"
            .into(),
    }])
}

fn check_no_full_verify(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: no_full_verify_findings(ctx.conn)?,
    })
}

fn no_full_verify_findings(conn: &Connection) -> Result<Vec<AuditFinding>> {
    Ok(
        crate::policy::evidence::sealed_without_full_verify(conn, None)?
            .into_iter()
            .map(|label| AuditFinding {
                unit: "archive".into(),
                check: "no_full_verify".into(),
                message: format!(
                    "volume \"{label}\" is sealed with no full readback recorded — its \
                     write confirmed the front index and seal only"
                ),
                action: format!("tapectl volume verify {label}"),
            })
            .collect(),
    )
}

// VOLUME VERIFY AGE (#454, ADR-0012 2026-10-15 (later) item 67).
//
// `verify_age` takes the newest passing full readback over EVERY volume that
// holds a unit, so the home copy keeps the unit's clock fresh while the
// offsite copy goes unread for years. This is the per-volume view: for each
// volume that counts as a copy (`coverage::eligible`) and holds a completed
// write or a `range` (#478: a range's slices are on it), the newest passing
// FULL readback, dated by its start
// (`evidence::full_readback_date`, ADR-0012 2026-10-07 item 30), against the
// shortest resolved `verify_interval_days` among the units on it (an archive
// set's, else `[defaults] verify_interval_days`, #453). Past it, the volume is named with its
// cartridge and its place, so the operator knows which tape to fetch.
//
// A volume with no passing full readback at all is `no_full_verify`'s, named
// once there, not twice here; a volume no unit gives an interval has no
// clock. One statement however many volumes there are (the budget pin in
// `tests/catalog_budget.rs`). A warning, never a violation (ADR-0004).
fn check_volume_verify_age(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: volume_verify_age_findings(
            ctx.conn,
            Some(ctx.config.defaults.verify_interval_days),
        )?,
    })
}

/// `defaults_interval` is `[defaults] verify_interval_days` (#453): a unit
/// with no archive set, or whose set carries no interval, takes it, as
/// `policy::resolve` does (365 days when the file does not say, ADR-0012
/// item 75). Without it, a host with no archive sets (home2) would have no
/// per-volume clock.
fn volume_verify_age_findings(
    conn: &Connection,
    defaults_interval: Option<i64>,
) -> Result<Vec<AuditFinding>> {
    Ok(
        policy::evidence::volumes_past_verify_interval(conn, defaults_interval)?
            .into_iter()
            .map(|v| {
                let age = v
                    .age_days
                    .map_or_else(String::new, |a| format!(", {a} days ago"));
                AuditFinding {
                    unit: format!("volume:{}", v.label),
                    check: "volume_verify_age".into(),
                    message: format!(
                        "volume \"{label}\" ({cartridge}, {at}) was last read back in full on \
                         {}{age}: past the {days}-day verify interval of the unit on it \
                         with the shortest one, whatever the unit's other copies show",
                        crate::render::table_time(&v.last_full),
                        label = v.label,
                        days = v.interval_days,
                        cartridge = v
                            .barcode
                            .as_ref()
                            .map_or("no cartridge recorded".to_string(), |b| format!(
                                "cartridge {b}"
                            )),
                        at = v
                            .place
                            .as_ref()
                            .map_or("no place recorded".to_string(), |p| format!("at {p}")),
                    ),
                    action: format!("tapectl volume verify {}", v.label),
                }
            })
            .collect(),
    )
}

// LAST VERIFY FAILED (review 15 Q5, B7-2, ADR-0012 item 365). One warning
// per volume that counts as a copy whose newest full readback with a verdict
// failed (`evidence::newest_full_verify_failed`). The copy still counts: a
// failure that did not prove the medium bad does not quarantine it (the
// 2026-09-17 correction), so this is a warning, never a violation
// (ADR-0004).
fn check_last_verify_failed(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: policy::evidence::newest_full_verify_failed(ctx.conn)?
            .into_iter()
            .map(|v| AuditFinding {
                unit: format!("volume:{}", v.label),
                check: "last_verify_failed".into(),
                message: format!(
                    "volume \"{label}\"'s newest full readback, started {at}, failed ({failed} \
                     of {checked} slices failed): an older pass no longer vouches for it. The \
                     copy still counts",
                    label = v.label,
                    at = crate::render::table_time(&v.started_at),
                    failed = v.slices_failed,
                    checked = v.slices_checked,
                ),
                action: format!("clean the drive, then tapectl volume verify {}", v.label),
            })
            .collect(),
    })
}

// VERSION CONFLICT (r33, the CTO's ruling of 2026-12-22). One warning per
// open mark (`rebuild::VersionConflict::of`, out of `Ctx::marks`), on every
// run until a rebuild of the tape finds the version the same or the volume
// is given up. A warning, never a violation (ADR-0004).
fn check_version_conflict(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: ctx
            .marks
            .iter()
            .filter_map(crate::volume::rebuild::VersionConflict::of)
            .map(|c| AuditFinding {
                unit: format!("volume:{}", c.volume),
                check: "version_conflict".into(),
                message: format!("{} ({})", c.fact(), c.details),
                action: c.way_on(),
            })
            .collect(),
    })
}

// CATALOG IMPORTED (the owner's ruling of 2026-12-23). One warning while an
// import is not settled, however many are, naming the volumes it brought back
// into service that still count. A warning, never a violation (ADR-0004).
fn check_catalog_imported(ctx: &Ctx<'_>) -> Result<Findings> {
    let Some(import) = crate::db::marks::UnsettledImports::of(ctx.marks) else {
        return Ok(Findings::default());
    };
    Ok(Findings {
        violations: Vec::new(),
        warnings: vec![AuditFinding {
            unit: "catalog".into(),
            check: "catalog_imported".into(),
            message: import.fact(),
            action: import.way_on(),
        }],
    })
}

// KEY FILES (C-1). Each key the catalog records against its file under the
// home's `keys/`: a file that is another key is a violation, one that is
// missing where the catalog says it was here, or unreadable, a warning (the
// owner's ruling of 2026-12-23). One finding per key, and no off switch.
fn check_key_files(ctx: &Ctx<'_>) -> Result<Findings> {
    let Some(keys_dir) = ctx.keys_dir else {
        return Ok(Findings::default());
    };
    let mut out = Findings::default();
    let sealed_to =
        |key: &str| crate::policy::tenancy::a_tape_may_be_sealed_to(ctx.written_sets, key);
    let shown = match ctx.config.split_file() {
        Some(_) => keys_dir.display().to_string(),
        None => "keys".to_string(),
    };
    for f in crate::crypto::keys::key_file_findings(ctx.conn, keys_dir, &shown, &sealed_to)? {
        let list = if f.wrong {
            &mut out.violations
        } else {
            &mut out.warnings
        };
        list.push(AuditFinding {
            unit: format!("key:{}", f.alias),
            check: "key_files".into(),
            message: f.message,
            action: f.action,
        });
    }
    Ok(out)
}

// TAPE ALERT (#308). One warning per live volume whose cartridge raised a
// medium or unclassed TapeAlert no passed full verify STARTED after, and one
// per drive for its cleaning and drive flags (T5, ADR-0012 item 347 Q23),
// whose fix is the class's verdict, less the flags 20 and 21 a `drive
// cleaned` at or after them answers (Q36, item 349; Q45, item 350: not 22 or
// 23, raised when a cleaning did not happen); the rules are in
// `policy::tape_alerts`.
// A warning, never a violation (ADR-0004): the copy still counts.
fn check_tape_alert(ctx: &Ctx<'_>) -> Result<Findings> {
    let raised = crate::policy::tape_alerts::raised(ctx.conn)?;
    let drives = raised.drives.iter().map(|d| AuditFinding {
        unit: d.unit(),
        check: "tape_alert".into(),
        message: d.message(),
        action: drive_alert_action(d),
    });
    let volumes = raised.volumes.iter().map(|v| AuditFinding {
        unit: format!("volume:{}", v.label),
        check: "tape_alert".into(),
        message: v.message(),
        action: format!("tapectl volume verify {}", v.label),
    });
    Ok(Findings {
        violations: Vec::new(),
        warnings: drives.chain(volumes).collect(),
    })
}

/// What a recorded cleaning clears: how a drive finding whose flags ask for a
/// cleaning (20 and 21) says it is answered, worded as `drive poll`'s
/// cleaning line (finding U6, round 2; items 349 Q36 and 350 Q45).
const CLEANING_CLEARS: &str =
    "insert a cleaning cartridge, then record it with `tapectl drive cleaned`: that clears \
     flags 20 and 21";

/// What clears a drive finding's other flags (22, 23 and the drive's own):
/// the volumes' passed full verify, as a volume finding's action names it.
const VERIFY_CLEARS_IT: &str =
    "it clears when a full `tapectl volume verify <label>` passes on each volume it was \
     raised with";

/// [`VERIFY_CLEARS_IT`] beside [`CLEANING_CLEARS`].
const VERIFY_CLEARS_THE_REST: &str =
    "the other flags clear when a full `tapectl volume verify <label>` passes on each volume \
     they were raised with";

/// A drive finding's action: what its flags ask (the class verdicts,
/// [`crate::policy::tape_alerts::DriveAlerts::action`], ADR-0012 item 347
/// Q23), then what clears it (finding U6): a recorded `drive cleaned` for a
/// flag that asks for a cleaning, the volumes' passed full verify for the
/// rest. A flag asks for a cleaning when its ask is the cleaning class's own
/// verdict, so the rule of which flags those are is not written here again.
/// A cleaning answers nothing on a drive no contact named (`drive:unknown`,
/// Q36), so there every flag clears by the verify.
fn drive_alert_action(d: &crate::policy::tape_alerts::DriveAlerts) -> String {
    use crate::tape::alert_flags::{cleaning_action, AlertClass};
    let (mut cleaning, mut other) = (false, false);
    for (n, _) in d.sightings.iter().flat_map(|s| s.flags.iter()) {
        if d.drive.is_some()
            && cleaning_action(u16::from(*n)) == Some(AlertClass::Cleaning.verdict())
        {
            cleaning = true;
        } else {
            other = true;
        }
    }
    let mut parts = vec![d.action()];
    if cleaning {
        parts.push(CLEANING_CLEARS.to_string());
    }
    if other {
        parts.push(
            if cleaning {
                VERIFY_CLEARS_THE_REST
            } else {
                VERIFY_CLEARS_IT
            }
            .to_string(),
        );
    }
    parts.join("; ")
}

// SHORT SEAL (#420; ADR-0012 items 112 and 288; layout-session.md, "volumes.ended_after").
//
// The invariants `audit` checks of a tape that ended early, of a `completed`
// row and of a range:
//
// - `completed_past_ending`: every `completed` row on a volume with
//   `ended_after` set has all its slices at positions at or before it. One
//   past it is a unit the tape does not hold whole counted as a copy.
// - `completed_without_every_slice` (ADR-0012 item 288): a `completed` row
//   holds a `written` position of every slice of its set, 1 to N. A
//   `completed` row is a copy of the whole set, and one that lacks a slice
//   counts copies that do not exist.
//
// From 1.7.0 (#478, coordinator fork X27; ADR-0012 items 121 and 122,
// `volume-format-v3.md` §5.3), three of a `range` row, which every unit's
// write may now leave (item 288):
//
// - `range_written_past_ending`: on a volume with `ended_after` set, a range's
//   `written` positions are at or before it (confirm turns the ones after it
//   `pending`). One past it is a slice the tape does not hold counted as a
//   copy of that slice.
// - `range_not_one_run`: a range's `written` slices are one unbroken stretch
//   in slice order (item 122). A gap means the catalog does not say which
//   slices the tape holds.
// - `range_without_written_slice`: a range holds at least one slice; a write
//   whose tape holds none of its set has no row at all.
//
// Confirm, `catalog rebuild` and the adoption of a lost write all keep every
// one of them, so any finding is a catalog someone edited, or a bug. Warnings,
// as every archive-wide check (ADR-0004), named per volume and kind. ONE
// statement for every volume and every invariant (the budget pin in
// `tests/catalog_budget.rs`), each branch reaching writes and positions from
// the volumes by index, never through a derived table (which would be a pass
// of its own). A short seal itself draws no finding: it is a normal,
// successful end of a write, and a warning for it would hold `audit` at exit 1
// for the life of every such tape.
fn check_short_seal(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: short_seal_findings(ctx.conn)?,
    })
}

fn short_seal_findings(conn: &Connection) -> Result<Vec<AuditFinding>> {
    // The written slices of the range `w`: their count, and the span of their
    // slice numbers. Equal for one unbroken range; NULL span with none written.
    let written = |what: &str| {
        format!(
            "(SELECT {what} FROM write_positions xp
                JOIN stage_slices xl ON xl.id = xp.stage_slice_id
               WHERE xp.write_id = w.id AND xp.status = 'written')"
        )
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT 'completed_past_ending', v.label, v.ended_after,
                COUNT(DISTINCT w.id), MAX(CAST(wp.position AS INTEGER))
           -- CROSS JOIN fixes the order (SQLite's rule): the short-sealed
           -- volumes first, their writes and positions by index, so no pass
           -- is made over every position in the catalog.
           FROM volumes v
           CROSS JOIN writes w ON w.volume_id = v.id AND w.status = 'completed'
           CROSS JOIN write_positions wp ON wp.write_id = w.id
          WHERE v.ended_after IS NOT NULL
            AND CAST(wp.position AS INTEGER) > v.ended_after
          GROUP BY v.id
         UNION ALL
         SELECT 'completed_without_every_slice', v.label, NULL, COUNT(*), NULL
           FROM volumes v JOIN writes w ON w.volume_id = v.id
          WHERE w.status = 'completed'
            AND EXISTS (SELECT 1 FROM stage_slices xs
                         WHERE xs.stage_set_id = w.stage_set_id
                           AND NOT EXISTS (SELECT 1 FROM write_positions xq
                                            WHERE xq.write_id = w.id
                                              AND xq.stage_slice_id = xs.id
                                              AND xq.status = 'written'))
          GROUP BY v.id
         UNION ALL
         SELECT 'range_written_past_ending', v.label, v.ended_after,
                COUNT(DISTINCT w.id), MAX(CAST(wp.position AS INTEGER))
           FROM volumes v
           CROSS JOIN writes w ON w.volume_id = v.id AND w.status = 'range'
           CROSS JOIN write_positions wp ON wp.write_id = w.id AND wp.status = 'written'
          WHERE v.ended_after IS NOT NULL
            AND CAST(wp.position AS INTEGER) > v.ended_after
          GROUP BY v.id
         UNION ALL
         SELECT 'range_not_one_run', v.label, NULL, COUNT(*), NULL
           FROM volumes v JOIN writes w ON w.volume_id = v.id
          WHERE w.status = 'range'
            AND {count} <> {run}
          GROUP BY v.id
         UNION ALL
         SELECT 'range_without_written_slice', v.label, NULL, COUNT(*), NULL
           FROM volumes v JOIN writes w ON w.volume_id = v.id
          WHERE w.status = 'range'
            AND NOT EXISTS (SELECT 1 FROM write_positions xp
                             WHERE xp.write_id = w.id AND xp.status = 'written')
          GROUP BY v.id
         ORDER BY 2, 1",
        count = written("COUNT(*)"),
        run = written("MAX(xl.slice_number) - MIN(xl.slice_number) + 1"),
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(check, label, ended_after, writes, last)| {
            let writes = crate::render::plural(writes, "write", "writes");
            let message = match check.as_str() {
                "completed_past_ending" => format!(
                    "volume \"{label}\" ended after tape file {}, but {writes} on it \
                     recorded `completed` have a slice past that (up to file {}): those units \
                     are not on this tape whole, yet they count as copies",
                    ended_after.unwrap_or_default(),
                    last.unwrap_or_default()
                ),
                "completed_without_every_slice" => format!(
                    "volume \"{label}\" has {writes} recorded `completed` that lack a `written` \
                     position of some slice of their set: a `completed` write is a copy of every \
                     slice, 1 to N, so those units count copies that do not exist"
                ),
                "range_written_past_ending" => format!(
                    "volume \"{label}\" ended after tape file {}, but {writes} recorded `range` on \
                     it record a slice `written` past that (up to file {}): those slices are not \
                     on this tape, yet they count as copies of those slices",
                    ended_after.unwrap_or_default(),
                    last.unwrap_or_default()
                ),
                "range_not_one_run" => format!(
                    "volume \"{label}\" has {writes} recorded `range` whose `written` slices are \
                     not one unbroken stretch: a volume holds at most one unbroken range of a \
                     stage set, so this catalog does not say which slices the tape holds"
                ),
                _ => format!(
                    "volume \"{label}\" has {writes} recorded `range` with no slice \
                     `written`: a range is the slices the tape holds, and a write whose tape \
                     holds none of its set has no row"
                ),
            };
            AuditFinding {
                unit: format!("volume:{label}"),
                check,
                message,
                // A full verify reads the seal where the catalog says the tape
                // ended and names any disagreement (`ended_after_disagrees`).
                action: format!("tapectl volume verify {label}"),
            }
        })
        .collect())
}

// SPAN IN PROGRESS (#478; ADR-0012 item 128; layout-session.md, "Promotion
// and the retire floor": "`audit` names a span still in progress and the
// slices it is missing").
//
// A spanning version becomes `current` once every slice of one of its stage
// sets is on a sealed volume ([`policy::coverage::every_slice_on_sealed_volume_sql`],
// the rule confirm, adoption and `catalog rebuild` promote by). Until then it
// stays `staged` and counts no copy, however many of its slices are on tape,
// and only the retire floor protects its ranges. This names each such set:
// a version neither current nor released (`reclaimable`/`purged`) with a
// `range` on a sealed volume, the slices that are on no sealed volume, and
// the sealed volumes that hold the rest, each with its run. The span is
// [`policy::coverage::sealed_range`]'s; "sealed" is the volume's status
// alone (the holders' [`policy::coverage::index_holder`], the same test as
// the promotion rule's, coordinator fork X33), so a quarantined holder is
// named too: the index lists it, and the promotion rule counts it.
//
// A warning (ADR-0004): a span in progress is the normal state between two
// tapes of a span. ONE statement for the whole catalog (the budget pin in
// `tests/catalog_budget.rs`), driven from the `range` writes and reaching
// everything else by index: rows of two kinds, each missing slice and each
// sealed holder with its run, grouped here.
fn check_span_in_progress(ctx: &Ctx<'_>) -> Result<Findings> {
    Ok(Findings {
        violations: Vec::new(),
        warnings: span_in_progress_findings(ctx.conn, ctx.config)?,
    })
}

/// One span in progress, as [`span_in_progress_findings`] gathers it.
#[derive(Default)]
struct SpanInProgress {
    set: i64,
    unit: String,
    version: i64,
    slices: i64,
    missing: std::collections::BTreeSet<i64>,
    /// Each sealed holder's label and its run of `written` slices.
    holders: std::collections::BTreeMap<String, (i64, i64)>,
}

/// `numbers` as runs: `[1, 2, 3, 5]` reads "1-3, 5".
fn slice_runs(numbers: &std::collections::BTreeSet<i64>) -> String {
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for &n in numbers {
        match runs.last_mut() {
            Some((_, last)) if *last + 1 == n => *last = n,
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

fn span_in_progress_findings(conn: &Connection, config: &Config) -> Result<Vec<AuditFinding>> {
    use std::collections::BTreeMap;
    // The span: a range `w` on a sealed volume `v`, of a set `ss` whose
    // version is neither promoted nor released and which some slice of is on
    // no sealed volume. Driven from `writes` (the range rows), the rest by key.
    let span = "FROM writes w
         CROSS JOIN volumes v ON v.id = w.volume_id
         CROSS JOIN stage_sets ss ON ss.id = w.stage_set_id
         CROSS JOIN snapshots s ON s.id = ss.snapshot_id
         CROSS JOIN units u ON u.id = s.unit_id";
    let span_where = format!(
        "{span_in_progress}
         AND s.status NOT IN ('current', 'reclaimable', 'purged')
         AND NOT {promoted}",
        span_in_progress = policy::coverage::sealed_range("w", "v", None),
        promoted = policy::coverage::every_slice_on_sealed_volume_sql("ss.id", None),
    );
    let slices = "(SELECT COUNT(*) FROM stage_slices al WHERE al.stage_set_id = ss.id)";
    let mut stmt = conn.prepare(&format!(
        "SELECT ss.id, u.name, s.version, {slices}, 'missing', NULL, ml.slice_number, NULL
         {span}
         CROSS JOIN stage_slices ml ON ml.stage_set_id = ss.id
         WHERE {span_where}
           AND NOT EXISTS (
             SELECT 1 FROM writes qw JOIN volumes qv ON qv.id = qw.volume_id
              WHERE qw.stage_set_id = ss.id AND {holder_sealed}
                AND (qw.status = 'completed'
                     OR (qw.status = 'range'
                         AND EXISTS (SELECT 1 FROM write_positions qp
                                      WHERE qp.write_id = qw.id AND qp.stage_slice_id = ml.id
                                        AND qp.status = 'written'))))
         UNION ALL
         SELECT ss.id, u.name, s.version, {slices}, 'holder', hv.label,
                MIN(hl.slice_number), MAX(hl.slice_number)
         {span}
         CROSS JOIN writes hw ON hw.stage_set_id = ss.id
         CROSS JOIN volumes hv ON hv.id = hw.volume_id
         CROSS JOIN write_positions hp ON hp.write_id = hw.id AND hp.status = 'written'
         CROSS JOIN stage_slices hl ON hl.id = hp.stage_slice_id
         WHERE {span_where}
           AND {holds_hw} AND {hv_sealed}
         GROUP BY w.id, hw.id",
        holder_sealed = policy::coverage::index_holder("qv"),
        hv_sealed = policy::coverage::index_holder("hv"),
        holds_hw = crate::policy::coverage::holds_slices("hw")
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<i64>>(7)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut spans: BTreeMap<i64, SpanInProgress> = BTreeMap::new();
    for (set, unit, version, slices, kind, label, first, last) in rows {
        let span = spans.entry(set).or_default();
        span.set = set;
        span.unit = unit;
        span.version = version;
        span.slices = slices;
        if kind == "missing" {
            span.missing.insert(first);
        } else if let Some(label) = label {
            span.holders.insert(label, (first, last.unwrap_or(first)));
        }
    }
    // A set with no slice rows has nothing to name (and never meets the
    // promotion rule either way).
    let named: std::collections::BTreeSet<i64> = spans
        .iter()
        .filter(|(_, span)| !span.missing.is_empty())
        .map(|(set, _)| *set)
        .collect();
    let mut spans: Vec<SpanInProgress> = spans
        .into_values()
        .filter(|span| !span.missing.is_empty())
        .collect();
    spans.sort_by(|a, b| (&a.unit, a.version).cmp(&(&b.unit, b.version)));
    let mut findings: Vec<((String, i64), AuditFinding)> = spans
        .into_iter()
        .map(|span| -> Result<((String, i64), AuditFinding)> {
            let holders = span
                .holders
                .iter()
                .map(|(label, (first, last))| {
                    if first == last {
                        format!("{label} (slice {first})")
                    } else {
                        format!("{label} (slices {first}-{last})")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let holders = match span.holders.len() {
                0 => "no sealed volume holds a written slice of it".to_string(),
                1 => format!("{holders} holds the rest"),
                _ => format!("{holders} hold the rest"),
            };
            let finding = AuditFinding {
                unit: span.unit.clone(),
                check: "span_in_progress".into(),
                message: format!(
                    "v{} is a span still in progress: {} {} of {} {} on no sealed \
                     volume yet, and {holders}. The version stays `staged`, and counts no \
                     copy, until every slice is on a sealed volume",
                    span.version,
                    if span.missing.len() == 1 {
                        "slice"
                    } else {
                        "slices"
                    },
                    slice_runs(&span.missing),
                    span.slices,
                    if span.missing.len() == 1 { "is" } else { "are" },
                ),
                // The next write plans the slices the span still owes first
                // (layout-session.md, "The plan order").
                action: next_cartridge_action(
                    continuation_generation(
                        conn,
                        span.set,
                        span.missing.first().copied().unwrap_or(1),
                        span.missing.last().copied().unwrap_or(1),
                    )?
                    .as_ref(),
                ),
            };
            Ok(((span.unit.clone(), span.version), finding))
        })
        .collect::<Result<Vec<_>>>()?;
    findings.extend(owed_by_copy_count(conn, config, &named)?);
    findings.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(findings.into_iter().map(|(_, f)| f).collect())
}

/// The generation the next cartridge of a continuing write must be (#597
/// 7-C2): that of the sealed volume holding the range that ends just before
/// the owed run (`first - 1`) or begins just after it (`last + 1`), which is
/// the join `volume::write::continuation_generation_refusal` holds the write
/// to (ADR-0012 items 86 and 300; One copy's span stays on one LTO
/// generation). The volume's label and media type; `None` when the catalog
/// knows no such range or records no media type for it.
fn continuation_generation(
    conn: &Connection,
    set: i64,
    first: i64,
    last: i64,
) -> Result<Option<(String, String)>> {
    // The rule is `continuation_generation_refusal`'s own, asked of it.
    let known = |ranges: Vec<(String, Option<String>)>| {
        ranges
            .into_iter()
            .find_map(|(label, media)| media.map(|m| (label, m)))
    };
    if first > 1 {
        let before = policy::coverage::sealed_ranges_adjoining(conn, set, true, first - 1)?;
        if let Some(found) = known(before) {
            return Ok(Some(found));
        }
    }
    Ok(known(policy::coverage::sealed_ranges_adjoining(
        conn,
        set,
        false,
        last + 1,
    )?))
}

/// What `span_in_progress` tells the operator to do: load a cartridge, of
/// the generation the catalog knows the write must continue on.
fn next_cartridge_action(joined: Option<&(String, String)>) -> String {
    let cartridge = match joined {
        Some((label, media)) => format!(
            "a fresh cartridge of {media} (the generation of {label}, whose range the \
             continuing write joins; one copy's span stays on one generation)"
        ),
        None => "a fresh cartridge".to_string(),
    };
    format!(
        "load {cartridge} and run tapectl volume write <NEW-LABEL> --init --full-confirm \
         --move-to <location>: it writes the slices the span still owes first"
    )
}

/// #589 (T5.1 Build item 5): the versions whose slices are owed in the
/// planner's sense and which the statement above does not name: a stage set
/// with a `range` row on a sealed volume ([`policy::coverage::sealed_range`])
/// and a slice short of its copy floor, its run
/// [`policy::coverage::owed_run_of_spanning_set`]'s (the rule the planner
/// and `--for-location` ask too), whatever the version's status (a `current` one
/// owed by copy count included; a released one is not planned). `named` are
/// the sets the statement above named already. One statement finds the sets
/// with a sealed range; only those pay a policy resolve and a slice count.
fn owed_by_copy_count(
    conn: &Connection,
    config: &Config,
    named: &std::collections::BTreeSet<i64>,
) -> Result<Vec<((String, i64), AuditFinding)>> {
    let sets: Vec<(i64, String, i64, i64)> = conn
        .prepare(&format!(
            "SELECT DISTINCT ss.id, u.name, s.version,
                    (SELECT COUNT(*) FROM stage_slices al WHERE al.stage_set_id = ss.id)
               FROM writes w
               CROSS JOIN volumes v ON v.id = w.volume_id
               CROSS JOIN stage_sets ss ON ss.id = w.stage_set_id
               CROSS JOIN snapshots s ON s.id = ss.snapshot_id
               CROSS JOIN units u ON u.id = s.unit_id
              WHERE {}
                AND s.status NOT IN ('reclaimable', 'purged')
              ORDER BY ss.id",
            policy::coverage::sealed_range("w", "v", None)
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (set, unit_name, version, num_slices) in sets {
        if named.contains(&set) {
            continue;
        }
        let Some(unit) = crate::db::queries::get_unit_by_name(conn, &unit_name)? else {
            continue;
        };
        // A policy that does not resolve is `audit`'s own finding, per unit.
        let Ok(resolved) = policy::resolve(conn, config, &unit) else {
            continue;
        };
        let Some(policy::coverage::OwedRun { first, last, floor }) =
            policy::coverage::owed_run_of_spanning_set(conn, config, &resolved, &unit.status, set)?
        else {
            continue;
        };
        let run = if first == last {
            format!("slice {first} of {num_slices} is")
        } else {
            format!("slices {first}-{last} of {num_slices} are")
        };
        out.push((
            (unit_name.clone(), version),
            AuditFinding {
                unit: unit_name,
                check: "span_in_progress".into(),
                message: format!(
                    "v{version} is a span still in progress: {run} on fewer sealed volumes \
                     than its copy floor of {floor}, and the continuing write is owed"
                ),
                action: next_cartridge_action(
                    continuation_generation(conn, set, first, last)?.as_ref(),
                ),
            },
        ));
    }
    Ok(out)
}

pub(crate) fn copy_count_for_unit(conn: &Connection, unit_id: i64) -> Result<i64> {
    let sql = format!(
        "SELECT {}",
        crate::policy::coverage::copy_count_expr(
            &crate::policy::coverage::CoverageQuery::current_unit("?1")
        )
    );
    Ok(conn.query_row(&sql, params![unit_id], |row| row.get(0))?)
}

/// A unit's current distinct-location count for `audit`'s
/// `location_presence` check. Same ADR-0004 routing as
/// [`copy_count_for_unit`] and for the same reason.
pub(crate) fn location_count_for_unit(conn: &Connection, unit_id: i64) -> Result<i64> {
    let sql = format!(
        "SELECT {}",
        crate::policy::coverage::location_count_expr(
            &crate::policy::coverage::CoverageQuery::current_unit("?1")
        )
    );
    Ok(conn.query_row(&sql, params![unit_id], |row| row.get(0))?)
}

/// How many of `unit_id`'s copies are recorded warehouse deposits
/// (ADR-0006), for `audit`'s `warehouse_copies` check. Same shared
/// expression, same scope, as [`copy_count_for_unit`] -- the deposit count
/// is always a subset of the copy count.
pub(crate) fn deposit_count_for_unit(conn: &Connection, unit_id: i64) -> Result<i64> {
    let sql = format!(
        "SELECT {}",
        crate::policy::coverage::deposit_count_expr(
            &crate::policy::coverage::CoverageQuery::current_unit("?1")
        )
    );
    Ok(conn.query_row(&sql, params![unit_id], |row| row.get(0))?)
}

#[derive(Debug)]
struct AuditFinding {
    unit: String,
    check: String,
    message: String,
    action: String,
}

/// The checks that fired, as `(severity, check, unit)`, for the tests of
/// other modules that pin what `audit` says of a catalog (T5.2, #550).
#[cfg(test)]
pub(crate) fn fired_for_test(
    conn: &Connection,
    config: &Config,
) -> Result<Vec<(&'static str, String, String)>> {
    let (violations, warnings) = collect_findings(conn, config, None)?;
    let mut out = Vec::new();
    for (severity, list) in [("violation", violations), ("warning", warnings)] {
        for f in list {
            out.push((severity, f.check, f.unit));
        }
    }
    Ok(out)
}

fn finding_json(f: &AuditFinding, severity: &str) -> serde_json::Value {
    serde_json::json!({
        "severity": severity,
        "unit": f.unit,
        "check": f.check,
        "message": f.message,
        "action": f.action,
    })
}

/// [`collect_findings_in`] of a catalog whose test has no home.
#[cfg(test)]
fn collect_findings(
    conn: &Connection,
    config: &Config,
    unit_filter: Option<&str>,
) -> Result<(Vec<AuditFinding>, Vec<AuditFinding>)> {
    collect_findings_in(conn, config, None, unit_filter)
}

#[cfg(test)]
mod tests {
    //! Issue #89 / ADR-0004: `copy_count_for_unit`/`location_count_for_unit`
    //! must re-qualify eligibility at USE time via the shared
    //! `policy::coverage::eligible` predicate, not trust `writes.status =
    //! 'completed'` alone -- see the doc comments on those two functions
    //! above for why. `audit` had no test module at all before this
    //! change; these tests cover both the extracted per-unit helpers and
    //! one full `run()` pass proving the violation actually surfaces.
    use super::*;

    /// The `keys/` of a catalog with no home: none of its rows says a key
    /// file was there.
    const NO_KEYS: &str = "/nonexistent/keys";

    /// C-1: a key file that is another key is a violation, one that is gone a
    /// warning, each naming its key; the keys as they were made are neither.
    #[test]
    fn a_wrong_key_file_is_a_violation_and_a_missing_one_a_warning() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = crate::config::TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        let file = |alias: &str| crate::crypto::keys::key_paths(&paths.keys_dir, "op", alias).1;
        let found = || {
            let (violations, warnings) =
                collect_findings_in(&conn, &Config::default(), Some(&paths.keys_dir), None)
                    .unwrap();
            let of = |list: Vec<AuditFinding>| -> Vec<String> {
                list.into_iter()
                    .filter(|f| f.check == "key_files")
                    .map(|f| f.unit)
                    .collect()
            };
            (of(violations), of(warnings))
        };
        assert_eq!(found(), (vec![], vec![]));
        std::fs::copy(file("backup"), file("primary")).unwrap();
        std::fs::remove_file(file("backup")).unwrap();
        assert_eq!(
            found(),
            (
                vec!["key:op-primary".to_string()],
                vec!["key:op-backup".to_string()]
            )
        );
        let exit = run(
            &conn,
            &Config::default(),
            &paths.keys_dir,
            None,
            false,
            false,
        );
        assert_eq!(exit.unwrap(), 2);
    }

    /// C-1: a key rotated out is asked for as long as a tape in service is
    /// sealed to it, or may be (its recipients are not recorded); then no
    /// longer, which is the way out for a private half that is gone.
    #[test]
    fn a_key_rotated_out_is_asked_for_while_a_tape_needs_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = crate::config::TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        let public = |alias: &str| -> String {
            conn.query_row(
                "SELECT public_key FROM encryption_keys WHERE alias = ?1",
                [alias],
                |r| r.get(0),
            )
            .unwrap()
        };
        let (primary, backup) = (public("op-primary"), public("op-backup"));
        let file = |alias: &str| crate::crypto::keys::key_paths(&paths.keys_dir, "op", alias).1;
        std::fs::copy(file("backup"), file("primary")).unwrap();
        conn.execute(
            "UPDATE encryption_keys SET is_active = 0 WHERE alias = 'op-primary'",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO units (id, uuid, name, tenant_id) VALUES (1, 'u', 'photos', 1);
             INSERT INTO snapshots (id, unit_id, version, source_path, status)
                 VALUES (1, 1, 1, '/p', 'current');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size, encrypted)
                 VALUES (1, 1, 'staged', 512, 1);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (1, 'V1', 'lto', 'x', 100, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (1, 1, 1, 'completed');",
        )
        .unwrap();
        let named = |recipients: Option<&[&String]>| -> Vec<String> {
            conn.execute(
                "UPDATE stage_sets SET key_fingerprints = ?1",
                [recipients.map(|r| serde_json::to_string(r).unwrap())],
            )
            .unwrap();
            let (violations, _) =
                collect_findings_in(&conn, &Config::default(), Some(&paths.keys_dir), None)
                    .unwrap();
            violations
                .into_iter()
                .filter(|f| f.check == "key_files")
                .map(|f| f.unit)
                .collect()
        };
        let asked = ["key:op-primary"];
        assert_eq!(named(Some(&[&primary, &backup])), asked);
        assert_eq!(named(None), asked);
        assert_eq!(named(Some(&[&backup])), Vec::<String>::new());
        // Given up, the tape needs no key.
        conn.execute("UPDATE volumes SET status = 'retired'", [])
            .unwrap();
        assert_eq!(named(Some(&[&primary])), Vec::<String>::new());
    }

    /// Review round 9 U7 (ADR-0012 item 359): a catalog error in the verify
    /// age query is the command's error (exit 75 when busy), not "never
    /// verified".
    #[test]
    fn verify_age_lets_a_catalog_error_through() {
        let (conn, _) = setup_unit_with_two_volumes("age", "sealed");
        let config = crate::config::Config::default();
        let unit = crate::db::queries::get_unit_by_name(&conn, "age")
            .unwrap()
            .unwrap();
        let resolved = crate::policy::resolve(&conn, &config, &unit).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE verification_sessions;")
            .unwrap();
        let (tenants, written_sets) = (Default::default(), Default::default());
        let (collections, copies_short) = (Default::default(), Default::default());
        let ctx = Ctx {
            conn: &conn,
            config: &config,
            escrow: None,
            dirty_rows: &[],
            tenants: &tenants,
            written_sets: &written_sets,
            unit_filter: None,
            keys_dir: None,
            resolved: Some(&resolved),
            collections: &collections,
            marks: &[],
            copies_short: &copies_short,
        };
        let Err(err) = check_verify_age(&ctx, &unit, Some(&resolved)) else {
            panic!("a catalog error must not read as never verified");
        };
        assert!(
            matches!(err, crate::error::TapectlError::Database(_)),
            "{err:?}"
        );
    }

    /// Review round 9 U2: a walk error does not blame the dotfile.
    #[test]
    fn an_unreadable_scan_names_the_folder_and_a_bad_dotfile_keeps_its_remedy() {
        let walk = unreadable_scan_remedy("unreadable: /u/sub: denied", Some("/u"));
        assert!(walk.contains("unreadable file or folder"), "{walk}");
        assert!(walk.contains("/u/.tapectl-unit.toml"), "{walk}");
        assert_eq!(
            unreadable_scan_remedy("bad toml", Some("/u")),
            "fix /u/.tapectl-unit.toml"
        );
    }

    /// Review round 9 W3 (ADR-0012 item 359): a copy recipe's destination is
    /// one shell word; a placeholder stays as it is.
    #[test]
    fn a_copy_recipe_quotes_a_location_name_with_spaces() {
        assert_eq!(
            Dest::at("safe at home").write_new(),
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to 'safe at home'"
        );
        assert_eq!(
            Dest::at("<OTHER-LOCATION>").write_other(),
            "tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <OTHER-LOCATION>"
        );
    }

    /// tenant + unit (no `current_path` — `audit::run` never touches disk
    /// for this check) + one 'current' snapshot + one 'staged' stage_set
    /// completed-written to two volumes: `{name}-SEALED` (always
    /// `sealed`) and `{name}-OTHER` (status = `second_volume_status`).
    /// Returns (conn, unit_id). Mirrors
    /// `unit::command_tests::adr0004_copy_eligibility::setup_unit_with_two_volumes`
    /// — duplicated rather than shared across files, consistent with this
    /// crate's existing per-file test-fixture convention.
    fn setup_unit_with_two_volumes(name: &str, second_volume_status: &str) -> (Connection, i64) {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
            params![format!("uuid-{name}"), name, tid],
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
            &format!(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('{name}-SEALED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')"
            ),
            [],
        )
        .unwrap();
        let vol1_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, vol1_id],
        )
        .unwrap();

        // Issue #242: 'quarantined' is a condition now, not a status --
        // translate it onto `observed_condition`, leaving `status` at
        // 'sealed'.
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
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, vol2_id],
        )
        .unwrap();

        (conn, unit_id)
    }

    /// tenant + unit `unit_name` + one `'current'` v1 snapshot + one
    /// stage_set at `stage_status` + ONE sealed volume
    /// (`{label_prefix}-SEALED`) with a completed write of it. Issue
    /// #209: `stage_status` is exactly the axis `additional_copy_action`
    /// branches on (`staging`/`staged` = live, everything else =
    /// released), and `label_prefix`/`unit_name` are independent
    /// parameters (unlike [`setup_unit_with_two_volumes`], where they are
    /// the same string) so more than one of these fixtures can coexist in
    /// one in-memory database without colliding on a volume label.
    fn setup_unit_with_one_stage_set(
        label_prefix: &str,
        unit_name: &str,
        stage_status: &str,
    ) -> (Connection, i64) {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
            params![format!("uuid-{unit_name}"), unit_name, tid],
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
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, ?2, 524288)",
            params![snap_id, stage_status],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();

        conn.execute(
            &format!(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('{label_prefix}-SEALED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')"
            ),
            [],
        )
        .unwrap();
        let vol_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, vol_id],
        )
        .unwrap();

        (conn, unit_id)
    }

    /// Issue #138 — the measurement that found it, verbatim. The same
    /// one-copy unit MUST keep reporting `copy_count` after it is marked
    /// `tape_only` (the source is deleted; the tape is all there is) or
    /// `missing`. From Milestone 6 until #138 it silently stopped.
    #[test]
    fn a_tape_only_unit_is_still_audited_for_copy_count() {
        for status in ["tape_only", "missing"] {
            // Second volume `retired`, so exactly one copy counts.
            let (conn, unit_id) = setup_unit_with_two_volumes(&format!("u-{status}"), "retired");
            let before = collect_findings(&conn, &Config::default(), None).unwrap();
            assert!(
                before.0.iter().any(|f| f.check == "copy_count"),
                "precondition: an active one-copy unit violates min_copies=2"
            );

            conn.execute(
                "UPDATE units SET status = ?1 WHERE id = ?2",
                params![status, unit_id],
            )
            .unwrap();
            let after = collect_findings(&conn, &Config::default(), None).unwrap();
            assert!(
                after.0.iter().any(|f| f.check == "copy_count"),
                "a `{status}` unit with one copy fell out of the copy_count check: \
                 violations={:?}",
                after.0.iter().map(|f| &f.check).collect::<Vec<_>>()
            );
        }
    }

    /// Issue #362: `retired` -- the one unit status the coverage checks
    /// left alone -- never had a writer and left the schema in migration
    /// 026, so every status a unit can have is audited. Pinned to the live
    /// CHECK so a status added later is a decision here, not a silent gap.
    #[test]
    fn every_unit_status_the_schema_permits_is_audited() {
        let mut audited: Vec<String> = ACTIVE_TAPE_ONLY_MISSING
            .iter()
            .map(|s| s.to_string())
            .collect();
        audited.sort();
        assert_eq!(audited, crate::db::live_status_check("units"));
    }

    /// Issue #73 / ADR-0006: a recorded warehouse deposit is a copy and a
    /// location. `audit`'s two derivations must see it, or a unit whose
    /// second copy lives in a warehouse reads as under-copied and
    /// single-location forever.
    #[test]
    fn copy_count_includes_a_warehouse_deposit() {
        let (conn, unit_id, _vol) =
            crate::policy::coverage::tests::setup_unit_with_deposit("active");
        assert_eq!(
            copy_count_for_unit(&conn, unit_id).unwrap(),
            2,
            "one sealed tape + one recorded warehouse deposit is two copies"
        );
    }

    #[test]
    fn location_count_includes_a_warehouse_deposit() {
        let (conn, unit_id, _vol) =
            crate::policy::coverage::tests::setup_unit_with_deposit("active");
        assert_eq!(
            location_count_for_unit(&conn, unit_id).unwrap(),
            2,
            "home (shelf) + glacier (warehouse) is two distinct locations"
        );
    }

    fn assert_copy_count_excludes_status(status: &str) {
        let (conn, unit_id) = setup_unit_with_two_volumes(&format!("audit-{status}"), status);
        let count = copy_count_for_unit(&conn, unit_id).unwrap();
        assert_eq!(count, 1, "a {status} second volume must not count");
    }

    #[test]
    fn copy_count_excludes_a_quarantined_volume() {
        assert_copy_count_excludes_status("quarantined");
    }

    #[test]
    fn copy_count_excludes_a_retired_volume() {
        assert_copy_count_excludes_status("retired");
    }

    #[test]
    fn copy_count_excludes_an_erased_volume() {
        assert_copy_count_excludes_status("erased");
    }

    #[test]
    fn copy_count_counts_two_sealed_volumes_as_two() {
        let (conn, unit_id) = setup_unit_with_two_volumes("audit-both-sealed", "sealed");
        let count = copy_count_for_unit(&conn, unit_id).unwrap();
        assert_eq!(count, 2, "two sealed volumes must both count");
    }

    /// Issue #209's exact failure scenario: unit `photos` v1 written to one
    /// sealed volume, staging released (`stage_sets.status = 'cleaned'`),
    /// `min_copies = 2` (the `Config::default()`). The old action,
    /// `tapectl stage create photos && tapectl volume write <LABEL>`, is
    /// refused by the first half and a no-op from the second — see the
    /// issue's "Failure scenario". The corrected action must pull the
    /// already-written, byte-identical ciphertext back with `read-slices`
    /// rather than re-stage from source (which the content does not need)
    /// or hand back a `stage create` this exact state refuses.
    #[test]
    fn copy_count_action_reads_slices_back_when_staging_was_released() {
        let (conn, unit_id) = setup_unit_with_one_stage_set("photos-cleaned", "photos", "cleaned");
        let (violations, _warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        let finding = violations
            .iter()
            .find(|f| f.check == "copy_count" && f.unit == "photos")
            .expect("one sealed copy against min_copies=2 must violate copy_count");

        assert_eq!(
            finding.action,
            "tapectl volume read-slices photos --from photos-cleaned-SEALED --version 1 && \
             tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>",
            "got: {}",
            finding.action
        );
        assert!(
            !finding.action.contains("stage create photos &&"),
            "must not hand back a bare `stage create` this catalog state refuses \
             (no `status = 'created'` snapshot exists once sealed): {}",
            finding.action
        );
        let _ = unit_id;
    }

    /// The sibling of the test above: the SAME shortfall, but the stage
    /// set was never cleaned after the write that produced it (`volume
    /// write` leaves the row `staged`, matching the state
    /// `destructive::refuse_last_eligible_copy`'s own "already staged"
    /// branch documents). Nothing needs restaging or reading back — the
    /// bytes are already sitting in staging, so the remedy is just another
    /// write.
    #[test]
    fn copy_count_action_writes_directly_when_slices_are_still_staged() {
        let (conn, unit_id) = setup_unit_with_one_stage_set("photos-staged", "photos2", "staged");
        let (violations, _warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        let finding = violations
            .iter()
            .find(|f| f.check == "copy_count" && f.unit == "photos2")
            .expect("one sealed copy against min_copies=2 must violate copy_count");

        assert_eq!(
            finding.action,
            "tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>",
            "got: {}",
            finding.action
        );
        let _ = unit_id;
    }

    #[test]
    fn location_count_ignores_a_quarantined_volume_even_with_a_location_set() {
        let (conn, unit_id) = setup_unit_with_two_volumes("audit-loc-quar", "quarantined");
        conn.execute(
            "INSERT INTO locations (name) VALUES ('home'), ('offsite')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'home')
             WHERE label = 'audit-loc-quar-SEALED'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'offsite')
             WHERE label = 'audit-loc-quar-OTHER'",
            [],
        )
        .unwrap();

        let count = location_count_for_unit(&conn, unit_id).unwrap();
        assert_eq!(
            count, 1,
            "a quarantined volume's location must not count, even though location_id is set"
        );
    }

    /// End-to-end: a unit whose only eligible copy sits on a quarantined
    /// volume must surface as a real `copy_count` VIOLATION through the
    /// full `audit::run` pipeline, not just through the extracted helper
    /// in isolation — this is the silent-failure scenario issue #89
    /// describes (quarantine is entered automatically at contact, with no
    /// operator decision, so `audit` is the one surface that can catch it
    /// after the fact).
    #[test]
    fn run_reports_a_violation_when_the_only_other_copy_is_quarantined() {
        let (conn, _unit_id) = setup_unit_with_two_volumes("audit-e2e", "quarantined");
        let config = Config::default();
        let exit_code = run(
            &conn,
            &config,
            NO_KEYS.as_ref(),
            Some("audit-e2e"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            exit_code, 2,
            "a unit with only 1 eligible copy (min_copies=2 default) must be a violation, not clean"
        );
    }

    /// Issue #96: the volume-status drift. `SealedPending::confirm` writes
    /// `volumes.status = 'sealed'`, but this check filtered `IN
    /// ('active','full')` — a set no v2 write ever leaves behind — so the
    /// candidate loop iterated nothing and the audit passed *silently*.
    /// A silently-clean audit is indistinguishable from a real clean
    /// result, which is exactly the failure ADR-0001 exists to prevent.
    mod issue96_volume_status_drift {
        use super::*;

        /// A conn with one tenant + one active unit; returns `(conn, unit_id)`.
        fn setup() -> (Connection, i64) {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-96', 'u96', ?1, 'mtime_size', 1, 'active')",
                params![tid],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            (conn, unit_id)
        }

        /// One volume of `status` holding `bytes_written` of media, of which
        /// `live` bytes belong to a `current` snapshot and `reclaimable`
        /// bytes to a `reclaimable` one. Every write is `completed`, so the
        /// only thing standing between this volume and the compaction query
        /// is `volumes.status`.
        fn seed_written_volume(
            conn: &Connection,
            unit_id: i64,
            label: &str,
            status: &str,
            bytes_written: i64,
            live: i64,
            reclaimable: i64,
        ) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, bytes_written, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000000, ?2, ?3)",
                params![label, bytes_written, status],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();

            for (n, snap_status, bytes) in
                [(0i64, "current", live), (1i64, "reclaimable", reclaimable)]
            {
                if bytes <= 0 {
                    continue;
                }
                let version = vol_id * 10 + n;
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, ?2, 'full', ?3, '/src')",
                    params![unit_id, version, snap_status],
                )
                .unwrap();
                let snap_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                     VALUES (?1, 'staged', 524288)",
                    params![snap_id],
                )
                .unwrap();
                let stage_set_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                               encrypted_bytes, sha256_plain, sha256_encrypted)
                     VALUES (?1, 0, ?2, ?2, 'p', 'e')",
                    params![stage_set_id, bytes],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![stage_set_id, snap_id, vol_id],
                )
                .unwrap();
            }
        }

        /// A second COPY of what `source_label` already carries: the same
        /// stage sets, written to a new volume.
        ///
        /// That is what a copy IS — identical content on another medium
        /// (ADR-0012) — and it is what the write path actually produces when
        /// an operator writes one stage set to two tapes. Calling
        /// [`seed_written_volume`] twice does NOT produce this: it mints a
        /// fresh snapshot per volume, so the unit ends up with two distinct
        /// `'current'` VERSIONS holding one copy each, which is a unit with
        /// no redundancy at all (issue #153).
        fn seed_second_copy_of(
            conn: &Connection,
            source_label: &str,
            label: &str,
            status: &str,
            bytes_written: i64,
        ) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, bytes_written, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000000, ?2, ?3)",
                params![label, bytes_written, status],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();

            let mut stmt = conn
                .prepare(
                    "SELECT w.stage_set_id, w.snapshot_id FROM writes w
                     JOIN volumes v ON v.id = w.volume_id
                     WHERE v.label = ?1",
                )
                .unwrap();
            let carried: Vec<(i64, i64)> = stmt
                .query_map(params![source_label], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                !carried.is_empty(),
                "fixture: volume {source_label} has no completed writes to copy"
            );
            for (stage_set_id, snapshot_id) in carried {
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![stage_set_id, snapshot_id, vol_id],
                )
                .unwrap();
            }
        }

        /// The severity case: a `sealed` volume 10% utilized must produce a
        /// real `compaction_candidate` finding. Asserted on the finding
        /// itself, not on an exit code — an exit code of 1 could come from
        /// any other warning.
        #[test]
        fn compaction_check_fires_for_a_sealed_volume_under_threshold() {
            let (conn, unit_id) = setup();
            seed_written_volume(&conn, unit_id, "SEAL01", "sealed", 1000, 100, 900);

            let findings = compaction_findings(&conn, 0.50).unwrap();
            assert_eq!(
                findings.len(),
                1,
                "a sealed volume at 10% utilization must be flagged"
            );
            assert_eq!(findings[0].unit, "volume:SEAL01");
            assert_eq!(findings[0].check, "compaction_candidate");
        }

        /// Issue #353: a freshly written volume whose archive data is small
        /// next to its fixed metadata (ID thunk, guide, RESTORE.sh, front
        /// index, envelopes, seal marker — all counted in
        /// `volumes.bytes_written`) used to read as "utilization 10%" and
        /// was told to `compact-read`, which reclaims nothing. With no
        /// reclaimable/purged slices on it there is nothing to compact.
        #[test]
        fn compaction_check_never_flags_a_fresh_volume_with_no_dead_slices() {
            let (conn, unit_id) = setup();
            // 1000 bytes written, of which only 100 are slice data, all live.
            seed_written_volume(&conn, unit_id, "FRESH1", "sealed", 1000, 100, 0);

            let findings = compaction_findings(&conn, 0.50).unwrap();
            assert!(
                findings.is_empty(),
                "a volume with no reclaimable data is never a compaction candidate: {findings:?}"
            );
        }

        /// Issue #353: the percentage is live archive data over all archive
        /// data written to the volume — fixed metadata excluded — and the
        /// message says so, rather than a bare "utilization N%".
        #[test]
        fn compaction_message_says_what_the_percentage_measures() {
            let (conn, unit_id) = setup();
            // bytes_written (5000) is deliberately NOT live + dead (1000):
            // the percentage must come from the slice data alone.
            seed_written_volume(&conn, unit_id, "SEAL09", "sealed", 5000, 300, 700);

            let findings = compaction_findings(&conn, 0.50).unwrap();
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert_eq!(
                findings[0].message,
                "live data is 30% of the archive data on this volume \
                 (300 B live, 700 B in reclaimable/purged snapshots), \
                 below the 50% compaction threshold"
            );
        }

        // --- policy_unresolvable action text (issue #114) -----------------

        /// Issue #114: the action must name the layer that actually broke.
        /// A dangling `archive_set_id` is a CATALOG fault — telling the
        /// operator to edit the unit's dotfile sends them to a file that is
        /// not the problem, and they can edit it all day without fixing
        /// anything.
        #[test]
        fn unresolvable_via_archive_set_points_at_the_archive_set_not_the_dotfile() {
            let (conn, unit_id) = setup();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "UPDATE units SET archive_set_id = 9999 WHERE id = ?1",
                params![unit_id],
            )
            .unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

            let (violations, _warnings) =
                collect_findings(&conn, &Config::default(), None).unwrap();
            let f = violations
                .iter()
                .find(|f| f.check == "policy_unresolvable")
                .expect("a dangling archive_set_id must be reported");
            assert!(
                f.action.contains("archive-set"),
                "the action must send the operator to the archive set; got: {}",
                f.action
            );
            assert!(
                !f.action.contains(".tapectl-unit.toml"),
                "the action must NOT blame the dotfile for a catalog fault; got: {}",
                f.action
            );
        }

        /// A bad `[defaults]` value affects every unit, so the action must
        /// say so rather than pointing at one unit's dotfile.
        #[test]
        fn unresolvable_via_defaults_points_at_config_toml() {
            let (conn, _unit_id) = setup();
            let mut config = Config::default();
            config.defaults.slice_size = "not-a-size".into();

            let (violations, _warnings) = collect_findings(&conn, &config, None).unwrap();
            let f = violations
                .iter()
                .find(|f| f.check == "policy_unresolvable")
                .expect("an unparseable defaults.slice_size must be reported");
            assert!(f.action.contains("config.toml"), "got: {}", f.action);
            assert!(
                !f.action.contains(".tapectl-unit.toml"),
                "got: {}",
                f.action
            );
        }

        /// And the dotfile case still points at the dotfile — otherwise the
        /// two tests above could pass by never mentioning it at all.
        #[test]
        fn unresolvable_via_dotfile_still_points_at_the_dotfile() {
            let (conn, unit_id) = setup();
            let tmp = tempfile::TempDir::new().unwrap();
            std::fs::write(
                tmp.path().join(".tapectl-unit.toml"),
                "[policy\nnot valid toml = = =\n",
            )
            .unwrap();
            conn.execute(
                "UPDATE units SET current_path = ?1 WHERE id = ?2",
                params![tmp.path().to_str().unwrap(), unit_id],
            )
            .unwrap();

            let (violations, _warnings) =
                collect_findings(&conn, &Config::default(), None).unwrap();
            let f = violations
                .iter()
                .find(|f| f.check == "policy_unresolvable")
                .expect("a malformed dotfile must be reported");
            assert!(f.action.contains(".tapectl-unit.toml"), "got: {}", f.action);
        }

        // --- Heir Kit staleness (ADR-0009 / issue #69) -------------------

        /// A fresh install must say NOTHING about heir kits. An advisory
        /// check that nags before there is anything to protect is a check
        /// that gets tuned out — and then misses the case that matters.
        #[test]
        fn escrow_kit_check_is_silent_with_no_sealed_volumes() {
            let (conn, _unit_id) = setup();
            assert!(
                escrow_kit_findings(&conn).unwrap().is_empty(),
                "no sealed volumes means nothing to escrow yet"
            );
        }

        /// Sealed tapes with no kit at all: nothing off-site can decrypt
        /// them. This is the strongest form of the finding.
        #[test]
        fn escrow_kit_check_fires_when_tapes_exist_but_no_kit_was_ever_made() {
            let (conn, unit_id) = setup();
            seed_written_volume(&conn, unit_id, "SEALK1", "sealed", 1000, 900, 100);

            let findings = escrow_kit_findings(&conn).unwrap();
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].check, "escrow_kit_missing");
            assert!(findings[0].action.contains("key escrow-kit"));
        }

        /// A kit generated AFTER the tapes were sealed covers them, so the
        /// check must fall silent. Without this the check would fire
        /// forever once any volume existed, which is the same as not
        /// having it.
        #[test]
        fn escrow_kit_check_is_silent_when_the_kit_is_newer_than_the_tapes() {
            let (conn, unit_id) = setup();
            seed_written_volume(&conn, unit_id, "SEALK2", "sealed", 1000, 900, 100);
            // Stamp the completion two days before the kit.
            conn.execute(
                "UPDATE writes SET completed_at = datetime('now', '-2 day')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (entity_type, entity_id, action, timestamp)
                 VALUES ('system', 0, 'escrow_kit_generated', datetime('now', '+1 day'))",
                [],
            )
            .unwrap();

            assert!(
                escrow_kit_findings(&conn).unwrap().is_empty(),
                "a kit newer than every sealed volume is not stale"
            );
        }

        /// A tape sealed after the kit was generated makes the kit stale —
        /// but only its CATALOG (issue #351). The escrow secret is a
        /// recipient of every tape ever written, so it still opens the new
        /// one; what the kit lacks is `catalog.db.age`'s record of it. The
        /// message must say exactly that, never that the kit "misses" the
        /// new tapes: an heir told the secret cannot open a tape may not try.
        #[test]
        fn escrow_kit_check_fires_when_a_tape_was_sealed_after_the_kit() {
            let (conn, unit_id) = setup();
            conn.execute(
                "INSERT INTO events (entity_type, entity_id, action, timestamp)
                 VALUES ('system', 0, 'escrow_kit_generated', datetime('now', '-1 day'))",
                [],
            )
            .unwrap();
            seed_written_volume(&conn, unit_id, "SEALK3", "sealed", 1000, 900, 100);
            conn.execute("UPDATE writes SET completed_at = datetime('now')", [])
                .unwrap();

            let findings = escrow_kit_findings(&conn).unwrap();
            assert_eq!(findings.len(), 1, "a tape sealed after the kit is stale");
            assert_eq!(findings[0].check, "escrow_kit_stale");
            let message = &findings[0].message;
            let kit_date: String = conn
                .query_row(
                    "SELECT MAX(timestamp) FROM events WHERE action = 'escrow_kit_generated'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let kit_date = crate::render::table_time(&kit_date);
            assert!(kit_date.ends_with(" UTC"), "{kit_date}");
            assert_eq!(
                *message,
                format!(
                    "1 volume was sealed after the last heir kit ({kit_date}): the kit's \
                     escrow secret still opens it (it is a recipient of every tape), but the \
                     kit's encrypted catalog (catalog.db.age) does not list it — regenerate \
                     the kit, or rebuild the catalog from that tape with `tapectl catalog \
                     rebuild --from-volume`"
                )
            );
            assert!(
                !message.contains("misses"),
                "the secret opens every tape; only the catalog is stale: {message}"
            );
            assert_eq!(findings[0].action, "tapectl key escrow-kit <DIR>");
        }

        // --- Heir Kit staleness: a tape that MOVED (issue #448 item 5) ----

        /// A sealed, cartridge-bound volume `label` at `home`, written two
        /// days ago, with an heir kit generated yesterday: the kit is current
        /// until something happens after it. Locations `home` and `offsite`.
        fn current_kit_with_a_bound_volume(conn: &Connection, unit_id: i64, label: &str) {
            conn.execute_batch(
                "INSERT OR IGNORE INTO locations (name) VALUES ('home'), ('offsite');",
            )
            .unwrap();
            seed_written_volume(conn, unit_id, label, "sealed", 1000, 900, 100);
            conn.execute(
                "UPDATE writes SET completed_at = datetime('now', '-2 day')
                  WHERE volume_id = (SELECT id FROM volumes WHERE label = ?1)",
                params![label],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES (?1, 'LTO-6', 2500000000000, 'in_use')",
                params![format!("BC-{label}")],
            )
            .unwrap();
            let cart = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id)
                 VALUES (?1, (SELECT id FROM volumes WHERE label = ?2))",
                params![cart, label],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (entity_type, entity_id, action, timestamp)
                 VALUES ('system', 0, 'escrow_kit_generated', datetime('now', '-1 day'))",
                [],
            )
            .unwrap();
        }

        /// Control for everything below: the same fixture with no move is
        /// not stale, so a finding that follows a move is the move's.
        #[test]
        fn escrow_kit_check_is_silent_when_nothing_moved_since_the_kit() {
            let (conn, unit_id) = setup();
            current_kit_with_a_bound_volume(&conn, unit_id, "MOVE1");
            assert!(escrow_kit_findings(&conn).unwrap().is_empty());
        }

        /// `volume move` after the kit: the sheet's places and catalog.db.age's
        /// locations are wrong, and the check says so. The move is made by the
        /// real mover, so the event the check reads is the one the mover
        /// writes (a cartridge event and a volume event, one volume).
        #[test]
        fn escrow_kit_check_fires_when_a_volume_moved_after_the_kit() {
            let (conn, unit_id) = setup();
            current_kit_with_a_bound_volume(&conn, unit_id, "MOVE2");
            crate::cli::location::move_volume(&conn, "MOVE2", "offsite", false).unwrap();

            let findings = escrow_kit_findings(&conn).unwrap();
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert_eq!(findings[0].check, "escrow_kit_stale");
            assert!(
                findings[0]
                    .message
                    .starts_with("1 volume was moved to another place after the last heir kit"),
                "one volume moved, counted once for its volume and cartridge events: {}",
                findings[0].message
            );
            assert!(findings[0].message.contains("\"Tapes are at\" box"));
            assert!(
                !findings[0].message.contains("were sealed after"),
                "nothing was sealed after the kit: {}",
                findings[0].message
            );
            assert_eq!(findings[0].action, "tapectl key escrow-kit <DIR>");
        }

        /// `cartridge move` writes a cartridge event; the check attributes it
        /// to the sealed volumes on that cartridge.
        #[test]
        fn escrow_kit_check_fires_when_a_cartridge_moved_after_the_kit() {
            let (conn, unit_id) = setup();
            current_kit_with_a_bound_volume(&conn, unit_id, "MOVE3");
            crate::cli::location::move_cartridge(&conn, "BC-MOVE3", "offsite", false).unwrap();
            let findings = escrow_kit_findings(&conn).unwrap();
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert!(findings[0].message.starts_with("1 volume was moved"));

            // And on its own: a cartridge event with no volume event beside it.
            conn.execute("DELETE FROM events WHERE entity_type = 'volume'", [])
                .unwrap();
            assert_eq!(
                escrow_kit_findings(&conn).unwrap().len(),
                1,
                "the cartridge's own event is enough"
            );
        }

        /// A move BEFORE the kit is on the sheet already.
        #[test]
        fn escrow_kit_check_ignores_a_move_older_than_the_kit() {
            let (conn, unit_id) = setup();
            current_kit_with_a_bound_volume(&conn, unit_id, "MOVE4");
            crate::cli::location::move_volume(&conn, "MOVE4", "offsite", false).unwrap();
            conn.execute(
                "UPDATE events SET timestamp = datetime('now', '-3 day') WHERE action = 'moved'",
                [],
            )
            .unwrap();
            assert!(escrow_kit_findings(&conn).unwrap().is_empty());
            // A kit generated later still covers it.
            conn.execute(
                "UPDATE events SET timestamp = datetime('now')  WHERE action = 'moved'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE events SET timestamp = datetime('now', '+1 day')
                  WHERE action = 'escrow_kit_generated'",
                [],
            )
            .unwrap();
            assert!(escrow_kit_findings(&conn).unwrap().is_empty());
        }

        /// A volume that no longer counts as a copy is not on the sheet, so
        /// moving it makes nothing stale.
        #[test]
        fn escrow_kit_check_ignores_a_move_of_a_retired_volume() {
            let (conn, unit_id) = setup();
            current_kit_with_a_bound_volume(&conn, unit_id, "KEPT");
            current_kit_with_a_bound_volume(&conn, unit_id, "GONE");
            conn.execute(
                "UPDATE volumes SET status = 'retired' WHERE label = 'GONE'",
                [],
            )
            .unwrap();
            crate::cli::location::move_volume(&conn, "GONE", "offsite", false).unwrap();
            assert!(escrow_kit_findings(&conn).unwrap().is_empty());
        }

        /// Sealed AND moved after the kit: one finding, both reasons, the
        /// sealed-after text byte-for-byte what it is without a move.
        #[test]
        fn escrow_kit_check_names_both_a_new_tape_and_a_moved_one() {
            let (conn, unit_id) = setup();
            current_kit_with_a_bound_volume(&conn, unit_id, "OLD");
            crate::cli::location::move_volume(&conn, "OLD", "offsite", false).unwrap();
            seed_written_volume(&conn, unit_id, "NEWER", "sealed", 1000, 900, 100);
            conn.execute(
                "UPDATE writes SET completed_at = datetime('now')
                  WHERE volume_id = (SELECT id FROM volumes WHERE label = 'NEWER')",
                [],
            )
            .unwrap();

            let findings = escrow_kit_findings(&conn).unwrap();
            assert_eq!(findings.len(), 1, "one check, one finding: {findings:?}");
            let message = &findings[0].message;
            assert!(message.starts_with("1 volume was sealed after the last heir kit"));
            assert!(
                message.contains("; and 1 volume was moved to another place"),
                "{message}"
            );
        }

        /// A sealed volume above the threshold must NOT be flagged — proves
        /// the test above is measuring utilization, not merely presence.
        #[test]
        fn compaction_check_ignores_a_sealed_volume_above_threshold() {
            let (conn, unit_id) = setup();
            seed_written_volume(&conn, unit_id, "SEAL02", "sealed", 1000, 900, 100);

            assert!(compaction_findings(&conn, 0.50).unwrap().is_empty());
        }

        /// A retired volume is not a compaction target.
        #[test]
        fn compaction_check_ignores_a_retired_volume() {
            let (conn, unit_id) = setup();
            seed_written_volume(&conn, unit_id, "RET01", "retired", 1000, 100, 900);

            assert!(compaction_findings(&conn, 0.50).unwrap().is_empty());
        }

        /// End-to-end through `run`: the finding must actually reach the
        /// warning list, so the audit cannot report clean while sealed
        /// volumes sit at 10% utilization.
        ///
        /// The fixture is built so that a compaction warning is the ONLY
        /// finding `run` can produce, which is what makes `exit_code == 1`
        /// proof of propagation rather than a coincidence:
        ///   - TWO sealed volumes, so `copy_count` (2) meets the default
        ///     `min_copies` (2) and raises no violation. With one volume
        ///     this test passed off the copy_count violation alone and
        ///     would have survived deleting the `warnings.extend(...)`
        ///     call from `run` entirely.
        ///   - `required_locations` is empty and `verify_interval_days` is
        ///     `None` by default (`policy::resolve`), so neither
        ///     `location_presence` nor `verify_age` can fire.
        ///   - each volume has a `current` snapshot, so `no_archive` is out.
        #[test]
        fn run_surfaces_the_compaction_warning_for_a_sealed_volume() {
            let (conn, unit_id) = setup();
            seed_written_volume(&conn, unit_id, "SEAL03", "sealed", 1000, 100, 900);
            // A real second copy, not a second version — see the guard below.
            seed_second_copy_of(&conn, "SEAL03", "SEAL04", "sealed", 1000);

            let config = Config::default();
            assert_eq!(
                copy_count_for_unit(&conn, unit_id).unwrap(),
                2,
                "fixture guard: copy_count must clear min_copies so no violation masks \
                 the result. Two calls to seed_written_volume would NOT do this — that \
                 mints a version each, giving one copy per version (issue #153) — so the \
                 second volume must carry the same stage sets as the first"
            );

            let exit_code = run(&conn, &config, NO_KEYS.as_ref(), None, false, false).unwrap();
            assert_eq!(
                exit_code, 1,
                "exactly one warning class is reachable here — the compaction check — \
                 so exit 1 means the finding really reached the warning list, and \
                 exit 0 means audit passed silently on two under-utilized sealed tapes"
            );
        }
    }

    /// Issue #56 / design §2.20: the two previously-missing checks —
    /// encryption compliance (violation) and dirty status (warning).
    mod encryption_and_dirty_checks {
        use super::*;
        use tempfile::TempDir;

        /// tenant + one active unit (no `current_path`, matching
        /// `setup_unit_with_two_volumes`) + one `current` snapshot + one
        /// `stage_sets` row with the given `encrypted` flag, written
        /// (`writes.status = 'completed'`) to one volume of the given
        /// status. Returns `(conn, unit_id)`.
        fn setup_unit_with_stage_set(
            name: &str,
            encrypted: i64,
            volume_status: &str,
        ) -> (Connection, i64) {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
                params![format!("uuid-{name}"), name, tid],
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
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted)
                 VALUES (?1, 'staged', 524288, ?2)",
                params![snap_id, encrypted],
            )
            .unwrap();
            let stage_set_id = conn.last_insert_rowid();

            conn.execute(
                &format!(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                     VALUES ('{name}-VOL', 'lto', 'lto0', 'LTO-6', 2500000000000, '{volume_status}')"
                ),
                [],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, vol_id],
            )
            .unwrap();

            (conn, unit_id)
        }

        /// A `Config` with `defaults.min_copies` zeroed out, so the
        /// `copy_count` check (min_copies default 2) never fires in these
        /// fixtures, which intentionally have 0 or 1 eligible (`sealed`)
        /// copies. Without this, `copy_count`'s violation/warning noise
        /// would make an exit-code-only assertion pass for the wrong
        /// reason — exactly the trap the doc comments below call out.
        fn config_without_min_copies() -> Config {
            let mut config = Config::default();
            config.defaults.min_copies = 0;
            config
        }

        /// A `current`-snapshot stage_set with `encrypted = 0` on a
        /// `sealed` (in-service) volume, with policy demanding encryption
        /// (the `Config` default), must be a VIOLATION — plaintext really
        /// is sitting on tape. Asserted on the specific `check` name, not
        /// just the exit code: confirmed this fails without the change by
        /// running it against the pre-change `run` (no `encryption` check
        /// at all) — `violations` was empty and `exit_code` was 0, since
        /// `config_without_min_copies` also neutralizes `copy_count`.
        #[test]
        fn encryption_check_fires_for_unencrypted_stage_set_on_in_service_volume() {
            let (conn, _unit_id) = setup_unit_with_stage_set("audit-plain", 0, "sealed");
            let config = config_without_min_copies();
            let (violations, _warnings) =
                collect_findings(&conn, &config, Some("audit-plain")).unwrap();
            assert_eq!(violations.len(), 1);
            assert_eq!(violations[0].check, "encryption");
            assert_eq!(violations[0].unit, "audit-plain");
        }

        /// Issue #73 / ADR-0006: a unit whose resolved `warehouse_copies`
        /// exceeds its recorded deposit count is a VIOLATION naming the
        /// `warehouse_copies` check. Its action must be a command that
        /// exists -- `volume deposit add`, NOT an upload: tapectl never
        /// moves the bytes.
        #[test]
        fn warehouse_copies_shortfall_is_a_violation() {
            let (conn, unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            conn.execute(
                "INSERT INTO archive_sets (name, warehouse_copies) VALUES ('core', 2)",
                [],
            )
            .unwrap();
            let as_id = conn.last_insert_rowid();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1 WHERE id = ?2",
                params![as_id, unit_id],
            )
            .unwrap();
            let mut config = Config::default();
            config.defaults.min_copies = 0;

            let (violations, _warnings) = collect_findings(&conn, &config, Some("photos")).unwrap();
            let f = violations
                .iter()
                .find(|f| f.check == "warehouse_copies")
                .unwrap_or_else(|| panic!("expected a warehouse_copies finding: {violations:?}"));
            assert!(
                f.message.contains("has 1 warehouse deposit, needs 2"),
                "{}",
                f.message
            );
            assert!(
                f.action.contains("tapectl volume deposit add"),
                "the fix must be a command that exists: {}",
                f.action
            );
            assert!(
                f.action.contains("external procedure"),
                "the action must say the operator moves the bytes, not tapectl                  (issue #72 rescope): {}",
                f.action
            );
        }

        /// The check is silent for the default (0) -- an all-tape fleet
        /// must never see a warehouse finding it did not ask for.
        #[test]
        fn warehouse_copies_check_is_silent_when_the_knob_is_unset() {
            let (conn, _unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            let mut config = Config::default();
            config.defaults.min_copies = 0;
            assert_eq!(config.defaults.warehouse_copies, 0);
            let (violations, warnings) = collect_findings(&conn, &config, Some("photos")).unwrap();
            assert!(
                !violations
                    .iter()
                    .chain(warnings.iter())
                    .any(|f| f.check == "warehouse_copies"),
                "{violations:?} {warnings:?}"
            );
        }

        /// Issue #59 / Change 4: a unit whose `.tapectl-unit.toml`
        /// `[policy] slice_size` is unparseable must NOT abort the whole
        /// audit run (`audit` is advisory, never blocking) and must NOT be
        /// reported clean (its policy-dependent checks literally could not
        /// run). It must instead surface as a VIOLATION naming the unit and
        /// stating its policy checks were skipped, and `run()`'s exit code
        /// must be 2.
        #[test]
        fn unresolvable_policy_is_a_violation_not_a_silent_skip_or_abort() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();

            let dir = root.path().join("bad_policy_unit");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(".tapectl-unit.toml"),
                "[policy]\nslice_size = \"2500GG\"\n",
            )
            .unwrap();

            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-bad-policy', 'bad_policy_unit', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();

            let config = Config::default();

            // (a) + (b): a named finding, classified as a violation (not
            // clean, not a warning).
            let (violations, warnings) =
                collect_findings(&conn, &config, Some("bad_policy_unit")).unwrap();
            assert_eq!(
                warnings.len(),
                0,
                "an unresolvable policy must not be downgraded to a warning"
            );
            assert_eq!(
                violations.len(),
                1,
                "an unresolvable policy must be reported, not silently skipped"
            );
            assert_eq!(violations[0].unit, "bad_policy_unit");
            assert!(
                violations[0]
                    .message
                    .contains("no per-unit check ran for this unit"),
                "finding must state that no per-unit check ran: {}",
                violations[0].message
            );

            // (c): run()'s exit code must be 2 (violation), not 0 (clean)
            // or an early Err from resolve() aborting the whole audit.
            let exit_code = run(
                &conn,
                &config,
                NO_KEYS.as_ref(),
                Some("bad_policy_unit"),
                false,
                false,
            )
            .unwrap();
            assert_eq!(exit_code, 2);
        }

        /// Issue #263, one layer under #211's dotfile validation:
        /// `policy::resolve` only ever looks at the dotfile's `[policy]`
        /// sub-table (plus, since #263, the SET of top-level table names)
        /// — it never looks inside `[unit]` or `[excludes]`. So a dotfile
        /// with no `[policy]` table at all, but an unparseable `[excludes]`
        /// section (`pattern` singular — the real key is `patterns`),
        /// resolves policy just fine. `stage_create` would still refuse
        /// this unit outright (`dotfile_patterns` propagates the same
        /// parse failure), but `audit`'s dirty scan
        /// (`report::dirty_rows` -> `fingerprint::classify` ->
        /// `exclude::effective_compiled` -> the same `dotfile_patterns`)
        /// is the only other place that ever reads this section — and it
        /// must name this unit, not read it as clean because the policy
        /// layer alone was satisfied.
        #[test]
        fn dirty_scan_unresolvable_is_a_violation_even_when_policy_resolves_fine() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();

            let dir = root.path().join("excludes_typo_unit");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(".tapectl-unit.toml"),
                "[unit]\nuuid = \"u-1\"\nname = \"excludes_typo_unit\"\n\
                 created = \"2026-01-01T00:00:00Z\"\ntenant = \"t\"\n\n\
                 [excludes]\npattern = [\"*.env\"]\n",
            )
            .unwrap();

            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-1', 'excludes_typo_unit', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();

            // A real, encrypted, in-service copy — same shape
            // `setup_unit_with_stage_set` builds — so `no_archive`
            // (never archived), `encryption` (plaintext on tape), and
            // `copy_count` (via `config_without_min_copies` below) all
            // stay silent, and the ONLY finding left is the one this test
            // is actually about.
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', 'current', ?2)",
                params![unit_id, dir.to_string_lossy().to_string()],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted)
                 VALUES (?1, 'staged', 524288, 1)",
                params![snap_id],
            )
            .unwrap();
            let stage_set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('TYPO-VOL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, vol_id],
            )
            .unwrap();

            let config = config_without_min_copies();

            let (violations, warnings) =
                collect_findings(&conn, &config, Some("excludes_typo_unit")).unwrap();

            // The unit has a copy and no full readback, so `verify_age` (365
            // days by default, ADR-0012 item 75) has its own say; the dirty
            // scan must not be among the warnings.
            assert!(
                warnings.iter().all(|w| w.check == "verify_age"),
                "an unreadable dirty scan must not be downgraded to a warning, and \
                 nothing but the 365-day verify_age may be left: {warnings:?}"
            );
            assert_eq!(
                violations.len(),
                1,
                "policy::resolve succeeds for this dotfile (it has no [policy] table at \
                 all), so the [excludes] typo must be caught by the dirty-scan check \
                 instead of the whole unit silently reading as clean: {violations:?}"
            );
            assert_eq!(violations[0].unit, "excludes_typo_unit");
            assert_eq!(violations[0].check, "dirty");

            let exit_code = run(
                &conn,
                &config,
                NO_KEYS.as_ref(),
                Some("excludes_typo_unit"),
                false,
                false,
            )
            .unwrap();
            assert_eq!(exit_code, 2);
        }

        /// Same fixture, but `encrypted = 1`: must NOT fire.
        #[test]
        fn encryption_check_does_not_fire_when_encrypted() {
            let (conn, unit_id) = setup_unit_with_stage_set("audit-enc", 1, "sealed");
            let count: i64 = {
                let sql = format!(
                    "SELECT COUNT(*)
                     FROM writes w
                     JOIN stage_sets ss ON ss.id = w.stage_set_id
                     JOIN snapshots s ON s.id = ss.snapshot_id
                     JOIN volumes v ON v.id = w.volume_id
                     WHERE s.unit_id = ?1 AND s.status = 'current' AND w.status = 'completed'
                       AND ss.encrypted = 0 AND {}",
                    policy::coverage::in_service("v")
                );
                conn.query_row(&sql, params![unit_id], |row| row.get(0))
                    .unwrap()
            };
            assert_eq!(count, 0, "an encrypted stage set must not count");
        }

        /// Same unencrypted stage_set, but the volume is `retired` — not
        /// `in_service` — so the check must NOT fire, proving the
        /// coverage predicate is actually applied rather than the check
        /// firing on any unencrypted stage_set regardless of where it
        /// lives.
        #[test]
        fn encryption_check_ignores_a_not_in_service_volume() {
            let (conn, _unit_id) = setup_unit_with_stage_set("audit-retired", 0, "retired");
            let config = config_without_min_copies();
            let (violations, _warnings) =
                collect_findings(&conn, &config, Some("audit-retired")).unwrap();
            assert!(
                violations.iter().all(|f| f.check != "encryption"),
                "an unencrypted stage set on a retired (not in-service) volume is not a live finding"
            );
        }

        /// A unit whose on-disk directory drifted from its recorded
        /// fingerprint since its last snapshot must produce a `dirty`
        /// WARNING (exit 1), mirroring `report.rs`'s dirty tests
        /// (`report::tests::setup_two_units`).
        #[test]
        fn dirty_check_fires_for_a_unit_that_drifted_since_its_snapshot() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();

            let dir = root.path().join("dirty_unit");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();

            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-dirty', 'dirty_unit', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();

            crate::staging::snapshot_create(&conn, "dirty_unit", &Config::default()).unwrap();
            // Mark the snapshot 'current' (snapshot_create alone leaves it
            // 'created') so `no_archive` doesn't also fire here — this test
            // isolates the `dirty` check specifically.
            conn.execute(
                "UPDATE snapshots SET status = 'current' WHERE unit_id = \
                 (SELECT id FROM units WHERE name = 'dirty_unit')",
                [],
            )
            .unwrap();
            std::fs::write(dir.join("g.txt"), b"new file").unwrap();

            let config = config_without_min_copies();
            let (violations, warnings) =
                collect_findings(&conn, &config, Some("dirty_unit")).unwrap();
            assert!(violations.is_empty());
            assert_eq!(warnings.len(), 1, "exactly one warning (dirty) is expected");
            assert_eq!(warnings[0].check, "dirty");
            assert_eq!(warnings[0].unit, "dirty_unit");
            // Issue #352: every other write remedy initialises a volume
            // first; a sealed volume never takes a second write (ADR-0003),
            // so `volume write` without `volume init` fails as pasted.
            assert_eq!(
                warnings[0].action,
                "tapectl snapshot create dirty_unit && tapectl stage create dirty_unit && \
                 tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>"
            );
        }

        /// #529: v1 `current`, v2 `created` (a `stage create` that failed or
        /// never ran), the source equal to v2. `audit` warned of nothing.
        /// Now it is a `dirty` warning naming v2, whose remedy runs; a unit
        /// with no `current` version stays `no_archive`'s alone.
        #[test]
        fn dirty_check_warns_of_a_newest_snapshot_never_staged() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            let dir = root.path().join("moved_on");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-m', 'moved_on', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();
            let config = config_without_min_copies();
            crate::staging::snapshot_create(&conn, "moved_on", &config).unwrap();

            // Only a `created` v1: `no_archive` alone, no second report.
            let (_, warnings) = collect_findings(&conn, &config, Some("moved_on")).unwrap();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert_eq!(warnings[0].check, "no_archive");

            conn.execute("UPDATE snapshots SET status = 'current'", [])
                .unwrap();
            std::fs::write(dir.join("f.txt"), b"hello, a longer edit").unwrap();
            crate::staging::snapshot_create(&conn, "moved_on", &config).unwrap();
            let (violations, warnings) =
                collect_findings(&conn, &config, Some("moved_on")).unwrap();
            assert!(violations.is_empty(), "{violations:?}");
            let w: Vec<_> = warnings.iter().filter(|w| w.check == "dirty").collect();
            assert_eq!(w.len(), 1, "{warnings:?}");
            assert!(w[0].message.contains("v2") && w[0].message.contains("never staged"));
            assert!(
                w[0].action.starts_with("tapectl stage create moved_on && "),
                "{}",
                w[0].action
            );
        }

        /// Review 15 Q5 (B7-1): v1 `current`, v2 `staged` and its staging
        /// released unwritten (`stage clean --force`), the source equal to
        /// v2. The dirty scan calls it clean and audit said nothing; now a
        /// `released_unwritten` warning names v2 with a re-stage that runs.
        #[test]
        fn a_newest_version_released_unwritten_is_named() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            let dir = root.path().join("released");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-r', 'released', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();
            let config = config_without_min_copies();
            crate::staging::snapshot_create(&conn, "released", &config).unwrap();
            conn.execute("UPDATE snapshots SET status = 'current'", [])
                .unwrap();
            std::fs::write(dir.join("f.txt"), b"hello, a longer edit").unwrap();
            crate::staging::snapshot_create(&conn, "released", &config).unwrap();
            conn.execute(
                "UPDATE snapshots SET status = 'staged' WHERE version = 2",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 SELECT id, 'staged', 524288 FROM snapshots WHERE version = 2",
                [],
            )
            .unwrap();
            let released = |conn: &Connection| -> Vec<AuditFinding> {
                collect_findings(conn, &config, Some("released"))
                    .unwrap()
                    .1
                    .into_iter()
                    .filter(|w| w.check == "released_unwritten")
                    .collect()
            };
            // Control: a live set waits for a write; nothing to say here.
            assert!(released(&conn).is_empty());

            conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
                .unwrap();
            let w = released(&conn);
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].message.contains("v2"), "{}", w[0].message);
            assert!(
                w[0].action
                    .starts_with("tapectl stage create released --version 2 && "),
                "{}",
                w[0].action
            );
            assert_eq!(
                run(
                    &conn,
                    &config,
                    NO_KEYS.as_ref(),
                    Some("released"),
                    false,
                    false
                )
                .unwrap(),
                1
            );
        }

        /// Review 15 Q5 (B7-3): a source folder that is gone. An `active`
        /// unit whose folder vanished (the dirty scan calls it clean) and a
        /// `missing` one are each named; a `tape_only` one is not.
        #[test]
        fn a_vanished_source_folder_is_named() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            let dir = root.path().join("gone");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-g', 'gone', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();
            let config = config_without_min_copies();
            crate::staging::snapshot_create(&conn, "gone", &config).unwrap();
            // On a tape in service: `mark-tape-only` is a way out only then.
            conn.execute_batch(
                "UPDATE snapshots SET status = 'current';
                 INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 SELECT id, 'cleaned', 524288 FROM snapshots;
                 INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES ('L1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
                 INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT ss.id, ss.snapshot_id, v.id, 'completed' FROM stage_sets ss, volumes v;",
            )
            .unwrap();
            let missing = |conn: &Connection| -> Vec<AuditFinding> {
                collect_findings(conn, &config, Some("gone"))
                    .unwrap()
                    .1
                    .into_iter()
                    .filter(|w| w.check == "source_missing")
                    .collect()
            };
            assert!(missing(&conn).is_empty(), "control: the folder is there");

            std::fs::remove_dir_all(&dir).unwrap();
            let w = missing(&conn);
            assert_eq!(w.len(), 1, "an active unit's vanished folder: {w:?}");
            assert!(
                w[0].action.contains("unit mark-tape-only gone"),
                "{}",
                w[0].action
            );

            conn.execute("UPDATE units SET status = 'missing'", [])
                .unwrap();
            assert_eq!(missing(&conn).len(), 1, "a missing unit");

            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            assert!(missing(&conn).is_empty(), "a tape-only unit has no source");
        }

        /// A never-archived (`PendingReason::New`) unit must NOT trigger
        /// the dirty check — that would double-report the same condition
        /// `no_archive` already reports. Confirmed this fails without the
        /// `state == "dirty"` guard: `dirty_rows` classifies a brand new
        /// unit as `state == "new"`, and a naive `!= "clean"` check (which
        /// is what an implementation without the guard would plausibly
        /// write) would fire here, producing a SECOND (dirty) warning
        /// alongside `no_archive`, which the exact-count assertion below
        /// would catch.
        #[test]
        fn dirty_check_does_not_fire_for_a_never_archived_unit() {
            let root = TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();

            let dir = root.path().join("new_unit");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();

            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-new', 'new_unit', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
            )
            .unwrap();

            let config = config_without_min_copies();
            let (violations, warnings) =
                collect_findings(&conn, &config, Some("new_unit")).unwrap();
            assert!(violations.is_empty());
            assert_eq!(
                warnings.len(),
                1,
                "exactly one warning (no_archive) is expected; a second (dirty) warning \
                 here would mean the New-exclusion guard is missing or wrong — confirmed \
                 by temporarily replacing the `row.state == \"dirty\"` guard with \
                 `row.state != \"clean\"` while developing this test, which made this \
                 assertion fail with warnings.len() == 2"
            );
            assert_eq!(warnings[0].check, "no_archive");
        }
    }

    /// Issue #209: a `'staged'` (never written) v1 whose stage set is
    /// STILL LIVE. `snapshot create` is a guaranteed no-op here and a bare
    /// `stage create` finds no `'created'` row — but nothing needs
    /// staging in the first place, so the corrected action skips straight
    /// to writing what is already there.
    #[test]
    fn no_archive_action_writes_directly_when_a_staged_version_is_still_live() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'gallery', ?1, 'mtime_size', 1, 'active')",
            params![tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'staged', '/src')",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap_id],
        )
        .unwrap();

        let unit = crate::db::queries::get_unit_by_name(&conn, "gallery")
            .unwrap()
            .unwrap();
        let action = first_copy_action(&conn, &unit, &Dest::ANYWHERE).unwrap();
        assert_eq!(
            action,
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>"
        );
    }

    /// The sibling case: the `'staged'` v1's stage set was force-cleaned
    /// (`stage clean --force`) before ever being written — the only way
    /// a `'staged'` snapshot can end up with no live stage set, since
    /// reaching `'current'` requires a completed write. A genuine
    /// re-stage is the only path left, and it names the version
    /// explicitly rather than relying on a bare `stage create` that would
    /// find nothing.
    #[test]
    fn no_archive_action_restages_when_a_staged_version_was_force_cleaned() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'gallery2', ?1, 'mtime_size', 1, 'active')",
            params![tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'staged', '/src')",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'cleaned', 524288)",
            params![snap_id],
        )
        .unwrap();

        let unit = crate::db::queries::get_unit_by_name(&conn, "gallery2")
            .unwrap()
            .unwrap();
        let action = first_copy_action(&conn, &unit, &Dest::ANYWHERE).unwrap();
        assert_eq!(
            action,
            "tapectl stage create gallery2 --version 1 && tapectl volume write <NEW-LABEL> \
             --init --full-confirm --move-to <location>"
        );
        assert_eq!(
            Unwritten::of(&conn, &unit).unwrap(),
            Some(Unwritten::StagingReleased { version: 1 })
        );
    }

    /// One `active` unit per name under one tenant, each with v1 `staged`
    /// and a live stage set, never written: what `stage create` leaves
    /// before the first `volume write` (the cli review's F4).
    fn staged_never_written(names: &[&str]) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        for name in names {
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
                params![name, tid],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', 'staged', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'staged', 524288)",
                params![snap_id],
            )
            .unwrap();
        }
        conn
    }

    /// ADR-0012 item 220 (the cli review's F4): a staged, never-written
    /// unit is reported ONCE, by `copy_count`, saying why — not again as
    /// `no_archive` — and its fix is the write, not the `snapshot create &&
    /// stage create` chain that failed at its second command. The message
    /// keeps its `has N copies` start, which the lifecycle suite's permute
    /// check reads.
    #[test]
    fn a_staged_never_written_unit_is_one_copy_count_whose_fix_is_the_write() {
        let conn = staged_never_written(&["photos/2020"]);
        let (violations, warnings) =
            collect_findings(&conn, &Config::default(), Some("photos/2020")).unwrap();
        assert!(
            warnings.iter().all(|w| w.check != "no_archive"),
            "never-written is reported once, by copy_count: {warnings:?}"
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        let v = &violations[0];
        assert_eq!(v.check, "copy_count");
        assert_eq!(
            v.message,
            "has 0 copies, needs 2: never written to tape (v1 staged, awaiting a write)"
        );
        assert_eq!(
            v.action,
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>"
        );
        assert!(!v.action.contains("stage create"), "{}", v.action);
    }

    /// The other half of the fold: a unit with no snapshot at all is
    /// `never archived`, and its fix starts from `snapshot create`.
    #[test]
    fn a_unit_with_no_snapshot_is_a_copy_count_worded_never_archived() {
        let conn = staged_never_written(&[]);
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u-n', 'fresh', 1, 'mtime_size', 1, 'active')",
            [],
        )
        .unwrap();
        let (violations, warnings) =
            collect_findings(&conn, &Config::default(), Some("fresh")).unwrap();
        assert!(
            warnings.iter().all(|w| w.check != "no_archive"),
            "{warnings:?}"
        );
        let v = &violations[0];
        assert_eq!(
            (v.check.as_str(), v.message.as_str()),
            ("copy_count", "has 0 copies, needs 2: never archived")
        );
        assert_eq!(
            v.action,
            "tapectl snapshot create fresh && tapectl stage create fresh && tapectl volume \
             write <NEW-LABEL> --init --full-confirm --move-to <location>"
        );
    }

    /// A unit that WAS written, whose copies are all gone (its volume
    /// erased or retired), still has a `current` snapshot: a plain copy
    /// shortfall, never worded as never written.
    #[test]
    fn a_unit_with_a_current_snapshot_and_no_copy_is_not_called_never_written() {
        let (conn, _unit_id) = setup_unit_with_one_stage_set("reels", "reels", "staged");
        conn.execute("UPDATE volumes SET status = 'erased'", [])
            .unwrap();
        let unit = crate::db::queries::get_unit_by_name(&conn, "reels")
            .unwrap()
            .unwrap();
        assert_eq!(Unwritten::of(&conn, &unit).unwrap(), None);
        let (violations, _) = collect_findings(&conn, &Config::default(), Some("reels")).unwrap();
        let v = violations
            .iter()
            .find(|v| v.check == "copy_count")
            .expect("copy_count");
        assert_eq!(v.message, "has 0 copies, needs 2");
    }

    /// Review 17 U3. Three never-archived units of one collection got three
    /// `snapshot create U && stage create U && volume write ...` fixes,
    /// where `status`, on the same catalog, gives the one command that does
    /// all three: the collection's run. The plan now gives that command, and
    /// in `status`'s own words; a unit under no collection keeps its chain.
    #[test]
    fn a_collections_unwritten_units_get_the_run_that_status_gives() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(root.path()).unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        let add = |name: &str, dir: std::path::PathBuf| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.bin"), b"first").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status,
                                    current_path)
                 VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active', ?3)",
                params![name, tid, dir.to_string_lossy()],
            )
            .unwrap();
        };
        for show in ["showA", "showB", "showC"] {
            add(&format!("media/{show}"), canonical.join(show));
        }
        add(
            "loose",
            std::fs::canonicalize(elsewhere.path())
                .unwrap()
                .join("loose"),
        );
        let mut config = Config::default();
        config.collections.push(crate::config::CollectionConfig {
            name: "media".into(),
            root: root.path().to_string_lossy().to_string(),
            tenant: "t".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: false,
            snapshot_command: None,
            release_command: None,
        });

        let (violations, warnings) = collect_findings(&conn, &config, None).unwrap();
        assert_eq!(
            violations
                .iter()
                .filter(|f| f.check == "copy_count" && f.message.ends_with("never archived"))
                .count(),
            4,
            "positive control: four never-archived units: {violations:?}"
        );
        let run = "tapectl collection run media --label <NEW-LABEL> --init --full-confirm \
                   --move-to <LOCATION>";
        let out = render(&violations, &warnings, 2, true, false, None);
        let fixes: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("fix: ") && l.contains(" --init "))
            .collect();
        assert_eq!(
            fixes,
            vec![
                "  fix: tapectl snapshot create loose && tapectl stage create loose && tapectl \
                 volume write <NEW-LABEL> --init --full-confirm --move-to <location> — for loose",
                format!("  fix: {run} — for 3 units: media/showA, media/showB, media/showC")
                    .as_str(),
            ],
            "{out}"
        );

        // `status`, on the same catalog and config, names the same command.
        let screen = crate::cli::status::gather(&conn, &config).unwrap();
        assert!(
            screen.next_commands().iter().any(|c| c == run),
            "status gives: {:?}",
            screen.next_commands()
        );
        // And it parses as printed.
        use clap::Parser;
        crate::cli::Cli::try_parse_from(run.split(' '))
            .unwrap_or_else(|e| panic!("{run:?} does not parse: {e}"));
    }

    /// A catalog with a collection `media` rooted at `root` and one active,
    /// never-archived unit `media/<show>` per show, its folder on disk.
    fn a_collection_of(root: &std::path::Path, shows: &[&str]) -> (Connection, Config) {
        let root = std::fs::canonicalize(root).unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 't', 0, 'active');
             INSERT INTO locations (name, kind) VALUES ('home', 'shelf'), ('offsite', 'shelf');",
        )
        .unwrap();
        for show in shows {
            let dir = root.join(show);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.bin"), b"first").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status,
                                    current_path)
                 VALUES (?1, ?1, 1, 'mtime_size', 1, 'active', ?2)",
                params![format!("media/{show}"), dir.to_string_lossy()],
            )
            .unwrap();
        }
        let mut config = Config::default();
        config.collections.push(crate::config::CollectionConfig {
            name: "media".into(),
            root: root.to_string_lossy().to_string(),
            tenant: "t".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: false,
            snapshot_command: None,
            release_command: None,
        });
        (conn, config)
    }

    /// `unit`'s policy asks one copy at each of `places` (an archive set's).
    fn ask_a_copy_at(conn: &Connection, unit: &str, places: &[&str]) {
        conn.execute(
            "INSERT INTO archive_sets (name, required_locations) VALUES (?1, ?2)",
            params![unit, serde_json::to_string(places).unwrap()],
        )
        .unwrap();
        conn.execute(
            "UPDATE units SET archive_set_id = ?1 WHERE name = ?2",
            params![conn.last_insert_rowid(), unit],
        )
        .unwrap();
    }

    /// The plan's fixes, without their `fix: `.
    fn plan(conn: &Connection, config: &Config) -> Vec<String> {
        let (violations, warnings) = collect_findings(conn, config, None).unwrap();
        render(&violations, &warnings, 2, true, false, None)
            .lines()
            .filter_map(|l| l.strip_prefix("  fix: ").map(str::to_string))
            .filter(|l| l.contains("media/"))
            .collect()
    }

    /// A collection's unit snapshotted, never written, then changed: the
    /// collection's run is the whole remedy (it snapshots, stages and writes
    /// what is there now). `dirty` gave its own `snapshot create && stage
    /// create && volume write` beside it, a second fix for one act, which
    /// followed after the first staged the superseded version.
    #[test]
    fn a_collections_changed_unwritten_unit_is_one_fix() {
        let root = tempfile::tempdir().unwrap();
        let (conn, config) = a_collection_of(root.path(), &["showA"]);
        crate::staging::snapshot_create(&conn, "media/showA", &config).unwrap();
        std::fs::write(root.path().join("showA/b.bin"), b"second").unwrap();
        let (_, warnings) = collect_findings(&conn, &config, None).unwrap();
        assert!(
            warnings.iter().any(|w| w.check == "dirty"),
            "positive control: the drift is found: {warnings:?}"
        );
        let run = "tapectl collection run media --label <NEW-LABEL> --init --full-confirm \
                   --move-to <LOCATION>";
        assert_eq!(
            plan(&conn, &config),
            vec![format!("{run} — for media/showA")]
        );

        // With no copy floor `no_archive` says it, and shares the fix too.
        let mut no_floor = config.clone();
        no_floor.defaults.min_copies = 0;
        assert_eq!(
            plan(&conn, &no_floor),
            vec![format!("{run} — for media/showA")]
        );

        // Where its policy names a place, all share the fix that says it.
        ask_a_copy_at(&conn, "media/showA", &["home"]);
        let fixes = plan(&conn, &config);
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        assert!(
            fixes[0].starts_with("tapectl collection run media ")
                && fixes[0].contains(" --move-to home"),
            "{fixes:?}"
        );

        // Staged, then changed: the write of what is staged does not carry
        // the change, so `dirty` keeps a fix of its own.
        conn.execute_batch(
            "UPDATE snapshots SET status = 'staged';
             INSERT INTO stage_sets (snapshot_id, status, slice_size)
             SELECT id, 'staged', 524288 FROM snapshots;",
        )
        .unwrap();
        let (_, warnings) = collect_findings(&conn, &config, None).unwrap();
        let dirty = warnings.iter().find(|w| w.check == "dirty").unwrap();
        assert!(
            dirty
                .action
                .starts_with("tapectl snapshot create media/showA && "),
            "{}",
            dirty.action
        );
    }

    /// A unit no tape holds whose folder is gone. The audit said "the copies
    /// on tape are all there is" of a unit with none, sent the operator to
    /// `unit mark-tape-only`, which refuses it (Tier 3), and to a `snapshot
    /// create`, or its collection's run, of a folder that is not there. Every
    /// finding now gives the one thing that is true: put the folder back, or,
    /// for a unit no tape ever held, take it out of the catalog.
    #[test]
    fn a_unit_no_tape_holds_whose_folder_is_gone_is_told_to_put_it_back() {
        let no_version = "never archived";
        for (state, says) in [
            ("", no_version),
            (
                "created",
                "never written to tape (v1 snapshotted, not yet staged)",
            ),
            (
                "released",
                "never written to tape (v1 was staged, and its staging released unwritten)",
            ),
            ("retired", "this unit has no copy in service on any tape"),
        ] {
            for status in ["active", "missing"] {
                for collected in [true, false] {
                    let at = format!("{state:?}, {status}, in a collection: {collected}");
                    let root = tempfile::tempdir().unwrap();
                    let (conn, mut config) = a_collection_of(root.path(), &["showA"]);
                    if !collected {
                        config.collections.clear();
                    }
                    ask_a_copy_at(&conn, "media/showA", &["home"]);
                    if !state.is_empty() {
                        crate::staging::snapshot_create(&conn, "media/showA", &config).unwrap();
                    }
                    if matches!(state, "released" | "retired") {
                        conn.execute_batch(
                            "UPDATE snapshots SET status = 'staged';
                             INSERT INTO stage_sets (snapshot_id, status, slice_size)
                             SELECT id, 'cleaned', 524288 FROM snapshots;",
                        )
                        .unwrap();
                    }
                    if state == "retired" {
                        conn.execute_batch(
                            "UPDATE snapshots SET status = 'current';
                             INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                                  capacity_bytes, status)
                             VALUES ('L1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'retired');
                             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                             SELECT ss.id, ss.snapshot_id, v.id, 'completed'
                               FROM stage_sets ss, volumes v;",
                        )
                        .unwrap();
                    }
                    std::fs::remove_dir_all(root.path().join("showA")).unwrap();
                    conn.execute("UPDATE units SET status = ?1", params![status])
                        .unwrap();

                    let (violations, warnings) = collect_findings(&conn, &config, None).unwrap();
                    let gone = warnings
                        .iter()
                        .find(|w| w.check == "source_missing")
                        .unwrap_or_else(|| panic!("{at}: {warnings:?}"));
                    assert!(
                        !gone.message.contains("the copies on tape") && gone.message.contains(says),
                        "{at}: {}",
                        gone.message
                    );
                    assert!(
                        violations.iter().any(|v| v.check == "copy_count")
                            && violations.iter().any(|v| v.check == "location_presence"),
                        "{at}: positive control: {violations:?}"
                    );
                    let fixes = plan(&conn, &config);
                    assert_eq!(fixes.len(), 1, "{at}: {fixes:?}");
                    assert!(
                        fixes[0].starts_with("put the folder ")
                            && fixes[0].contains("mount its disk")
                            && !fixes[0].contains("mark-tape-only")
                            && !fixes[0].contains("snapshot create")
                            && !fixes[0].contains("stage create")
                            && !fixes[0].contains("collection run"),
                        "{at}: {fixes:?}"
                    );
                    // `unit remove` is named exactly where it takes the unit.
                    assert_eq!(
                        fixes[0].contains(
                            "; if it is gone for good, tapectl unit remove media/showA takes"
                        ),
                        state != "retired",
                        "{at}: {fixes:?}"
                    );
                    assert_eq!(
                        crate::destructive::remove::plan_remove(&conn, &config, "media/showA")
                            .is_ok(),
                        state != "retired",
                        "{at}"
                    );
                }
            }
        }
    }

    /// What a gone folder does not stop keeps its own fix: a staged version
    /// is written from staging, and a unit a tape in service holds may still
    /// be marked tape-only.
    #[test]
    fn a_gone_folder_leaves_the_fixes_that_do_not_read_it() {
        let root = tempfile::tempdir().unwrap();
        let (conn, config) = a_collection_of(root.path(), &["showA"]);
        crate::staging::snapshot_create(&conn, "media/showA", &config).unwrap();
        conn.execute_batch(
            "UPDATE snapshots SET status = 'staged';
             INSERT INTO stage_sets (snapshot_id, status, slice_size)
             SELECT id, 'staged', 524288 FROM snapshots;",
        )
        .unwrap();
        std::fs::remove_dir_all(root.path().join("showA")).unwrap();
        let find = |check: &str| {
            let (violations, warnings) = collect_findings(&conn, &config, None).unwrap();
            violations
                .into_iter()
                .chain(warnings)
                .find(|f| f.check == check)
                .unwrap_or_else(|| panic!("no {check}"))
        };
        assert_eq!(
            find("copy_count").action,
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>"
        );
        let gone = find("source_missing");
        assert!(
            gone.message
                .contains("never written to tape (v1 staged, awaiting a write)")
                && !gone.action.contains("mark-tape-only")
                && !gone.action.contains("unit remove"),
            "{gone:?}"
        );

        conn.execute_batch(
            "UPDATE snapshots SET status = 'current';
             INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT ss.id, ss.snapshot_id, v.id, 'completed' FROM stage_sets ss, volumes v;",
        )
        .unwrap();
        let gone = find("source_missing");
        assert!(
            gone.message
                .contains("the copies on tape are all there is of this unit")
                && gone
                    .action
                    .ends_with("tapectl unit mark-tape-only media/showA"),
            "{gone:?}"
        );
    }

    /// An older version staged and on no tape is the unit's data too, whatever
    /// became of the newest: no removal is named while its slices are live,
    /// the write `status` names is, and once they are released the removal is.
    #[test]
    fn an_older_staged_version_of_a_gone_folder_is_written_not_removed() {
        let root = tempfile::tempdir().unwrap();
        let (conn, config) = a_collection_of(root.path(), &["showA"]);
        crate::staging::snapshot_create(&conn, "media/showA", &config).unwrap();
        conn.execute_batch(
            "UPDATE snapshots SET status = 'staged';
             INSERT INTO stage_sets (snapshot_id, status, slice_size)
             SELECT id, 'staged', 524288 FROM snapshots;",
        )
        .unwrap();
        std::fs::write(root.path().join("showA/new.txt"), "new").unwrap();
        crate::staging::snapshot_create(&conn, "media/showA", &config).unwrap();
        std::fs::remove_dir_all(root.path().join("showA")).unwrap();

        let fixes = plan(&conn, &config);
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        let write = "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <";
        assert!(
            fixes[0].starts_with("put the folder ")
                && fixes[0].contains("; v1 of it is staged and on no tape in service")
                && fixes[0].contains(write)
                && !fixes[0].contains("unit remove"),
            "{fixes:?}"
        );
        let screen = crate::cli::status::gather(&conn, &config).unwrap();
        assert!(
            screen.next_commands().iter().any(|c| c.starts_with(write)),
            "{:?}",
            screen.next_commands()
        );

        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let fixes = plan(&conn, &config);
        assert!(
            fixes.len() == 1
                && fixes[0].contains("tapectl unit remove media/showA")
                && !fixes[0].contains("volume write"),
            "{fixes:?}"
        );
    }

    /// One run takes every pending unit of its collection, so where two units
    /// want their first copy at two places the second run finds nothing: each
    /// line says to run one of them.
    #[test]
    fn runs_of_one_collection_for_two_places_say_to_run_one() {
        let root = tempfile::tempdir().unwrap();
        let (conn, mut config) = a_collection_of(root.path(), &["showA", "showB"]);
        config.defaults.min_copies = 1;
        ask_a_copy_at(&conn, "media/showA", &["home"]);
        ask_a_copy_at(&conn, "media/showB", &["offsite"]);
        let fixes = plan(&conn, &config);
        assert_eq!(fixes.len(), 2, "{fixes:?}");
        for (fix, place) in fixes.iter().zip(["home", "offsite"]) {
            assert!(
                fix.starts_with(&format!(
                    "tapectl collection run media --label <NEW-LABEL> --init --full-confirm \
                     --move-to {place} (it takes every pending unit of the collection: where \
                     another fix here runs it too, run one, then audit again)"
                )),
                "{fix}"
            );
        }
    }

    /// ADR-0012 item 220: identical fixes collapse into one line naming
    /// the units, and plain `audit` ends by pointing at `--action-plan`.
    #[test]
    fn identical_fixes_collapse_into_one_line_for_the_units() {
        let conn = staged_never_written(&["a", "b", "c"]);
        let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        assert_eq!(violations.len(), 3, "{violations:?}");

        let out = render(&violations, &warnings, 2, true, false, None);
        let fixes: Vec<&str> = out.lines().filter(|l| l.contains("fix: ")).collect();
        assert_eq!(
            fixes,
            vec![
                "  fix: tapectl volume write <NEW-LABEL> --init --full-confirm --move-to \
                 <location> — for 3 units: a, b, c"
            ],
            "{out}"
        );
        assert!(!out.contains("--action-plan"), "{out}");

        // Plain `audit` lists the findings, no fixes, and says where they are.
        let plain = render(&violations, &warnings, 2, false, false, None);
        assert!(!plain.contains("fix: "), "{plain}");
        assert!(
            plain
                .trim_end()
                .ends_with("the fixes: tapectl audit --action-plan"),
            "{plain}"
        );
        let one = render(&violations, &warnings, 2, false, false, Some("a"));
        assert!(
            one.trim_end()
                .ends_with("the fixes: tapectl audit --action-plan --unit a"),
            "{one}"
        );
        // Nothing found, nothing to point at.
        let clean = render(&[], &[], 0, false, false, None);
        assert!(!clean.contains("--action-plan"), "{clean}");
    }

    /// Seeds the exact "reels" fixture both `restage_action` tests below
    /// share: one `active` unit, one `current` snapshot, one `staged`
    /// stage_set (still live -- a completed write does not by itself
    /// release staging, so this is the ordinary post-write state, not a
    /// contrived one) with exactly ONE completed write. Against
    /// `Config::default()`'s resolved `min_copies` of 2
    /// (`default_min_copies` in `src/config.rs`), this makes "reels"
    /// under-copied -- the identical shape
    /// `cli::staging::tests::seed_unit_needing_a_second_copy` builds.
    /// Returns `(conn, unit_id, stage_set_id)`.
    fn seed_reels_under_copied_and_still_live() -> (Connection, i64, i64) {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'reels', ?1, 'mtime_size', 1, 'active')",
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
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted)
             VALUES (?1, 'staged', 524288, 0)",
            params![snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('REELS-SEALED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let vol_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, vol_id],
        )
        .unwrap();
        (conn, unit_id, stage_set_id)
    }

    /// `escrow_coverage`/`encryption`'s shared remedy (`restage_action`,
    /// issue #209): the flagged stage set is still LIVE (`staged`), so a
    /// version-scoped re-stage would be refused
    /// (`cli/stage.rs`'s live-slices gate) until it is released.
    ///
    /// **This test used to pin the unit-wide-`--force` recipe (issue
    /// #274), itself since superseded by issue #278.** A bare, un-scoped
    /// `tapectl stage clean` prefixed onto this exact under-copied
    /// fixture would only ever RETAIN "reels"'s staged bytes (ADR-0012's
    /// 2026-09-21 amendment, issue #262), leaving the very next `stage
    /// create --version 1` step refusing on the still-live stage set -- a
    /// two-step recipe whose first step guaranteed the second could not
    /// run. Issue #274 fixed that by scoping the clean to this one unit
    /// and forcing its release; issue #278 narrowed it once more, to this
    /// one unit AND this one version, so the same `--force` can never
    /// reach a different, possibly never-written version of "reels".
    /// `restage_action_scoped_clean_actually_frees_the_stage_set` below
    /// proves running that scoped clean really does free it.
    #[test]
    fn restage_action_cleans_before_restaging_a_still_live_version() {
        let (conn, _unit_id, _stage_set_id) = seed_reels_under_copied_and_still_live();

        let unit = crate::db::queries::get_unit_by_name(&conn, "reels")
            .unwrap()
            .unwrap();
        let resolved = crate::policy::resolve(&conn, &Config::default(), &unit).unwrap();
        let action = restage_action(&conn, &unit, &[1], "", &resolved).unwrap();
        assert_eq!(
            action,
            "tapectl stage clean --unit reels --version 1 --force && \
             tapectl stage create reels --version 1 && \
             tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location> \
             (\"reels\" is below its policy's copy floor of 2, so a bare clean would \
             retain its staged bytes -- --force releases them here because the write below \
             creates the required copy)"
        );

        // Full path: `check_encryption` fires on exactly this fixture
        // (encrypted = 0, policy requires encryption) and must emit the
        // same corrected action -- not the pre-#209
        // `tapectl stage create reels && tapectl volume write <LABEL>`.
        let (violations, _warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        let finding = violations
            .iter()
            .find(|f| f.check == "encryption" && f.unit == "reels")
            .expect("an unencrypted stage set with policy.encrypt=true must violate");
        assert_eq!(finding.action, action);
    }

    /// The acceptance criterion for issue #278, end-to-end and asserted on
    /// DB state, not on the printed recipe string: running the EXACT clean
    /// `restage_action` now names for an under-copied, still-live unit
    /// (`clean_staging` with `CleanScope::UnitVersion { unit_id, version: 1
    /// }` and `force = true`) must actually free the stage set, i.e.
    /// `stage_set_has_live_slices` must be false for its resulting status
    /// -- the precondition `stage create --version N`'s live-slices gate
    /// (`src/cli/stage.rs`) checks before refusing. The scope here is
    /// narrower than issue #274's original `Units(&[unit_id])` -- proving
    /// the tighter scope still frees the one stage_set it is supposed to.
    #[test]
    fn restage_action_scoped_clean_actually_frees_the_stage_set() {
        let (conn, unit_id, stage_set_id) = seed_reels_under_copied_and_still_live();
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            staging: crate::config::StagingConfig {
                directory: tmp.path().to_string_lossy().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };

        let report = crate::staging::clean::clean_staging(
            &conn,
            &config,
            true,
            crate::staging::clean::CleanScope::UnitVersion {
                unit_id,
                version: 1,
            },
        )
        .unwrap();
        assert_eq!(
            report.sets_cleaned, 1,
            "the scoped, forced clean must release it"
        );

        let status: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !crate::staging::stage_set_has_live_slices(&status),
            "after the recipe's own clean step, the stage set must no longer be \
             live -- `stage create --version 1`'s gate checks exactly this, and \
             it must no longer refuse: status is \"{status}\""
        );
    }

    /// The other half of the covered/under-copied split: a unit that
    /// ALREADY meets its resolved `min_copies` (two completed writes, on
    /// two distinct in-service volumes, against `Config::default()`'s
    /// `min_copies` of 2) but whose stage set is still live gets the
    /// scoped clean WITHOUT `--force` -- releasing it needs no override,
    /// and this recipe must never claim one is needed.
    #[test]
    fn restage_action_scopes_the_clean_without_force_for_a_covered_unit() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'reels', ?1, 'mtime_size', 1, 'active')",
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
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted)
             VALUES (?1, 'staged', 524288, 0)",
            params![snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        for label in ["REELS-A", "REELS-B"] {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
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
        }

        let unit = crate::db::queries::get_unit_by_name(&conn, "reels")
            .unwrap()
            .unwrap();
        let resolved = crate::policy::resolve(&conn, &Config::default(), &unit).unwrap();
        assert_eq!(
            copy_count_for_unit(&conn, unit_id).unwrap(),
            2,
            "fixture must actually meet Config::default()'s min_copies of 2"
        );
        let action = restage_action(&conn, &unit, &[1], "", &resolved).unwrap();
        assert!(
            action.contains("tapectl stage clean --unit reels"),
            "must scope the clean to this unit: {action}"
        );
        assert!(
            !action.contains("--force"),
            "a covered unit's clean must never be forced: {action}"
        );
    }

    // ── output contract (issue #56) ──

    fn sample_findings() -> (Vec<AuditFinding>, Vec<AuditFinding>) {
        (
            vec![AuditFinding {
                unit: "photos".into(),
                check: "encryption".into(),
                message: "1 unencrypted stage set(s) on tape".into(),
                action: "tapectl stage create photos".into(),
            }],
            vec![AuditFinding {
                unit: "docs".into(),
                check: "dirty".into(),
                message: "source has drifted".into(),
                action: "tapectl snapshot create docs".into(),
            }],
        )
    }

    /// §2.20 specifies `--format json` "for scripting", so in JSON mode the
    /// ENTIRE stdout must parse as one object — a trailing human-readable
    /// summary line makes it unparseable for anything that pipes it.
    ///
    /// This is a real regression, not a hypothetical: extracting
    /// `collect_findings` out of `run` moved the summary `println!` out of
    /// the non-JSON branch, so `audit --json` emitted valid JSON followed by
    /// `audit: 1 violations, 1 warnings (exit 2)`. Every existing test
    /// asserted on findings or exit codes, so nothing caught it.
    #[test]
    fn json_output_is_a_single_parseable_object() {
        let (violations, warnings) = sample_findings();
        let out = render(&violations, &warnings, 2, true, true, None);

        let parsed: serde_json::Value = serde_json::from_str(&out)
            .expect("the whole of --json stdout must parse as one JSON object");
        assert_eq!(parsed["exit_code"], 2);
        assert_eq!(parsed["violations"], 1);
        assert_eq!(parsed["warnings"], 1);
        assert_eq!(parsed["findings"].as_array().unwrap().len(), 2);

        assert!(
            !out.contains("audit: 1 violation"),
            "the human-readable summary line must not appear in JSON mode, got: {out}"
        );
    }

    /// #548 (D18): `drill_age` against the exit code `run` returns: a sealed
    /// volume and no drill is a warning (1); a drill older than the interval
    /// is one; a fresh drill is quiet (0); the interval is `[defaults]
    /// drill_interval_days`; and a catalog with nothing sealed has nothing to
    /// drill.
    #[test]
    fn drill_age_warns_with_none_and_with_an_old_one_and_is_quiet_after_a_fresh_one() {
        let conn = crate::db::open_memory().unwrap();
        let mut config = Config::default();
        let exit = |conn: &Connection, config: &Config| {
            run(conn, config, NO_KEYS.as_ref(), None, false, false).unwrap()
        };
        let drill_warnings = |conn: &Connection, config: &Config| {
            collect_findings(conn, config, None)
                .unwrap()
                .1
                .into_iter()
                .filter(|f| f.check == "drill_age")
                .count()
        };

        // Nothing sealed: nothing to drill, quiet.
        assert_eq!(exit(&conn, &config), 0);

        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 1000, 'sealed')",
            [],
        )
        .unwrap();
        // No drill recorded.
        assert_eq!(drill_warnings(&conn, &config), 1);
        assert_eq!(
            collect_findings(&conn, &config, None).unwrap().0.len(),
            0,
            "a warning, never a violation"
        );

        // A drill 400 days old is past the 365 default.
        conn.execute(
            "INSERT INTO drills (recorded_at, volume_id) VALUES (datetime('now', '-400 days'), 1)",
            [],
        )
        .unwrap();
        assert_eq!(drill_warnings(&conn, &config), 1);

        // Past a longer interval it is not; a bad (zero) one is `config check`'s.
        config.defaults.drill_interval_days = Some(500);
        assert_eq!(drill_warnings(&conn, &config), 0);
        config.defaults.drill_interval_days = None;

        // A fresh drill.
        conn.execute("INSERT INTO drills (volume_id) VALUES (1)", [])
            .unwrap();
        assert_eq!(drill_warnings(&conn, &config), 0);
    }

    /// The exit code the operator sees: 1 (warn) with no drill, 0 after.
    /// The control for the test above, which reads the findings.
    #[test]
    fn drill_age_sets_the_exit_code() {
        let conn = crate::db::open_memory().unwrap();
        let config = Config::default();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 1000, 'sealed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome, completed_at)
             VALUES (1, 'full', 'passed', datetime('now'))",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (entity_type, entity_id, action, timestamp)
             VALUES ('system', 0, 'escrow_kit_generated', datetime('now', '+1 day'))",
            [],
        )
        .unwrap();
        let only_drill_warns = |conn: &Connection| {
            let (v, w) = collect_findings(conn, &config, None).unwrap();
            v.is_empty() && w.iter().all(|f| f.check == "drill_age")
        };
        assert!(
            only_drill_warns(&conn),
            "fixture: nothing else fires: {:?}",
            collect_findings(&conn, &config, None)
                .unwrap()
                .1
                .iter()
                .map(|f| (f.check.clone(), f.message.clone()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            run(&conn, &config, NO_KEYS.as_ref(), None, false, false).unwrap(),
            1
        );
        conn.execute("INSERT INTO drills (volume_id) VALUES (1)", [])
            .unwrap();
        assert_eq!(
            run(&conn, &config, NO_KEYS.as_ref(), None, false, false).unwrap(),
            0
        );
    }

    /// r33 ruling 6: one advisory finding per open mark, on every run, with
    /// how to read the tape; none once the volume is given up.
    #[test]
    fn an_open_version_conflict_is_a_warning_on_every_run() {
        let conn = crate::db::open_memory().unwrap();
        let config = Config::default();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 1000, 'sealed')",
            [],
        )
        .unwrap();
        let named = |conn: &Connection| -> Vec<AuditFinding> {
            let (violations, warnings) = collect_findings(conn, &config, None).unwrap();
            assert!(
                violations.iter().all(|f| f.check != "version_conflict"),
                "advisory, never a violation"
            );
            warnings
                .into_iter()
                .filter(|f| f.check == "version_conflict")
                .collect()
        };
        assert!(named(&conn).is_empty(), "control: no mark, no finding");
        crate::volume::rebuild::mark_for_test(&conn, "L6-0001", "differ");
        for _ in 0..2 {
            let found = named(&conn);
            assert_eq!(found.len(), 1, "one per mark, every run");
            assert_eq!(found[0].unit, "volume:L6-0001");
            assert!(
                found[0]
                    .message
                    .contains("holds unit \"photos\" v3 with other content")
                    && found[0].message.contains("1 path differs in size"),
                "{}",
                found[0].message
            );
            assert!(
                found[0].action.contains("RESTORE.sh")
                    && found[0].action.contains("tapectl volume retire L6-0001"),
                "{}",
                found[0].action
            );
        }
        assert!(
            run(&conn, &config, NO_KEYS.as_ref(), None, false, true).unwrap() >= 1,
            "exit 1 or more"
        );
        conn.execute("UPDATE volumes SET status = 'retired'", [])
            .unwrap();
        assert!(named(&conn).is_empty(), "given up: answered");
    }

    /// A catalog put back from a backup says so on every run until the
    /// operator settles it: the volumes that came back by name, and none once
    /// it is given up again; one the import could not list, as that. `--unit`
    /// judges the unit alone.
    #[test]
    fn audit_warns_of_an_unsettled_import() {
        use crate::db::marks::{
            record_import, settle_imports, ImportRecord, ReturnedVolume, REBUILD_FIRST,
        };
        let conn = crate::db::open_memory().unwrap();
        let config = Config::default();
        conn.execute_batch(
            "INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (1, 'R1', 'lto', 'lto0', 1000, 'sealed'),
                        (2, 'R2', 'lto', 'lto0', 1000, 'sealed');",
        )
        .unwrap();
        let named = |conn: &Connection| -> Vec<AuditFinding> {
            let (violations, warnings) = collect_findings(conn, &config, None).unwrap();
            assert!(violations.iter().all(|f| f.check != "catalog_imported"));
            warnings
                .into_iter()
                .filter(|f| f.check == "catalog_imported")
                .collect()
        };
        assert!(named(&conn).is_empty(), "control: no import, no finding");
        let returned = |id: i64, was: &str| ReturnedVolume {
            volume_id: id,
            label: format!("R{id}"),
            was: was.into(),
        };
        let mut record = ImportRecord {
            compared: true,
            detail: "kept".into(),
            newest_record: None,
            replaced_newest_record: None,
            returned: vec![returned(1, "retired"), returned(2, "erased")],
        };
        record_import(&conn, "S1", "/b/one.db", &record).unwrap();
        for _ in 0..2 {
            let found = named(&conn);
            assert_eq!(found.len(), 1, "{found:?}");
            for part in [
                "from /b/one.db and the import is not settled",
                "\"R1\" (retired), \"R2\" (erased) out of service",
                "may not hold what this catalog says",
            ] {
                assert!(found[0].message.contains(part), "{}", found[0].message);
            }
            for part in [
                "tapectl volume verify R1 --device <DEVICE>",
                "tapectl volume retire R1",
                "tapectl db settle-import",
            ] {
                assert!(found[0].action.contains(part), "{}", found[0].action);
            }
            assert!(
                found[0].action.starts_with(REBUILD_FIRST),
                "{}",
                found[0].action
            );
        }
        assert!(run(&conn, &config, NO_KEYS.as_ref(), None, false, true).unwrap() >= 1);
        let (_, of_a_unit) = collect_findings(&conn, &config, Some("no-such")).unwrap_or_default();
        assert!(of_a_unit.iter().all(|f| f.check != "catalog_imported"));

        conn.execute("UPDATE volumes SET status = 'retired' WHERE id = 1", [])
            .unwrap();
        let message = named(&conn)[0].message.clone();
        assert!(
            !message.contains("R1") && message.contains("R2"),
            "{message}"
        );
        conn.execute("UPDATE volumes SET status = 'retired'", [])
            .unwrap();
        let found = named(&conn);
        let message = &found[0].message;
        assert!(message.contains("no volume it brought back"), "{message}");
        // No volume came back; the tapes written since are missing all the
        // same (review 18 DES-1).
        assert_eq!(
            found[0].action,
            format!("{REBUILD_FIRST}, then: tapectl db settle-import")
        );

        record.compared = false;
        record.returned.clear();
        record_import(&conn, "S2", "/b/two.db", &record).unwrap();
        let found = named(&conn);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0]
                .message
                .contains("from /b/two.db (and 1 import before it)")
                && found[0]
                    .message
                    .contains("what it brought back into service may be no copy"),
            "{}",
            found[0].message
        );
        assert_eq!(settle_imports(&conn).unwrap(), 2);
        assert!(named(&conn).is_empty(), "settled");
    }

    /// Review 15 Q5 (B7-2): a full readback that failed after an older
    /// pass. Every freshness reader takes the newest PASS, so the volume read
    /// as fresh; now `last_verify_failed` names it, and a newer pass (or a
    /// quick verify, which proves nothing about the bytes, does not) clears it.
    #[test]
    fn a_failed_newest_full_verify_is_named() {
        let conn = crate::db::open_memory().unwrap();
        let config = Config::default();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 1000, 'sealed')",
            [],
        )
        .unwrap();
        let session = |type_: &str, outcome: &str, started: &str| {
            conn.execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, started_at, completed_at,
                      slices_checked, slices_failed)
                 VALUES (1, ?1, ?2, ?3, ?3, 4, CASE WHEN ?2 = 'failed' THEN 1 ELSE 0 END)",
                params![type_, outcome, started],
            )
            .unwrap();
        };
        let failed = |conn: &Connection| -> Vec<AuditFinding> {
            collect_findings(conn, &config, None)
                .unwrap()
                .1
                .into_iter()
                .filter(|f| f.check == "last_verify_failed")
                .collect()
        };
        session("full", "passed", "2026-06-01 00:00:00");
        assert!(failed(&conn).is_empty(), "control: the newest full passed");

        session("full", "failed", "2026-12-01 00:00:00");
        let w = failed(&conn);
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!(w[0].unit, "volume:L6-0001");
        assert!(
            w[0].message.contains("1 of 4 slices failed"),
            "{}",
            w[0].message
        );
        assert_eq!(
            w[0].action,
            "clean the drive, then tapectl volume verify L6-0001"
        );

        session("quick", "passed", "2026-12-02 00:00:00");
        session("full", "aborted", "2026-12-03 00:00:00");
        assert_eq!(
            failed(&conn).len(),
            1,
            "a quick pass or an abort is no verdict"
        );

        session("full", "passed", "2026-12-04 00:00:00");
        assert!(failed(&conn).is_empty(), "a newer full pass clears it");
    }

    /// The summary line is part of the human-readable contract and must
    /// survive — the fix for the above must not delete it outright.
    #[test]
    fn human_output_keeps_the_summary_line_and_action_plan() {
        let (violations, warnings) = sample_findings();
        let out = render(&violations, &warnings, 2, true, false, None);
        assert!(out.contains("VIOLATIONS (1):"), "got: {out}");
        assert!(out.contains("[encryption] photos:"), "got: {out}");
        assert!(out.contains("WARNINGS (1):"), "got: {out}");
        assert!(
            out.contains("fix: tapectl stage create photos"),
            "got: {out}"
        );
        assert!(
            out.contains("audit: 1 violation, 1 warning (exit 2)"),
            "got: {out}"
        );
        assert!(serde_json::from_str::<serde_json::Value>(&out).is_err());
    }

    #[test]
    fn human_output_says_clean_when_there_are_no_findings() {
        let out = render(&[], &[], 0, false, false, None);
        assert!(out.contains("audit: clean"), "got: {out}");
    }

    /// #125: escrow_coverage fixtures. A unit with one completed write to a
    /// sealed volume, whose stage set recorded `fingerprints` as its recipient
    /// list, plus a registered escrow recipient `ESCROW_KEY`.
    fn setup_escrow_coverage(fingerprints: Option<&str>, escrow_registered: bool) -> Connection {
        const ESCROW_KEY: &str = "age1escrowescrowescrow";
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        if escrow_registered {
            // Via the production inserter, so this fixture cannot drift from
            // how a real escrow row is actually shaped.
            crate::db::queries::insert_escrow_key(
                &conn, tid, "escrow", ESCROW_KEY, ESCROW_KEY, None,
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('uuid-esc', 'escunit', ?1, 'mtime_size', 1, 'active')",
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
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
             VALUES (?1, 'staged', 524288, 1, ?2)",
            params![snap_id, fingerprints],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('ESCVOL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let vol_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, vol_id],
        )
        .unwrap();
        conn
    }

    fn escrow_findings(conn: &Connection) -> Vec<AuditFinding> {
        let (violations, warnings) =
            collect_findings(conn, &crate::config::Config::default(), None).unwrap();
        assert!(
            !violations.iter().any(|f| f.check == "escrow_coverage"),
            "escrow_coverage is advisory (ADR-0004) and must never be a violation"
        );
        warnings
            .into_iter()
            .filter(|f| f.check == "escrow_coverage")
            .collect()
    }

    /// The #125 case: a volume written before the escrow existed, or before a
    /// documented ADR-0005 escrow swap. The escrow key cannot open it, and
    /// nothing else in the tool says so.
    #[test]
    fn escrow_coverage_flags_a_volume_encrypted_without_the_current_escrow() {
        let conn = setup_escrow_coverage(Some(r#"["age1alice","age1operator"]"#), true);
        let found = escrow_findings(&conn);
        assert_eq!(found.len(), 1, "expected one finding, got {found:?}");
        assert!(found[0].message.contains("ESCVOL"), "{}", found[0].message);
        assert!(
            found[0].message.contains("without the current escrow"),
            "{}",
            found[0].message
        );
    }

    #[test]
    fn escrow_coverage_is_silent_when_the_escrow_is_a_recipient() {
        let conn = setup_escrow_coverage(Some(r#"["age1alice","age1escrowescrowescrow"]"#), true);
        assert!(escrow_findings(&conn).is_empty());
    }

    /// Fail closed: a stage set with no recorded recipient list cannot be
    /// SHOWN to be escrow-recoverable, so it is reported rather than assumed
    /// fine. Same for a list that does not parse.
    #[test]
    fn escrow_coverage_fails_closed_on_missing_or_unreadable_recipient_lists() {
        for (fixture, expected) in [
            (None, "no recorded recipient list"),
            (Some("not json at all"), "unreadable"),
        ] {
            let conn = setup_escrow_coverage(fixture, true);
            let found = escrow_findings(&conn);
            assert_eq!(found.len(), 1, "fixture {fixture:?} produced {found:?}");
            assert!(
                found[0].message.contains(expected),
                "fixture {fixture:?}: {}",
                found[0].message
            );
        }
    }

    /// With no escrow registered there is nothing to compare against, and the
    /// missing-escrow condition is already caught at stage time (#115). This
    /// check must stay quiet rather than flag every volume in the catalog.
    #[test]
    fn escrow_coverage_is_skipped_when_no_escrow_is_registered() {
        let conn = setup_escrow_coverage(Some(r#"["age1alice"]"#), false);
        assert!(escrow_findings(&conn).is_empty());
    }

    /// #383: a written copy none of the owning tenant's keys can open (after
    /// a `tenant reassign`, say) is named, as a warning, beside escrow
    /// coverage; a copy one of its keys opens, retired or not, is not. A
    /// tenant the catalog holds no key for (a rebuilt catalog before `key
    /// import`) is not judged at all.
    #[test]
    fn tenancy_names_a_copy_the_owning_tenant_cannot_open() {
        let tenancy = |conn: &Connection| -> Vec<AuditFinding> {
            let (violations, warnings) =
                collect_findings(conn, &crate::config::Config::default(), None).unwrap();
            assert!(!violations.iter().any(|f| f.check == "tenancy"), "advisory");
            warnings
                .into_iter()
                .filter(|f| f.check == "tenancy")
                .collect()
        };
        let conn = setup_escrow_coverage(Some(r#"["age1alice","age1operator"]"#), false);
        assert!(
            tenancy(&conn).is_empty(),
            "tenant t has no key rows: not judged, never 'cannot open'"
        );

        // The reassign case: t holds a key, and the copy names none of them.
        conn.execute(
            "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key)
             VALUES ((SELECT id FROM tenants WHERE name = 't'), 't-now', 'fp-now', 'age1bob')",
            [],
        )
        .unwrap();
        let found = tenancy(&conn);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].message.contains("ESCVOL") && found[0].message.contains("\"t\""),
            "{}",
            found[0].message
        );

        conn.execute(
            "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, is_active)
             VALUES ((SELECT id FROM tenants WHERE name = 't'), 't-old', 'fp-old', 'age1alice', 0)",
            [],
        )
        .unwrap();
        assert!(tenancy(&conn).is_empty(), "a retired key still opens it");
    }

    /// #137 / Q12: after a disaster `init` creates a NEW escrow identity and
    /// every receipt names the OLD one. One finding that names the old key,
    /// not N findings that do not.
    mod escrow_identity {
        use super::*;

        fn setup(current_escrow: &str, lists: &[&str], registered: &[&str]) -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            // Through the real helper, so the row is shaped the way
            // `queries::escrow_public_key` (is_escrow = 1) actually finds it.
            crate::db::queries::insert_escrow_key(
                &conn,
                tid,
                "escrow",
                current_escrow,
                current_escrow,
                None,
            )
            .unwrap();
            for (i, k) in registered.iter().enumerate() {
                conn.execute(
                    "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
                     VALUES (?1, ?2, ?3, ?3, 'primary', 1)",
                    params![tid, format!("k{i}"), k],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, status) VALUES ('u', 'u', ?1, 'active')",
                params![tid],
            )
            .unwrap();
            let uid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES ('V', 'lto', 'lto0', 1, 'sealed')",
                [],
            )
            .unwrap();
            let vid = conn.last_insert_rowid();
            for (i, list) in lists.iter().enumerate() {
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, ?2, 'full', 'current', '/src')",
                    params![uid, i as i64 + 1],
                )
                .unwrap();
                let sid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
                     VALUES (?1, 'staged', 1, 1, ?2)",
                    params![sid, list],
                )
                .unwrap();
                let ssid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
                     VALUES (?1, ?2, ?3, 'completed', '2026-01-01')",
                    params![ssid, sid, vid],
                )
                .unwrap();
            }
            conn
        }

        fn findings(conn: &Connection, escrow: &str) -> Vec<AuditFinding> {
            escrow_identity_findings(conn, Some(escrow)).unwrap()
        }

        #[test]
        fn the_former_escrow_key_is_named_once_with_the_reinit_recipe() {
            // Two stage sets, both to the old escrow key + alice's registered key.
            let conn = setup(
                "age1new",
                &[r#"["age1alice","age1old"]"#, r#"["age1alice","age1old"]"#],
                &["age1alice"],
            );
            let f = findings(&conn, "age1new");
            assert_eq!(f.len(), 1, "{f:?}");
            assert_eq!(f[0].check, "escrow_identity_mismatch");
            assert!(
                f[0].message
                    .contains("2 stage sets the current escrow key cannot open all name"),
                "{}",
                f[0].message
            );
            assert!(f[0].message.contains("age1old"), "{}", f[0].message);
            assert!(
                !f[0].message.contains("age1alice"),
                "a registered key is not a candidate"
            );
            // ADR-0005 / issue #139: no command replaces a registered escrow
            // identity — the recipe is a fresh `init --escrow-public-key`,
            // never `key import --escrow` (that is always refused here,
            // since this finding only fires while an escrow IS registered).
            // Item 336: the key is derived from the secret, never typed.
            for required in [
                "age-keygen -y escrow.key > escrow.pub",
                "tapectl init --escrow-public-key escrow.pub",
                "age1old",
                "FINGERPRINT",
            ] {
                assert!(
                    f[0].action.contains(required),
                    "{required:?}: {}",
                    f[0].action
                );
            }
            assert!(!f[0].action.contains("typed whole"), "{}", f[0].action);
            assert!(f[0].action.contains("catalog rebuild"), "{}", f[0].action);
            assert!(
                !f[0].action.contains("key import --escrow"),
                "key import --escrow is refused while an escrow is already \
                 registered (escrow_already_registered_error) — this finding \
                 only fires in exactly that state, so naming it here is a \
                 dead-end recipe: {}",
                f[0].action
            );
        }

        #[test]
        fn covered_stage_sets_produce_nothing() {
            let conn = setup("age1new", &[r#"["age1alice","age1new"]"#], &["age1alice"]);
            assert!(findings(&conn, "age1new").is_empty());
        }

        #[test]
        fn one_uncovered_stage_set_is_enough_even_beside_covered_ones() {
            // The realistic shape: the operator has already written a new tape.
            let conn = setup(
                "age1new",
                &[r#"["age1alice","age1old"]"#, r#"["age1alice","age1new"]"#],
                &["age1alice"],
            );
            let f = findings(&conn, "age1new");
            assert_eq!(f.len(), 1, "{f:?}");
            assert!(
                f[0].message
                    .contains("1 stage set the current escrow key cannot open names"),
                "{}",
                f[0].message
            );
        }

        #[test]
        fn no_shared_unknown_recipient_means_no_diagnosis() {
            // Two different old keys: nothing is common, so nothing to name —
            // the per-unit findings carry it.
            let conn = setup(
                "age1new",
                &[r#"["age1alice","age1old1"]"#, r#"["age1alice","age1old2"]"#],
                &["age1alice"],
            );
            assert!(findings(&conn, "age1new").is_empty());
        }

        #[test]
        fn unregistered_tenant_keys_are_named_too_since_the_operator_can_tell() {
            let conn = setup("age1new", &[r#"["age1alice","age1old"]"#], &[]);
            let f = findings(&conn, "age1new");
            assert_eq!(f.len(), 1);
            assert!(f[0].message.contains("age1alice") && f[0].message.contains("age1old"));
            // Review round 10 C1: with two survivors the action names neither
            // as "the original" and points to the cover sheet's FINGERPRINT;
            // the message speaks of recipients, plural.
            assert!(f[0].message.contains("recipients"), "{}", f[0].message);
            assert!(
                !f[0].action.contains("age1alice") && !f[0].action.contains("age1old"),
                "{}",
                f[0].action
            );
            assert!(f[0].action.contains("FINGERPRINT"), "{}", f[0].action);
            // Positive control: a single survivor is still named in the action.
            let conn = setup("age1new", &[r#"["age1old"]"#], &[]);
            let f = findings(&conn, "age1new");
            assert!(f[0].action.contains("age1old"), "{}", f[0].action);
            assert!(f[0].message.contains("a recipient"), "{}", f[0].message);
        }

        /// The wiring: the diagnosis must reach `collect_findings`, or the
        /// unit tests above prove a function nobody calls.
        #[test]
        fn the_diagnosis_reaches_the_audit_run() {
            let conn = setup("age1new", &[r#"["age1alice","age1old"]"#], &["age1alice"]);
            let (_violations, warnings) =
                collect_findings(&conn, &Config::default(), None).unwrap();
            assert!(
                warnings
                    .iter()
                    .any(|f| f.check == "escrow_identity_mismatch"),
                "not wired: {:?}",
                warnings.iter().map(|f| &f.check).collect::<Vec<_>>()
            );
        }

        #[test]
        fn no_registered_escrow_is_silent() {
            let conn = setup("age1new", &[r#"["age1old"]"#], &[]);
            assert!(escrow_identity_findings(&conn, None).unwrap().is_empty());
        }
    }

    /// Issue #348: `location_presence` compared only the NUMBER of distinct
    /// locations with `required_locations.len()`, so copies at `home-rack`
    /// and `garage` satisfied `["home-rack","offsite"]`. It now checks the
    /// names, through the same `policy::coverage` predicate `unit
    /// mark-tape-only` gates on.
    mod required_locations_by_name {
        use super::*;

        /// Unit `named` in archive set `twosite` (required_locations
        /// `["home-rack","offsite"]`), one current snapshot completed-written
        /// to one sealed volume per name in `copies_at`. All three locations
        /// exist; only the named ones hold a copy.
        fn setup(copies_at: &[&str]) -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO archive_sets (name, required_locations)
                 VALUES ('twosite', '[\"home-rack\",\"offsite\"]')",
                [],
            )
            .unwrap();
            let set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status, archive_set_id)
                 VALUES ('u-named', 'named', ?1, 'mtime_size', 1, 'active', ?2)",
                params![tid, set_id],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            for loc in ["home-rack", "garage", "offsite"] {
                conn.execute(
                    "INSERT INTO locations (name, kind) VALUES (?1, 'shelf')",
                    params![loc],
                )
                .unwrap();
            }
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
            let ss_id = conn.last_insert_rowid();
            for loc in copies_at {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status, location_id)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                             (SELECT id FROM locations WHERE name = ?2))",
                    params![format!("V-{loc}"), loc],
                )
                .unwrap();
                let vol_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss_id, snap_id, vol_id],
                )
                .unwrap();
            }
            conn
        }

        fn location_findings(conn: &Connection) -> Vec<AuditFinding> {
            let (violations, _warnings) =
                collect_findings(conn, &Config::default(), Some("named")).unwrap();
            violations
                .into_iter()
                .filter(|f| f.check == "location_presence")
                .collect()
        }

        #[test]
        fn two_copies_at_the_wrong_two_places_violate_the_named_policy() {
            let conn = setup(&["home-rack", "garage"]);
            let findings = location_findings(&conn);
            assert_eq!(
                findings.len(),
                1,
                "home-rack + garage does not satisfy [home-rack, offsite]: {findings:?}"
            );
            assert_eq!(
                findings[0].message,
                "no copy at required location offsite (policy requires home-rack, offsite; \
                 copies are in 2 locations)"
            );
            assert!(
                findings[0]
                    .action
                    .ends_with("--init --full-confirm --move-to offsite"),
                "the remedy must say where the new copy goes: {}",
                findings[0].action
            );
        }

        /// Positive control: the same fixture with the copies where the
        /// policy names them is clean.
        #[test]
        fn copies_at_every_named_location_satisfy_it() {
            let conn = setup(&["home-rack", "offsite"]);
            assert!(location_findings(&conn).is_empty());
        }

        /// The `fix:` lines of the plan that write a copy.
        fn copy_fixes(violations: &[AuditFinding], warnings: &[AuditFinding]) -> Vec<String> {
            render(violations, warnings, 2, true, false, Some("named"))
                .lines()
                .filter(|l| l.contains("fix: ") && l.contains("volume write"))
                .map(str::to_string)
                .collect()
        }

        fn action_of(violations: &[AuditFinding], check: &str) -> String {
            violations
                .iter()
                .find(|f| f.check == check)
                .unwrap_or_else(|| panic!("no {check} finding: {violations:?}"))
                .action
                .clone()
        }

        /// Review 17 U3. One copy is missing: the unit has 1 of 2, and the
        /// place that holds none is `offsite`. `copy_count` and
        /// `location_presence` both said so, each with a fix of its own (one
        /// to `<location>`, one to `offsite`), so the plan told the operator
        /// to write two cartridges for one missing copy. They are one fix:
        /// the one that says where the copy goes.
        #[test]
        fn one_missing_copy_is_one_fix_in_the_plan() {
            let conn = setup(&["home-rack"]);
            let (violations, warnings) =
                collect_findings(&conn, &Config::default(), Some("named")).unwrap();
            assert!(
                violations.iter().any(
                    |f| f.check == "copy_count" && f.message.starts_with("has 1 copy, needs 2")
                ),
                "positive control: the count is short by one: {violations:?}"
            );
            assert!(
                violations.iter().any(|f| f.check == "location_presence"),
                "positive control: and so is a place: {violations:?}"
            );
            assert_eq!(
                action_of(&violations, "copy_count"),
                action_of(&violations, "location_presence"),
                "one missing copy, one fix"
            );
            assert_eq!(
                copy_fixes(&violations, &warnings),
                vec![
                    "  fix: tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to \
                     offsite — for named"
                ]
            );

            // The JSON document keeps its shape: the same findings, each
            // with the same five keys.
            let doc: serde_json::Value =
                serde_json::from_str(&render(&violations, &warnings, 2, false, true, None))
                    .unwrap();
            let findings = doc["findings"].as_array().unwrap();
            assert_eq!(findings.len(), violations.len() + warnings.len());
            for f in findings {
                let mut keys: Vec<&str> =
                    f.as_object().unwrap().keys().map(String::as_str).collect();
                keys.sort_unstable();
                assert_eq!(keys, ["action", "check", "message", "severity", "unit"]);
            }
        }

        /// Two copies are missing and each has its place: one fix, which
        /// writes the first and names the second once.
        #[test]
        fn two_missing_copies_at_two_places_are_one_fix_naming_each_once() {
            let conn = setup(&[]);
            let (violations, warnings) =
                collect_findings(&conn, &Config::default(), Some("named")).unwrap();
            assert!(
                violations
                    .iter()
                    .any(|f| f.check == "copy_count" && f.message.starts_with("has 0 copies")),
                "{violations:?}"
            );
            assert_eq!(
                action_of(&violations, "copy_count"),
                action_of(&violations, "location_presence")
            );
            assert_eq!(
                copy_fixes(&violations, &warnings),
                vec![
                    "  fix: tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to \
                     home-rack (then the same again, one new copy each, for: offsite) — for named"
                ]
            );
        }

        /// The count asks more copies than the named places do (3, with one
        /// held and one place short): the fix names the place, and says once
        /// that one more copy is owed, wherever it is kept.
        #[test]
        fn copies_the_count_asks_beyond_the_named_places_are_in_the_same_fix() {
            let conn = setup(&["home-rack"]);
            let mut config = Config::default();
            config.defaults.min_copies = 3;
            let (violations, warnings) = collect_findings(&conn, &config, Some("named")).unwrap();
            assert!(
                violations.iter().any(
                    |f| f.check == "copy_count" && f.message.starts_with("has 1 copy, needs 3")
                ),
                "{violations:?}"
            );
            assert_eq!(
                copy_fixes(&violations, &warnings),
                vec![
                    "  fix: tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to \
                     offsite (then the same again for 1 more copy, kept wherever you choose) — \
                     for named"
                ]
            );
        }

        /// A re-stage cannot be run again as it stands: once the first copy is
        /// written, `stage create --version` refuses the version it staged. So
        /// "then the same again" is not said after one; each further copy is a
        /// write of the same staged data.
        #[test]
        fn a_restage_is_not_the_same_again_for_a_second_copy() {
            let conn = setup(&["garage"]);
            conn.execute_batch(
                "UPDATE volumes SET status = 'retired';
                 UPDATE stage_sets SET status = 'cleaned';",
            )
            .unwrap();
            let (violations, warnings) =
                collect_findings(&conn, &Config::default(), Some("named")).unwrap();
            assert_eq!(
                copy_fixes(&violations, &warnings),
                vec![
                    "  fix: tapectl stage create named --version 1 && tapectl volume write \
                     <OTHER-LABEL> --init --full-confirm --move-to home-rack (then each further \
                     copy is `tapectl volume write <NEW-LABEL> --init --full-confirm --move-to \
                     <ITS-LOCATION>`, from the same staged data: one each for: offsite) — for \
                     named"
                ]
            );
        }

        /// One more sealed volume holding the unit's one version, shelved at
        /// `loc`.
        fn add_copy_at(conn: &Connection, label: &str, loc: &str) {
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
                 SELECT ss.id, ss.snapshot_id, ?1, 'completed' FROM stage_sets ss",
                params![conn.last_insert_rowid()],
            )
            .unwrap();
        }

        /// ADR-0012 2026-10-07 items 15 and 34: for a tape-only unit each
        /// named location must hold `tape_only_safety_multiplier` copies,
        /// in `audit` as in `snapshot mark-reclaimable`. One copy at each of
        /// `home-rack` and `offsite` meets the policy for an active unit,
        /// not for a tape-only one at 2x.
        #[test]
        fn a_tape_only_unit_needs_the_multiplied_copies_at_each_named_location() {
            let conn = setup(&["home-rack", "offsite"]);
            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            let findings = location_findings(&conn);
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert_eq!(
                findings[0].message,
                "has 1 copy at required location home-rack, 1 copy at required location \
                 offsite, needs 2 at each (tape-only 2x) (policy requires home-rack, offsite)"
            );
            assert!(
                findings[0].action.ends_with(
                    "--init --full-confirm --move-to home-rack (then the same again, one new \
                     copy each, for: offsite)"
                ),
                "each missing copy is named once (review 17 U3): {}",
                findings[0].action
            );

            // One short name is named alone.
            add_copy_at(&conn, "V-home-rack-2", "home-rack");
            assert_eq!(
                location_findings(&conn)[0].message,
                "has 1 copy at required location offsite, needs 2 (tape-only 2x) \
                 (policy requires home-rack, offsite)"
            );

            // Positive control: two at each meets it.
            add_copy_at(&conn, "V-offsite-2", "offsite");
            assert!(location_findings(&conn).is_empty());
        }

        fn copy_findings(conn: &Connection, config: &Config) -> Vec<AuditFinding> {
            let (violations, _warnings) = collect_findings(conn, config, Some("named")).unwrap();
            violations
                .into_iter()
                .filter(|f| f.check == "copy_count")
                .collect()
        }

        /// ADR-0012 2026-10-12 item 43 (#423 part 2): `copy_count` asks a
        /// tape-only unit for `min_copies` times the multiplier, through
        /// the one rule `unit mark-tape-only` and `snapshot
        /// mark-reclaimable` ask. Two copies meet the default `min_copies`
        /// of 2; at 3x (not 2, so a literal cannot pass) a tape-only unit
        /// needs 6. The same unit active is the positive control: it is
        /// never multiplied.
        #[test]
        fn a_tape_only_unit_needs_the_multiplied_copy_count() {
            let conn = setup(&["home-rack", "offsite"]);
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            assert!(
                copy_findings(&conn, &config).is_empty(),
                "an active unit is held to min_copies alone"
            );

            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            let findings = copy_findings(&conn, &config);
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert_eq!(findings[0].message, "has 2 copies, needs 6 (tape-only 3x)");

            // At 1x the tape-only floor is the policy's own, and met.
            config.compaction.tape_only_safety_multiplier = 1;
            assert!(copy_findings(&conn, &config).is_empty());
        }

        /// ADR-0012 2026-10-12 item 46: at the DEFAULTS (min_copies 2,
        /// min_locations 2, 2x) a tape-only unit needs 4 copies, the
        /// multiplier's 2 at each named location, and its places as set —
        /// not 4 places. Three copies in the two named places is short of
        /// copies (and `offsite` of its per-name 2); a fourth at `offsite`
        /// makes 4 copies in 2 places, and `audit` is clean.
        #[test]
        fn a_tape_only_unit_with_four_copies_in_two_places_is_clean_at_the_defaults() {
            let conn = setup(&["home-rack", "offsite"]);
            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            add_copy_at(&conn, "V-home-rack-2", "home-rack");
            let config = Config::default();

            let short = copy_findings(&conn, &config);
            assert_eq!(short.len(), 1, "{short:?}");
            assert_eq!(short[0].message, "has 3 copies, needs 4 (tape-only 2x)");
            assert_eq!(
                location_findings(&conn)[0].message,
                "has 1 copy at required location offsite, needs 2 (tape-only 2x) \
                 (policy requires home-rack, offsite)",
                "a named location still needs the multiplier's copies"
            );

            add_copy_at(&conn, "V-offsite-2", "offsite");
            let (violations, _warnings) = collect_findings(&conn, &config, Some("named")).unwrap();
            assert!(
                violations
                    .iter()
                    .all(|f| f.check != "copy_count" && f.check != "location_presence"),
                "4 copies in 2 places meets a tape-only unit's floors at the defaults: \
                 {violations:?}"
            );
        }

        /// With one location at no copy and another short but holding some,
        /// `location_presence` names both: the thin one is not left out for
        /// the empty one to speak alone.
        #[test]
        fn location_presence_names_a_thin_location_beside_an_empty_one() {
            let conn = setup(&["home-rack", "offsite"]);
            conn.execute(
                "UPDATE units SET copies_at_frozen = '{\"garage\":1,\"offsite\":2}'",
                [],
            )
            .unwrap();
            let findings = location_findings(&conn);
            let said: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
            assert!(
                said.iter()
                    .any(|m| m.contains("no copy at required location garage")),
                "{said:?}"
            );
            assert!(
                said.iter()
                    .any(|m| m.starts_with("has 1 copy at required location offsite, needs 2")),
                "{said:?}"
            );
        }

        /// #493 (ADR-0012 items 149, 156 and 160): `location_presence` judges
        /// the resolved `copies_at` map. A dotfile map (frozen in the
        /// catalog: the unit has no path) of `garage = 1, offsite = 2`
        /// replaces the archive set's two names, so `home-rack` is no longer
        /// asked for, `garage` is, and `offsite` needs two copies; and the
        /// copy floor rises to the map's sum, 3.
        #[test]
        fn location_presence_judges_the_resolved_copies_at_map() {
            let conn = setup(&["home-rack", "offsite"]);
            let config = Config::default();
            assert!(location_findings(&conn).is_empty(), "the set's names, met");
            conn.execute(
                "UPDATE units SET copies_at_frozen = '{\"garage\":1,\"offsite\":2}'",
                [],
            )
            .unwrap();

            let findings = location_findings(&conn);
            assert_eq!(findings.len(), 2, "{findings:?}");
            assert_eq!(
                findings[0].message,
                "no copy at required location garage (policy requires 1 at garage, \
                 2 at offsite; copies are in 2 locations)"
            );
            assert_eq!(
                findings[1].message,
                "has 1 copy at required location offsite, needs 2 \
                 (policy requires 1 at garage, 2 at offsite)",
                "the thin location is named beside the empty one"
            );
            assert!(
                findings[0]
                    .action
                    .ends_with("--init --full-confirm --move-to garage"),
                "{}",
                findings[0].action
            );
            assert_eq!(
                copy_findings(&conn, &config)[0].message,
                "has 2 copies, needs 3",
                "the floor is the larger of min_copies (2) and the map's sum (3)"
            );

            add_copy_at(&conn, "V-garage", "garage");
            let findings = location_findings(&conn);
            assert_eq!(
                findings[0].message,
                "has 1 copy at required location offsite, needs 2 \
                 (policy requires 1 at garage, 2 at offsite)",
                "an active unit's own target of 2, with no tape-only note"
            );
            assert!(findings[0]
                .action
                .ends_with("--init --full-confirm --move-to offsite"));

            // `home-rack`'s copy is not what meets the map: retired, the map
            // is still met once `offsite` holds two.
            add_copy_at(&conn, "V-offsite-2", "offsite");
            conn.execute(
                "UPDATE volumes SET status = 'retired' WHERE label = 'V-home-rack'",
                [],
            )
            .unwrap();
            assert!(location_findings(&conn).is_empty());
            assert!(
                copy_findings(&conn, &config).is_empty(),
                "3 copies, floor 3"
            );
        }
    }

    /// Issue #425 (ADR-0012 2026-10-12 items 46 and 47): `[defaults]
    /// min_locations` was read only by `unit mark-tape-only`, so a tape-only
    /// unit met "two places" at the moment it was marked and never again. The
    /// `location_count` check holds it to the same floor afterwards, through
    /// the one predicate in `policy::coverage`, as set: the tape-only
    /// multiplier raises copy floors, never this one.
    mod location_count_floor {
        use super::*;
        use crate::policy::coverage::tests::{add_tape_copy_at, setup_unit_with_deposit};

        /// `photos` as [`setup_unit_with_deposit`] builds it (a tape at
        /// `home`, a deposit at `glacier`: 2 copies in 2 places) with the
        /// deposit moved to `home` and two more tapes there: 4 copies in 1
        /// place. At the defaults (`min_copies` 2, 2x) the copy floor of a
        /// tape-only unit is 4, so only the place floor can be short.
        fn four_copies_in_one_place(status: &str) -> Connection {
            let (conn, _unit_id, _vol) = setup_unit_with_deposit(status);
            conn.execute(
                "UPDATE volume_deposits
                 SET location_id = (SELECT id FROM locations WHERE name = 'home')",
                [],
            )
            .unwrap();
            add_tape_copy_at(&conn, "L6-0004", "home");
            add_tape_copy_at(&conn, "L6-0005", "home");
            conn
        }

        /// Move the deposit back to `glacier`: 4 copies in 2 places.
        fn spread_to_two_places(conn: &Connection) {
            conn.execute(
                "UPDATE volume_deposits
                 SET location_id = (SELECT id FROM locations WHERE name = 'glacier')",
                [],
            )
            .unwrap();
        }

        fn violations_of(conn: &Connection, config: &Config, check: &str) -> Vec<AuditFinding> {
            let (violations, _warnings) = collect_findings(conn, config, Some("photos")).unwrap();
            violations
                .into_iter()
                .filter(|f| f.check == check)
                .collect()
        }

        /// The issue's acceptance test, at the DEFAULTS: 4 copies in 1 place
        /// is a `location_count` violation (and only that: 4 meets the
        /// copy floor of 2 x 2); 4 copies in 2 places is clean.
        #[test]
        fn four_copies_in_one_place_is_a_violation_and_in_two_is_clean() {
            let conn = four_copies_in_one_place("tape_only");
            let config = Config::default();
            assert_eq!(config.defaults.min_locations, 2);

            let found = violations_of(&conn, &config, "location_count");
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(
                found[0].message,
                "has copies in 1 location, needs 2 ([defaults] min_locations)"
            );
            assert!(
                !found[0].message.contains("tape-only"),
                "the place floor is not multiplied, so its message carries no multiplier: {}",
                found[0].message
            );
            assert!(
                violations_of(&conn, &config, "copy_count").is_empty(),
                "4 copies meets 2 x 2: the place floor is the only thing short"
            );

            spread_to_two_places(&conn);
            let (violations, _warnings) = collect_findings(&conn, &config, Some("photos")).unwrap();
            assert!(
                violations
                    .iter()
                    .all(|f| f.check != "location_count" && f.check != "copy_count"),
                "4 copies in 2 places meets a tape-only unit's floors at the defaults: \
                 {violations:?}"
            );
        }

        /// Item 46: the multiplier is not applied to the place count. At 3x
        /// (not 2, so a literal cannot pass) the unit is short of 6 copies
        /// but its 2 places still meet the floor of 2, and the finding for
        /// one place says 2, not 6.
        #[test]
        fn the_multiplier_never_raises_the_place_floor() {
            let conn = four_copies_in_one_place("tape_only");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            let found = violations_of(&conn, &config, "location_count");
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(
                found[0].message,
                "has copies in 1 location, needs 2 ([defaults] min_locations)"
            );

            spread_to_two_places(&conn);
            assert!(
                violations_of(&conn, &config, "location_count").is_empty(),
                "2 places meets min_locations 2 at any multiplier"
            );
            assert_eq!(
                violations_of(&conn, &config, "copy_count").len(),
                1,
                "positive control: the copy floor DID take the 3x"
            );
        }

        /// The floor is a tape-only floor: an active unit still has its
        /// source on disk, and `unit mark-tape-only` is where the places are
        /// asked for. The same catalog, active, is clean.
        #[test]
        fn an_active_unit_is_not_held_to_the_place_floor() {
            let conn = four_copies_in_one_place("active");
            let config = Config::default();
            assert!(violations_of(&conn, &config, "location_count").is_empty());

            // Positive control: marking it tape-only starts the check.
            conn.execute("UPDATE units SET status = 'tape_only'", [])
                .unwrap();
            assert_eq!(violations_of(&conn, &config, "location_count").len(), 1);
        }

        /// `min_locations` is the knob: at 1 a single place meets it, at 3 two
        /// places are short, and the finding names the configured number.
        #[test]
        fn the_floor_is_the_configured_min_locations() {
            let conn = four_copies_in_one_place("tape_only");
            let mut config = Config::default();
            config.defaults.min_locations = 1;
            assert!(violations_of(&conn, &config, "location_count").is_empty());

            spread_to_two_places(&conn);
            config.defaults.min_locations = 3;
            let found = violations_of(&conn, &config, "location_count");
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(
                found[0].message,
                "has copies in 2 locations, needs 3 ([defaults] min_locations)"
            );
        }

        /// Its remedy is the one every coverage shortfall's is: another
        /// copy, shelved elsewhere (`additional_copy_action`).
        #[test]
        fn the_remedy_writes_a_copy_and_shelves_it_elsewhere() {
            let conn = four_copies_in_one_place("tape_only");
            let found = violations_of(&conn, &Config::default(), "location_count");
            assert!(
                found[0]
                    .action
                    .ends_with("--init --full-confirm --move-to <OTHER-LOCATION>"),
                "{}",
                found[0].action
            );
        }
    }

    /// ADR-0012 2026-10-06 items 1 and 24: `verify_age` dates a unit's
    /// evidence from FULL readbacks only. A quick confirm or quick verify
    /// reads File 0, the front index and the seal — none of the unit's
    /// bytes — so a passing one must not refresh the clock.
    mod verify_age_counts_full_readbacks_only {
        use super::*;

        /// Unit `aged` in archive set `monthly` (verify every 30 days), one
        /// current version completed-written to one sealed volume, with the
        /// given `(verify_type, completed_at)` passed sessions on it, each
        /// started when it completed.
        fn setup(sessions: &[(&str, &str)]) -> Connection {
            let dated: Vec<(&str, &str, &str)> =
                sessions.iter().map(|(t, c)| (*t, *c, *c)).collect();
            setup_dated(&dated)
        }

        /// [`setup`] with each session's `(verify_type, started_at,
        /// completed_at)` given apart.
        fn setup_dated(sessions: &[(&str, &str, &str)]) -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('monthly', 30)",
                [],
            )
            .unwrap();
            let set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status, archive_set_id)
                 VALUES ('u-aged', 'aged', ?1, 'mtime_size', 1, 'active', ?2)",
                params![tid, set_id],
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
            let ss_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES ('V-AGED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss_id, snap_id, vol_id],
            )
            .unwrap();
            for (verify_type, started_at, completed_at) in sessions {
                conn.execute(
                    "INSERT INTO verification_sessions
                         (volume_id, verify_type, outcome, started_at, completed_at)
                     VALUES (?1, ?2, 'passed', ?3, ?4)",
                    params![vol_id, verify_type, started_at, completed_at],
                )
                .unwrap();
            }
            conn
        }

        fn verify_age_messages(conn: &Connection) -> Vec<String> {
            let (_violations, warnings) =
                collect_findings(conn, &Config::default(), Some("aged")).unwrap();
            warnings
                .into_iter()
                .filter(|f| f.check == "verify_age")
                .map(|f| f.message)
                .collect()
        }

        fn days_ago(days: i64) -> String {
            (chrono::Utc::now().naive_utc() - chrono::Duration::days(days))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        }

        /// `verify_age`'s `(message, action)` pairs for `aged`.
        fn verify_age_findings(conn: &Connection) -> Vec<(String, String)> {
            let (_violations, warnings) =
                collect_findings(conn, &Config::default(), Some("aged")).unwrap();
            warnings
                .into_iter()
                .filter(|f| f.check == "verify_age")
                .map(|f| (f.message, f.action))
                .collect()
        }

        /// Add version 2 of `aged` (status `status`), one stage set written
        /// `completed` to a new sealed volume `label` that was never read.
        fn add_version_unread(conn: &Connection, status: &str, label: &str) {
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 SELECT id, 2, 'full', ?1, '/src' FROM units WHERE name = 'aged'",
                params![status],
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
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![label],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss_id, snap_id, vol_id],
            )
            .unwrap();
        }

        /// Review 15 #46 (B7-6): a freshly read current v1 tape does not
        /// hide a current v2 tape never read in full; and (B7-7) the fix
        /// names that tape, not a `<LABEL>` placeholder.
        #[test]
        fn an_unread_current_version_is_not_hidden_by_a_fresh_one() {
            let conn = setup(&[("full", &days_ago(2))]);
            // Positive control: one fresh current version is fresh.
            assert!(verify_age_findings(&conn).is_empty());
            add_version_unread(&conn, "current", "V-NEW");
            assert_eq!(
                verify_age_findings(&conn),
                [(
                    "not verified within 30 days (last: never)".to_string(),
                    "tapectl volume verify V-NEW".to_string()
                )]
            );
        }

        /// Review 15 #46 (B7-6): a released version's readback no longer
        /// speaks for the unit.
        #[test]
        fn a_released_version_s_readback_does_not_date_the_unit() {
            let conn = setup(&[("full", &days_ago(2))]);
            conn.execute("UPDATE snapshots SET status = 'reclaimable'", [])
                .unwrap();
            add_version_unread(&conn, "current", "V-NEW");
            assert_eq!(
                verify_age_findings(&conn),
                [(
                    "not verified within 30 days (last: never)".to_string(),
                    "tapectl volume verify V-NEW".to_string()
                )]
            );
        }

        /// Review 15 #46: a current version no eligible volume holds (its
        /// only tape retired) has nothing to read back; it does not hide the
        /// other current version's overdue date.
        #[test]
        fn a_current_version_with_no_eligible_holder_does_not_hide_an_overdue_one() {
            let old_full = days_ago(400);
            let conn = setup(&[("full", &old_full)]);
            add_version_unread(&conn, "current", "V-NEW");
            conn.execute(
                "UPDATE volumes SET status = 'retired' WHERE label = 'V-NEW'",
                [],
            )
            .unwrap();
            assert_eq!(
                verify_age_findings(&conn),
                [(
                    format!("not verified within 30 days (last: {old_full})"),
                    "tapectl volume verify V-AGED".to_string()
                )]
            );
        }

        /// Review 15 #46 (B7-7): an overdue unit's fix names its tape.
        #[test]
        fn the_fix_names_the_tape_read_longest_ago() {
            let old_full = days_ago(100);
            let conn = setup(&[("full", &old_full)]);
            assert_eq!(
                verify_age_findings(&conn),
                [(
                    format!("not verified within 30 days (last: {old_full})"),
                    "tapectl volume verify V-AGED".to_string()
                )]
            );
        }

        #[test]
        fn a_quick_readback_alone_is_never_verified() {
            let conn = setup(&[("quick", &days_ago(1))]);
            assert_eq!(
                verify_age_messages(&conn),
                ["not verified within 30 days (last: never)"]
            );
        }

        #[test]
        fn a_newer_quick_readback_does_not_refresh_an_old_full_one() {
            let old_full = days_ago(100);
            let conn = setup(&[("full", &old_full), ("quick", &days_ago(1))]);
            assert_eq!(
                verify_age_messages(&conn),
                [format!("not verified within 30 days (last: {old_full})")]
            );
        }

        /// Positive control: a recent full readback is fresh evidence.
        #[test]
        fn a_recent_full_readback_is_fresh() {
            let conn = setup(&[("full", &days_ago(2)), ("quick", &days_ago(1))]);
            assert!(verify_age_messages(&conn).is_empty());
        }

        /// Add a second copy of the unit's one stage set on volume `label`
        /// (status `status`, the unit's write `write_status`) with one passed
        /// full readback `days` days old, started when it completed.
        fn add_copy_verified(
            conn: &Connection,
            label: &str,
            status: &str,
            write_status: &str,
            days: i64,
        ) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2)",
                params![label, status],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT ss.id, ss.snapshot_id, ?1, ?2 FROM stage_sets ss",
                params![vol_id, write_status],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, started_at, completed_at)
                 VALUES (?1, 'full', 'passed', ?2, ?2)",
                params![vol_id, days_ago(days)],
            )
            .unwrap();
        }

        /// #454: the unit's clock is the newest full readback of a volume
        /// that still counts as its copy. Positive control first: with the
        /// second copy sealed, its fresh readback keeps the unit fresh.
        #[test]
        fn a_fresh_readback_of_another_live_copy_keeps_the_unit_fresh() {
            let conn = setup(&[("full", &days_ago(100))]);
            add_copy_verified(&conn, "V-OTHER", "sealed", "completed", 2);
            assert!(verify_age_messages(&conn).is_empty());
        }

        /// #454: a fresh verify of a copy since retired, erased or
        /// quarantined no longer satisfies the unit's clock — its only live
        /// copy is 100 days stale, and the warning says so.
        #[test]
        fn a_fresh_readback_of_a_since_retired_copy_no_longer_satisfies_the_clock() {
            let old = days_ago(100);
            for status in ["retired", "erased"] {
                let conn = setup(&[("full", &old)]);
                add_copy_verified(&conn, "V-GONE", status, "completed", 2);
                assert_eq!(
                    verify_age_messages(&conn),
                    [format!("not verified within 30 days (last: {old})")],
                    "a {status} copy's fresh readback must not count"
                );
            }
            // Quarantine is a medium's observed condition, not a status.
            let conn = setup(&[("full", &old)]);
            add_copy_verified(&conn, "V-BAD", "sealed", "completed", 2);
            conn.execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = 'V-BAD'",
                [],
            )
            .unwrap();
            assert_eq!(
                verify_age_messages(&conn),
                [format!("not verified within 30 days (last: {old})")],
                "a volume with a bad observed condition is no copy"
            );
        }

        /// #454: a readback of a volume whose write of this unit never
        /// completed says nothing about this unit's bytes.
        #[test]
        fn a_fresh_readback_of_a_volume_with_no_completed_write_of_the_unit_does_not_count() {
            let old = days_ago(100);
            let conn = setup(&[("full", &old)]);
            add_copy_verified(&conn, "V-ABORTED", "sealed", "aborted", 2);
            assert_eq!(
                verify_age_messages(&conn),
                [format!("not verified within 30 days (last: {old})")]
            );
        }

        /// ADR-0012 2026-10-07 item 30: a full readback is dated by its
        /// START. A continued one finished yesterday, but its `started_at`
        /// is its oldest checkpoint, 100 days ago, so it reads as 100 days
        /// old: some of its files were last read then. A quick readback
        /// today still does not count (full-only).
        #[test]
        fn a_continued_full_readback_is_as_old_as_its_oldest_checkpoint() {
            let oldest_checkpoint = days_ago(100);
            let conn = setup_dated(&[
                ("full", &oldest_checkpoint, &days_ago(1)),
                ("quick", &days_ago(0), &days_ago(0)),
            ]);
            assert_eq!(
                verify_age_messages(&conn),
                [format!(
                    "not verified within 30 days (last: {oldest_checkpoint})"
                )]
            );
        }
    }

    /// #478 (coordinator fork X26; ADR-0012 item 127): a version spread over
    /// ranges is as freshly read as its least freshly read slice, each slice
    /// as fresh as its newest readback among the eligible volumes holding it.
    mod verify_age_per_slice {
        use super::*;
        use crate::policy::coverage::tests::SpanCatalog;

        fn days_ago(days: i64) -> String {
            (chrono::Utc::now().naive_utc() - chrono::Duration::days(days))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        }

        /// Unit `span` verifying every 30 days, v1 `current` with a 6-slice
        /// set; returns the catalog and the set.
        fn span() -> (SpanCatalog, i64) {
            let c = SpanCatalog::new();
            c.conn
                .execute(
                    "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('monthly', 30)",
                    [],
                )
                .unwrap();
            c.conn
                .execute(
                    "UPDATE units SET archive_set_id = last_insert_rowid() WHERE id = ?1",
                    params![c.unit_id],
                )
                .unwrap();
            let snap = c.version(1, "current");
            let set = c.stage_set(snap, 6);
            (c, set)
        }

        fn read_back(c: &SpanCatalog, volume: i64, days: i64) {
            c.conn
                .execute(
                    "INSERT INTO verification_sessions
                         (volume_id, verify_type, outcome, started_at, completed_at)
                     VALUES (?1, 'full', 'passed', ?2, ?2)",
                    params![volume, days_ago(days)],
                )
                .unwrap();
        }

        fn messages(c: &SpanCatalog) -> Vec<String> {
            let (_violations, warnings) =
                collect_findings(&c.conn, &Config::default(), Some("span")).unwrap();
            warnings
                .into_iter()
                .filter(|f| f.check == "verify_age")
                .map(|f| f.message)
                .collect()
        }

        /// Tape 1 holds slices 1-2, read back two days ago; tape 3 holds 3-6
        /// and was never read back. The version reads never: tape 1's readback
        /// says nothing about the slices on tape 3. Reading tape 3 back makes
        /// it fresh (the positive control), and when tape 3's readback is the
        /// older one, it is the version's date.
        #[test]
        fn a_version_is_as_fresh_as_its_least_freshly_read_range() {
            let (c, set) = span();
            let t1 = c.volume("SPAN-1", None);
            let t3 = c.volume("SPAN-3", None);
            c.range(set, t1, 1, 2, 6);
            c.range(set, t3, 3, 6, 6);
            read_back(&c, t1, 2);
            assert_eq!(
                c.unit_copies(),
                1,
                "precondition: the two ranges are one copy"
            );
            assert_eq!(
                messages(&c),
                ["not verified within 30 days (last: never)"],
                "a fresh range does not speak for the slices on the other tape"
            );

            read_back(&c, t3, 3);
            assert!(messages(&c).is_empty(), "every slice read back recently");

            let (c, set) = span();
            let t1 = c.volume("SPAN-1", None);
            let t3 = c.volume("SPAN-3", None);
            c.range(set, t1, 1, 2, 6);
            c.range(set, t3, 3, 6, 6);
            read_back(&c, t1, 2);
            let old = days_ago(100);
            c.conn
                .execute(
                    "INSERT INTO verification_sessions
                         (volume_id, verify_type, outcome, started_at, completed_at)
                     VALUES (?1, 'full', 'passed', ?2, ?2)",
                    params![t3, old],
                )
                .unwrap();
            assert_eq!(
                messages(&c),
                [format!("not verified within 30 days (last: {old})")],
                "the oldest of each range's newest readback"
            );
        }

        /// Per slice, the NEWEST readback among its holders: a whole copy read
        /// back yesterday covers every slice, whatever the ranges show; and a
        /// range on a retired volume is no holder at all.
        #[test]
        fn a_slice_takes_its_newest_readback_among_eligible_holders() {
            let (c, set) = span();
            let t1 = c.volume("SPAN-1", None);
            let t2 = c.volume("SPAN-2", None);
            let t3 = c.volume("SPAN-3", None);
            c.range(set, t1, 1, 2, 6);
            c.whole(set, 6, t2);
            c.range(set, t3, 3, 6, 6);
            read_back(&c, t2, 1);
            assert!(
                messages(&c).is_empty(),
                "item 93's whole tape speaks for every slice"
            );

            c.conn
                .execute(
                    "UPDATE volumes SET status = 'retired' WHERE id = ?1",
                    params![t2],
                )
                .unwrap();
            read_back(&c, t1, 1);
            assert_eq!(
                messages(&c),
                ["not verified within 30 days (last: never)"],
                "a retired holder's readback counts for nothing; slices 3-6 are unread"
            );
        }
    }

    /// Issue #454 (ADR-0012 2026-10-15 (later) item 67): `volume_verify_age`
    /// judges each volume by its own newest full readback against the
    /// shortest `verify_interval_days` of the units on it, so a fresh home
    /// copy no longer hides an offsite copy nobody has read for years.
    mod volume_verify_age_is_per_volume {
        use super::*;

        fn days_ago(days: i64) -> String {
            (chrono::Utc::now().naive_utc() - chrono::Duration::days(days))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        }

        /// Unit `aged` in an archive set verifying every `interval` days
        /// (`None`: no interval), one current version staged, locations
        /// `home` and `offsite`.
        fn world(interval: Option<i64>) -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('set', ?1)",
                params![interval],
            )
            .unwrap();
            let set_id = conn.last_insert_rowid();
            add_unit(&conn, tid, "aged", set_id);
            conn.execute_batch("INSERT INTO locations (name) VALUES ('home'), ('offsite');")
                .unwrap();
            conn
        }

        /// A unit with one current version, staged once, in `set_id`.
        fn add_unit(conn: &Connection, tid: i64, name: &str, set_id: i64) {
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status, archive_set_id)
                 VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active', ?4)",
                params![format!("u-{name}"), name, tid, set_id],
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
        }

        /// A volume holding a completed write of EVERY staged unit, with an
        /// optional cartridge barcode, an optional place, and one passed
        /// FULL readback `full_days_ago` days old (started when completed).
        fn add_volume(
            conn: &Connection,
            label: &str,
            status: &str,
            place: Option<&str>,
            barcode: Option<&str>,
            full_days_ago: Option<i64>,
        ) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, location_id)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2,
                         (SELECT id FROM locations WHERE name = ?3))",
                params![label, status, place],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT ss.id, ss.snapshot_id, ?1, 'completed' FROM stage_sets ss",
                params![vol_id],
            )
            .unwrap();
            if let Some(b) = barcode {
                conn.execute(
                    "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                     VALUES (?1, 'LTO-6', 2500000000000, 'in_use')",
                    params![b],
                )
                .unwrap();
                let cart = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                    params![cart, vol_id],
                )
                .unwrap();
            }
            if let Some(days) = full_days_ago {
                let at = days_ago(days);
                conn.execute(
                    "INSERT INTO verification_sessions
                         (volume_id, verify_type, outcome, started_at, completed_at)
                     VALUES (?1, 'full', 'passed', ?2, ?2)",
                    params![vol_id, at],
                )
                .unwrap();
            }
        }

        fn warnings_of(conn: &Connection, check: &str) -> Vec<AuditFinding> {
            warnings_with(conn, &Config::default(), check)
        }

        fn warnings_with(conn: &Connection, config: &Config, check: &str) -> Vec<AuditFinding> {
            let (violations, warnings) = collect_findings(conn, config, None).unwrap();
            assert!(
                violations.iter().all(|f| f.check != check),
                "{check} is a warning, never a violation (exit 1, not 2): {violations:?}"
            );
            warnings.into_iter().filter(|f| f.check == check).collect()
        }

        /// A host with no archive sets (home2) takes its interval from
        /// `[defaults] verify_interval_days` (#453), which is 365 days when
        /// the file does not say (ADR-0012 item 75): a 400-day-old volume is
        /// named under the code default, and an explicit value moves the line
        /// either way.
        #[test]
        fn a_unit_with_no_archive_set_takes_the_defaults_interval() {
            let conn = world(None);
            conn.execute("UPDATE units SET archive_set_id = NULL", [])
                .unwrap();
            add_volume(
                &conn,
                "L6-ONLY",
                "sealed",
                Some("home"),
                Some("BC-ONLY"),
                Some(400),
            );
            let found = warnings_of(&conn, "volume_verify_age");
            assert_eq!(found.len(), 1, "the code default of 365 days: {found:?}");
            assert!(found[0].message.contains("365-day"), "{}", found[0].message);

            let mut config = Config::default();
            config.defaults.verify_interval_days = 365;
            let found = warnings_with(&conn, &config, "volume_verify_age");
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].message.contains("365-day"), "{}", found[0].message);
            config.defaults.verify_interval_days = 500;
            assert!(
                warnings_with(&conn, &config, "volume_verify_age").is_empty(),
                "inside the defaults interval"
            );
        }

        /// The acceptance case: a fresh home copy and a two-year-old offsite
        /// copy. The unit's clock (`verify_age`) is satisfied by the home
        /// copy; the offsite VOLUME is named, with its cartridge and place.
        #[test]
        fn a_fresh_home_copy_does_not_hide_a_two_year_old_offsite_copy() {
            let conn = world(Some(30));
            add_volume(
                &conn,
                "L6-HOME",
                "sealed",
                Some("home"),
                Some("BC-HOME"),
                Some(2),
            );
            add_volume(
                &conn,
                "L6-OFF",
                "sealed",
                Some("offsite"),
                Some("BC-OFF"),
                Some(730),
            );

            assert!(
                warnings_of(&conn, "verify_age").is_empty(),
                "the unit's own clock is satisfied by the home copy"
            );
            let found = warnings_of(&conn, "volume_verify_age");
            assert_eq!(found.len(), 1, "{found:?}");
            let f = &found[0];
            assert_eq!(f.unit, "volume:L6-OFF");
            for named in ["\"L6-OFF\"", "BC-OFF", "offsite", "30-day"] {
                assert!(f.message.contains(named), "{named}: {}", f.message);
            }
            assert!(!f.message.contains("L6-HOME") && !f.message.contains("BC-HOME"));
            assert_eq!(f.action, "tapectl volume verify L6-OFF");
        }

        /// Positive control: both volumes inside the interval, nothing.
        #[test]
        fn volumes_inside_the_interval_are_not_named() {
            let conn = world(Some(30));
            add_volume(&conn, "L6-HOME", "sealed", Some("home"), None, Some(2));
            add_volume(&conn, "L6-OFF", "sealed", Some("offsite"), None, Some(29));
            assert!(warnings_of(&conn, "volume_verify_age").is_empty());
        }

        /// A volume never read back is `no_full_verify`'s, named once; a
        /// volume whose only readback was a quick one is the same case.
        #[test]
        fn a_volume_never_read_back_is_named_once_by_no_full_verify() {
            let conn = world(Some(30));
            add_volume(&conn, "L6-NEVER", "sealed", Some("home"), None, None);
            add_volume(&conn, "L6-QUICK", "sealed", Some("home"), None, None);
            conn.execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, started_at, completed_at)
                 VALUES ((SELECT id FROM volumes WHERE label = 'L6-QUICK'),
                         'quick', 'passed', ?1, ?1)",
                params![days_ago(900)],
            )
            .unwrap();

            let (_violations, warnings) =
                collect_findings(&conn, &Config::default(), None).unwrap();
            for label in ["L6-NEVER", "L6-QUICK"] {
                let naming: Vec<&str> = warnings
                    .iter()
                    .filter(|f| f.message.contains(&format!("\"{label}\"")))
                    .map(|f| f.check.as_str())
                    .collect();
                assert_eq!(
                    naming,
                    ["no_full_verify"],
                    "{label}: named once, by that check"
                );
            }
        }

        /// The interval is the SHORTEST among the units on the volume.
        #[test]
        fn the_tightest_unit_on_the_volume_sets_the_interval() {
            let conn = world(Some(365));
            let tid: i64 = conn
                .query_row("SELECT id FROM tenants", [], |r| r.get(0))
                .unwrap();
            conn.execute(
                "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('tight', 30)",
                [],
            )
            .unwrap();
            let tight = conn.last_insert_rowid();
            add_unit(&conn, tid, "tight-unit", tight);
            add_volume(&conn, "L6-ONE", "sealed", Some("home"), None, Some(100));
            let found = warnings_of(&conn, "volume_verify_age");
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].message.contains("30-day"), "{}", found[0].message);

            // Without the 30-day unit the same readback is inside 365.
            let conn = world(Some(365));
            add_volume(&conn, "L6-ONE", "sealed", Some("home"), None, Some(100));
            assert!(warnings_of(&conn, "volume_verify_age").is_empty());
        }

        /// No unit on the volume names an interval: the volume's clock is the
        /// code default, 365 days (ADR-0012 item 75; it used to have no clock
        /// at all). A readback inside it is not named, one past it is.
        #[test]
        fn a_volume_whose_units_have_no_interval_takes_the_code_default() {
            let conn = world(None);
            add_volume(&conn, "L6-OLD", "sealed", Some("home"), None, Some(2000));
            let found = warnings_of(&conn, "volume_verify_age");
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].message.contains("365-day"), "{}", found[0].message);

            let conn = world(None);
            add_volume(&conn, "L6-NEW", "sealed", Some("home"), None, Some(300));
            assert!(warnings_of(&conn, "volume_verify_age").is_empty());
        }

        /// A volume that is not a copy (retired) is not asked about.
        #[test]
        fn a_retired_volume_is_not_named() {
            let conn = world(Some(30));
            add_volume(&conn, "L6-GONE", "retired", Some("home"), None, Some(2000));
            assert!(warnings_of(&conn, "volume_verify_age").is_empty());
        }

        /// A volume with no recorded cartridge or place is still named, and
        /// says so rather than printing nothing.
        #[test]
        fn a_volume_with_no_cartridge_or_place_says_so() {
            let conn = world(Some(30));
            add_volume(&conn, "L6-BARE", "sealed", None, None, Some(400));
            let found = warnings_of(&conn, "volume_verify_age");
            assert_eq!(found.len(), 1);
            assert!(found[0].message.contains("no cartridge recorded"));
            assert!(found[0].message.contains("no place recorded"));
        }

        /// `--json` carries the finding like every other check, as a warning
        /// (exit 1).
        #[test]
        fn the_json_output_carries_it_as_a_warning() {
            let conn = world(Some(30));
            add_volume(
                &conn,
                "L6-OFF",
                "sealed",
                Some("offsite"),
                Some("BC-OFF"),
                Some(730),
            );
            let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
            let exit = if !violations.is_empty() {
                2
            } else if !warnings.is_empty() {
                1
            } else {
                0
            };
            let out = render(&violations, &warnings, exit, false, true, None);
            let json: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            let finding = json["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["check"] == "volume_verify_age")
                .expect("--json carries volume_verify_age");
            assert_eq!(finding["severity"], "warning");
            assert_eq!(finding["unit"], "volume:L6-OFF");
        }
    }

    /// Issue #387 (ADR-0012, 2026-10-06 item 1): a volume sealed by a quick
    /// confirm counts as a copy with none of its bytes read back, and audit
    /// names it until a full verify passes — a quick verify, a failed full
    /// one, or one in progress does not take it off; a quarantined volume
    /// (no longer a copy) and an unsealed one are not named.
    #[test]
    fn audit_names_every_sealed_volume_with_no_full_verify() {
        let conn = crate::db::open_memory().unwrap();
        let vol = |label: &str, status: &str, condition: &str| -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, \
                 capacity_bytes, status, observed_condition)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2, ?3)",
                params![label, status, condition],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let session = |volume_id: i64, verify_type: &str, outcome: &str| {
            conn.execute(
                "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
                 VALUES (?1, ?2, ?3)",
                params![volume_id, verify_type, outcome],
            )
            .unwrap();
        };
        let quick = vol("Q-QUICK", "sealed", "ok");
        session(quick, "quick", "passed");
        let failed = vol("Q-FAILEDFULL", "sealed", "ok");
        session(failed, "quick", "passed");
        session(failed, "full", "failed");
        let none = vol("Q-NONE", "sealed", "ok");
        let _ = none;
        let full = vol("Q-FULL", "sealed", "ok");
        session(full, "quick", "passed");
        session(full, "full", "passed");
        vol("Q-QUAR", "sealed", "quarantined");
        vol("Q-INIT", "initialized", "ok");

        let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        assert!(violations.is_empty(), "{violations:?}");
        let named: Vec<&str> = warnings
            .iter()
            .filter(|f| f.check == "no_full_verify")
            .map(|f| f.action.as_str())
            .collect();
        assert_eq!(
            named,
            vec![
                "tapectl volume verify Q-FAILEDFULL",
                "tapectl volume verify Q-NONE",
                "tapectl volume verify Q-QUICK",
            ]
        );
    }

    /// Issue #308 (ADR-0012, 2026-10-07 item 29): a raised TapeAlert on a
    /// live volume — named directly by its health row, or through the
    /// cartridge a contact (a `drive poll`'s) read — is a WARNING naming the
    /// volume and the flags. Not for retired or quarantined media, not for
    /// an alert a later passed full verify answered, not for a clean
    /// reading; yes for the `initialized` volume an interrupted write left.
    #[test]
    fn audit_warns_of_a_raised_tape_alert_on_a_live_volume() {
        let conn = crate::db::open_memory().unwrap();
        let vol = |label: &str, status: &str, condition: &str| -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, \
                 capacity_bytes, status, observed_condition)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2, ?3)",
                params![label, status, condition],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let raised = "=== page 0x2e ===\nTape alert page (ssc-3) [0x2e]\n  Read warning: 0\n  \
                      Write warning: 0\n  Hard error: 0\n  Media: 1\n";
        let health = |volume_id: i64, alerts: i64, at: &str| {
            conn.execute(
                "INSERT INTO health_logs (volume_id, operation, tape_alerts, raw_log, logged_at)
                 VALUES (?1, 'verify', ?2, ?3, ?4)",
                params![volume_id, alerts, raised, at],
            )
            .unwrap();
        };
        // A passed full readback, by when it STARTED and when it finished:
        // it answers only an alert logged before it began reading.
        let full_verify = |volume_id: i64, started: &str, completed: &str| {
            conn.execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, started_at, completed_at)
                 VALUES (?1, 'full', 'passed', ?2, ?3)",
                params![volume_id, started, completed],
            )
            .unwrap();
        };
        let live = vol("A-LIVE", "sealed", "ok");
        health(live, 1, "2026-10-01 10:00:00");
        let clean = vol("A-CLEAN", "sealed", "ok");
        conn.execute(
            "INSERT INTO health_logs (volume_id, operation, tape_alerts) VALUES (?1, 'verify', 0)",
            params![clean],
        )
        .unwrap();
        let retired = vol("A-RETIRED", "retired", "ok");
        health(retired, 1, "2026-10-01 10:00:00");
        let quarantined = vol("A-QUAR", "sealed", "quarantined");
        health(quarantined, 1, "2026-10-01 10:00:00");
        let init = vol("A-INIT", "initialized", "ok");
        health(init, 1, "2026-10-01 10:00:00");
        let answered = vol("A-ANSWERED", "sealed", "ok");
        health(answered, 1, "2026-10-01 10:00:00");
        full_verify(answered, "2026-10-02 08:00:00", "2026-10-02 10:00:00");
        let after = vol("A-AFTER", "sealed", "ok");
        full_verify(after, "2026-09-01 08:00:00", "2026-09-01 10:00:00");
        health(after, 1, "2026-10-01 10:00:00");
        // The verify's OWN post-readback sweep, logged in the same second
        // its session completed: that verify cannot answer the alert it
        // raised.
        let same = vol("A-SAME", "sealed", "ok");
        full_verify(same, "2026-10-03 08:00:00", "2026-10-03 11:00:00");
        health(same, 1, "2026-10-03 11:00:00");
        // An alert raised while the readback was under way.
        let during = vol("A-DURING", "sealed", "ok");
        full_verify(during, "2026-10-03 08:00:00", "2026-10-03 11:00:00");
        health(during, 1, "2026-10-03 09:30:00");
        // A drive poll's contact names the cartridge, never a volume.
        let cart = vol("A-CART", "sealed", "ok");
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity)
             VALUES ('CART08L6', 'LTO-6', 'SERIAL08', 2500000000000)",
            [],
        )
        .unwrap();
        let cartridge_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
            params![cartridge_id, cart],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridge_contacts (cartridge_id, operation, device)
             VALUES (?1, 'drive poll', '/dev/nst0')",
            params![cartridge_id],
        )
        .unwrap();
        let contact = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO log_page_journal (captured_at, contact_id, device_sg, trigger, page_code,
                                           ok, tool_argv, decoded, tapectl_version)
             VALUES ('2026-10-05 06:30:00', ?1, '/dev/sg0', 'drive poll', 46, 1, '[]',
                     'Tape alert page (ssc-3) [0x2e]\n  Read warning: 0\n  Write warning: 0\n  \
                      Hard error: 0\n  Media: 0\n  Read failure: 1\n', 't')",
            params![contact],
        )
        .unwrap();
        // A drive-only poll (no cartridge): the drive's, not a copy's.
        conn.execute(
            "INSERT INTO cartridge_contacts (operation, device) VALUES ('drive poll', '/dev/nst0')",
            [],
        )
        .unwrap();
        let empty = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO log_page_journal (captured_at, contact_id, device_sg, trigger, page_code,
                                           ok, tool_argv, decoded, tapectl_version)
             VALUES ('2026-10-06 06:30:00', ?1, '/dev/sg0', 'drive poll', 46, 1, '[]',
                     'Tape alert page (ssc-3) [0x2e]\n  Read warning: 1\n', 't')",
            params![empty],
        )
        .unwrap();

        let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        assert!(
            violations.iter().all(|f| f.check != "tape_alert"),
            "a TapeAlert is a warning, never a violation: {violations:?}"
        );
        let found: Vec<(&str, &str)> = warnings
            .iter()
            .filter(|f| f.check == "tape_alert")
            .map(|f| (f.unit.as_str(), f.action.as_str()))
            .collect();
        assert_eq!(
            found,
            vec![
                ("volume:A-AFTER", "tapectl volume verify A-AFTER"),
                ("volume:A-CART", "tapectl volume verify A-CART"),
                ("volume:A-DURING", "tapectl volume verify A-DURING"),
                ("volume:A-INIT", "tapectl volume verify A-INIT"),
                ("volume:A-LIVE", "tapectl volume verify A-LIVE"),
                ("volume:A-SAME", "tapectl volume verify A-SAME"),
            ],
            "{warnings:?}"
        );
        let cart_msg = &warnings
            .iter()
            .find(|f| f.check == "tape_alert" && f.unit == "volume:A-CART")
            .unwrap()
            .message;
        assert!(
            cart_msg.contains("5 Read failure")
                && cart_msg.contains("drive poll")
                && cart_msg.contains("CART08L6")
                && cart_msg.contains("2026-10-05 06:30:00"),
            "names the flag, the contact's command, the cartridge and when: {cart_msg}"
        );
        let live_msg = &warnings
            .iter()
            .find(|f| f.check == "tape_alert" && f.unit == "volume:A-LIVE")
            .unwrap()
            .message;
        assert!(live_msg.contains("4 Media"), "{live_msg}");
    }

    /// Issue #430: a raised "Cleaning required" on a live volume's
    /// cartridge is a WARNING, as every TapeAlert is — never a violation.
    /// T5 (review round 1, ADR-0012 item 347 Q23): it is about the drive,
    /// so it is one finding about the drive, `drive:<serial>` (`unknown` for
    /// a health row with no contact, as here), whose fix is the class's
    /// verdict — "clean the drive" — not a verify of the volume, which is
    /// not named.
    #[test]
    fn audit_warns_of_a_cleaning_alert_and_names_the_action() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, \
             capacity_bytes, status, observed_condition)
             VALUES ('C-LIVE', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 'ok')",
            [],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        // Flag n is the page's n-th flag line; flag 20 is "Cleaning required".
        let mut raw_log = String::from("=== page 0x2e ===\n");
        for n in 1..=63 {
            let name = if n == 20 {
                "Cleaning required".to_string()
            } else {
                format!("Flag {n}")
            };
            raw_log.push_str(&format!("  {name}: {}\n", u8::from(n == 20)));
        }
        conn.execute(
            "INSERT INTO health_logs (volume_id, operation, tape_alerts, raw_log, logged_at)
             VALUES (?1, 'verify', 1, ?2, '2026-10-01 10:00:00')",
            params![volume_id, raw_log],
        )
        .unwrap();

        let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        assert!(
            violations.iter().all(|f| f.check != "tape_alert"),
            "a cleaning alert is a warning, never a violation: {violations:?}"
        );
        let found: Vec<&AuditFinding> = warnings
            .iter()
            .filter(|f| f.check == "tape_alert")
            .collect();
        assert_eq!(found.len(), 1, "{warnings:?}");
        assert_eq!(found[0].unit, "drive:unknown");
        // Finding U6: no drive is named, so no recorded cleaning can answer
        // it, and the verify is what clears it.
        assert_eq!(
            found[0].action,
            format!("clean the drive: nothing is wrong with the data; {VERIFY_CLEARS_IT}")
        );
        assert!(
            found[0].message.contains("20 Cleaning required"),
            "{}",
            found[0].message
        );
    }

    /// T5 (review round 1, ADR-0012 item 347 Q23): a drive finding's
    /// subject, `drive:<serial>`, is not a unit, so two drives that share a
    /// fix are not called "2 units" in the action plan. Positive control:
    /// two units still are.
    #[test]
    fn t5_drives_sharing_a_fix_are_not_called_units() {
        assert_eq!(
            subjects_phrase(&["drive:HUJ808A5L4", "drive:unknown"]),
            "drive:HUJ808A5L4, drive:unknown"
        );
        assert_eq!(
            subjects_phrase(&["photos", "music"]),
            "2 units: photos, music"
        );
    }

    /// T5 (review round 1, ADR-0012 item 347 Q23): one sighting with a
    /// medium flag, a cleaning flag and a drive flag, on a cartridge holding
    /// two live volumes, read in drive HUJ808A5L4. The medium flag stays a
    /// finding about each volume, fixed by its verify; the cleaning and
    /// drive flags are ONE finding about the drive, whatever the volumes,
    /// whose fix is the class verdicts, worst first. Still warnings.
    #[test]
    fn t5_drive_and_cleaning_flags_are_one_finding_about_the_drive() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO drives (serial, vendor, model) VALUES ('HUJ808A5L4', 'HP', 'Ultrium 6')",
            [],
        )
        .unwrap();
        let drive = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity)
             VALUES ('CART08L6', 'LTO-6', 'SERIAL08', 2500000000000)",
            [],
        )
        .unwrap();
        let cartridge = conn.last_insert_rowid();
        crate::db::allow_two_open_mounts(&conn);
        for label in ["T5-A", "T5-B"] {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, \
                 capacity_bytes, status, observed_condition)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 'ok')",
                params![label],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cartridge, conn.last_insert_rowid()],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO cartridge_contacts (cartridge_id, drive_id, operation, device)
             VALUES (?1, ?2, 'drive poll', '/dev/nst0')",
            params![cartridge, drive],
        )
        .unwrap();
        let contact = conn.last_insert_rowid();
        let mut decoded = String::from("Tape alert page (ssc-3) [0x2e]\n");
        for n in 1..=64u8 {
            let name = match n {
                4 => "Media".to_string(),
                20 => "Cleaning required".to_string(),
                36 => "Drive temperature".to_string(),
                _ => format!("Flag {n}"),
            };
            decoded.push_str(&format!(
                "  {name}: {}\n",
                u8::from(matches!(n, 4 | 20 | 36))
            ));
        }
        conn.execute(
            "INSERT INTO log_page_journal (captured_at, contact_id, device_sg, trigger, page_code,
                                           ok, tool_argv, decoded, tapectl_version)
             VALUES ('2026-10-05 06:30:00', ?1, '/dev/sg0', 'drive poll', 46, 1, '[]', ?2, 't')",
            params![contact, decoded],
        )
        .unwrap();

        let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        assert!(violations.iter().all(|f| f.check != "tape_alert"));
        let found: Vec<&AuditFinding> = warnings
            .iter()
            .filter(|f| f.check == "tape_alert")
            .collect();
        let units: Vec<&str> = found.iter().map(|f| f.unit.as_str()).collect();
        assert_eq!(
            units,
            ["drive:HUJ808A5L4", "volume:T5-A", "volume:T5-B"],
            "{found:#?}"
        );
        for v in &found[1..] {
            assert!(v.message.contains("4 Media"), "{}", v.message);
            assert!(
                !v.message.contains("Cleaning") && !v.message.contains("Drive temperature"),
                "{}",
                v.message
            );
            assert!(
                v.action.starts_with("tapectl volume verify T5-"),
                "{}",
                v.action
            );
        }
        let d = found[0];
        assert!(
            d.message.contains("20 Cleaning required")
                && d.message.contains("36 Drive temperature")
                && d.message.contains("CART08L6")
                && !d.message.contains("4 Media"),
            "{}",
            d.message
        );
        assert_eq!(
            d.action,
            format!(
                "{}; {}; {CLEANING_CLEARS}; {VERIFY_CLEARS_THE_REST}",
                crate::tape::alert_flags::AlertClass::Drive.verdict(),
                crate::tape::alert_flags::AlertClass::Cleaning.verdict()
            )
        );
    }

    /// Q36's catalog: drives `HUJ808A5L4` and `OTHER0001`, one live volume
    /// `Q36-A` on cartridge `CART08L6` with a passed full verify from before
    /// the sighting (so no other check speaks), and one `drive poll` contact
    /// in `HUJ808A5L4` whose page 0x2E, read at 2026-10-05 06:30:00, raised
    /// `flags`. Returns the catalog and the two drives' ids.
    fn q36_catalog(flags: &[u8]) -> (Connection, i64, i64) {
        let conn = crate::db::open_memory().unwrap();
        let drive = |serial: &str| -> i64 {
            conn.execute("INSERT INTO drives (serial) VALUES (?1)", params![serial])
                .unwrap();
            conn.last_insert_rowid()
        };
        let (a, b) = (drive("HUJ808A5L4"), drive("OTHER0001"));
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity)
             VALUES ('CART08L6', 'LTO-6', 'SERIAL08', 2500000000000)",
            [],
        )
        .unwrap();
        let cartridge = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, \
             capacity_bytes, status, observed_condition)
             VALUES ('Q36-A', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 'ok')",
            [],
        )
        .unwrap();
        let volume = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
            params![cartridge, volume],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions
                 (volume_id, verify_type, outcome, started_at, completed_at)
             VALUES (?1, 'full', 'passed', '2026-09-01 08:00:00', '2026-09-01 10:00:00')",
            params![volume],
        )
        .unwrap();
        // An heir kit and a drill, so the archive-wide checks a sealed
        // volume wakes (`escrow_kit_missing`, `drill_age`) say nothing and
        // audit's exit code is the tape_alert check's alone.
        conn.execute(
            "INSERT INTO events (entity_type, entity_id, action) \
             VALUES ('escrow', 0, 'escrow_kit_generated')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO drills (volume_id) VALUES (?1)",
            params![volume],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridge_contacts (cartridge_id, drive_id, operation, device)
             VALUES (?1, ?2, 'drive poll', '/dev/nst0')",
            params![cartridge, a],
        )
        .unwrap();
        let contact = conn.last_insert_rowid();
        let mut decoded = String::from("Tape alert page (ssc-3) [0x2e]\n");
        for n in 1..=64u8 {
            let name = match n {
                4 => "Media".to_string(),
                20 => "Cleaning required".to_string(),
                21 => "Cleaning requested".to_string(),
                36 => "Drive temperature".to_string(),
                _ => format!("Flag {n}"),
            };
            decoded.push_str(&format!("  {name}: {}\n", u8::from(flags.contains(&n))));
        }
        conn.execute(
            "INSERT INTO log_page_journal (captured_at, contact_id, device_sg, trigger, page_code,
                                           ok, tool_argv, decoded, tapectl_version)
             VALUES ('2026-10-05 06:30:00', ?1, '/dev/sg0', 'drive poll', 46, 1, '[]', ?2, 't')",
            params![contact, decoded],
        )
        .unwrap();
        (conn, a, b)
    }

    /// Record a cleaning of drive `id` the way `drive cleaned` does
    /// (`tape::cleaning::record`), dated `at`.
    fn q36_cleaned(conn: &Connection, id: i64, serial: &str, at: &str) {
        let event =
            crate::tape::cleaning::record(conn, id, serial, "/dev/nst0", None, Some("flag"))
                .unwrap();
        conn.execute(
            "UPDATE events SET timestamp = ?1 WHERE id = ?2",
            params![at, event],
        )
        .unwrap();
    }

    /// The `tape_alert` findings, as `(unit, action)`.
    fn q36_found(conn: &Connection) -> Vec<(String, String)> {
        let (violations, warnings) = collect_findings(conn, &Config::default(), None).unwrap();
        assert!(violations.iter().all(|f| f.check != "tape_alert"));
        warnings
            .into_iter()
            .filter(|f| f.check == "tape_alert")
            .map(|f| (f.unit, f.action))
            .collect()
    }

    /// Q36 (ADR-0012 item 349): a `drive cleaned` event for the drive, at
    /// or after the sighting, answers that drive's flags 20 and 21 (Q45), so
    /// the drive finding no longer reports them, and audit, with nothing
    /// else to say, exits 0. Positive control: the same catalog before the
    /// cleaning is recorded warns (exit 1). A cleaning in the sighting's own
    /// second is "at" it, and answers it.
    #[test]
    fn q36_a_later_cleaning_of_the_drive_answers_its_cleaning_flags() {
        for at in ["2026-10-06 09:00:00", "2026-10-05 06:30:00"] {
            let (conn, a, _) = q36_catalog(&[20, 21]);
            assert_eq!(
                q36_found(&conn),
                [(
                    "drive:HUJ808A5L4".to_string(),
                    format!(
                        "{}; {CLEANING_CLEARS}",
                        crate::tape::alert_flags::AlertClass::Cleaning.verdict()
                    )
                )],
                "positive control: unanswered, it warns"
            );
            assert_eq!(
                run(
                    &conn,
                    &Config::default(),
                    NO_KEYS.as_ref(),
                    None,
                    false,
                    true
                )
                .unwrap(),
                1
            );
            q36_cleaned(&conn, a, "HUJ808A5L4", at);
            assert_eq!(q36_found(&conn), [], "cleaned at {at}");
            assert_eq!(
                run(
                    &conn,
                    &Config::default(),
                    NO_KEYS.as_ref(),
                    None,
                    false,
                    true
                )
                .unwrap(),
                0
            );
        }
    }

    /// Finding U6 (round 2; items 349 Q36 and 350 Q45, ruled Q14): a drive
    /// finding's action says what clears it, as a volume finding's does (its
    /// `tapectl volume verify <label>`). Flags 20 and 21 clear when a
    /// cleaning is recorded, so their action names `tapectl drive cleaned`,
    /// as `drive poll`'s cleaning line does; a cleaning without it left the
    /// warning in place the next week. Any other drive or cleaning flag
    /// clears by the volumes' passed full verify. Each command named parses.
    #[test]
    fn u6_a_drive_findings_action_names_what_clears_it() {
        let action_of = |flags: &[u8]| {
            let (conn, _, _) = q36_catalog(flags);
            let found = q36_found(&conn);
            assert_eq!(found[0].0, "drive:HUJ808A5L4", "{found:?}");
            found[0].1.clone()
        };
        let cleaning = action_of(&[20]);
        crate::cli::remedy_commands::assert_names_parsing_commands(
            &cleaning,
            &[],
            &["tapectl drive cleaned"],
        );
        assert!(
            cleaning.contains(
                "insert a cleaning cartridge, then record it with `tapectl drive cleaned`"
            ),
            "worded as `drive poll`'s line: {cleaning}"
        );
        assert!(!cleaning.contains("volume verify"), "{cleaning}");
        let drive = action_of(&[36]);
        crate::cli::remedy_commands::assert_names_parsing_commands(
            &drive,
            &[("<label>", "Q36-A")],
            &["tapectl volume verify Q36-A"],
        );
        assert!(!drive.contains("drive cleaned"), "{drive}");
        let both = action_of(&[20, 36]);
        crate::cli::remedy_commands::assert_names_parsing_commands(
            &both,
            &[("<label>", "Q36-A")],
            &["tapectl drive cleaned", "tapectl volume verify Q36-A"],
        );
    }

    /// Q36: a cleaning BEFORE the sighting, or a cleaning of ANOTHER drive,
    /// does not answer it.
    #[test]
    fn q36_an_earlier_cleaning_or_another_drives_does_not_answer() {
        let (conn, a, b) = q36_catalog(&[20]);
        q36_cleaned(&conn, a, "HUJ808A5L4", "2026-10-05 06:29:59");
        q36_cleaned(&conn, b, "OTHER0001", "2026-10-06 09:00:00");
        assert_eq!(
            q36_found(&conn),
            [(
                "drive:HUJ808A5L4".to_string(),
                format!(
                    "{}; {CLEANING_CLEARS}",
                    crate::tape::alert_flags::AlertClass::Cleaning.verdict()
                )
            )]
        );
    }

    /// Q36: a drive-failure flag keeps the verify rule: a later cleaning
    /// answers the cleaning flag beside it, never it, and the medium flag
    /// stays the volume's. The message no longer names the answered flag.
    #[test]
    fn q36_a_cleaning_does_not_answer_a_drive_or_medium_flag() {
        let (conn, a, _) = q36_catalog(&[4, 20, 36]);
        q36_cleaned(&conn, a, "HUJ808A5L4", "2026-10-06 09:00:00");
        assert_eq!(
            q36_found(&conn),
            [
                (
                    "drive:HUJ808A5L4".to_string(),
                    format!(
                        "{}; {VERIFY_CLEARS_IT}",
                        crate::tape::alert_flags::AlertClass::Drive.verdict()
                    )
                ),
                (
                    "volume:Q36-A".to_string(),
                    "tapectl volume verify Q36-A".to_string()
                ),
            ]
        );
        let (_, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        let drive = warnings
            .iter()
            .find(|f| f.unit == "drive:HUJ808A5L4")
            .unwrap();
        assert!(
            drive.message.contains("36 Drive temperature") && !drive.message.contains("Cleaning"),
            "{}",
            drive.message
        );
    }

    /// Q45 (ADR-0012 item 350, narrowing Q36): flags 22 (expired cleaning
    /// media) and 23 (invalid cleaning tape) are raised when a cleaning did
    /// NOT happen, so a later recorded cleaning of the same drive does not
    /// answer them: each keeps its drive finding, with its own action.
    /// Positive control: before the cleaning, the same finding is there.
    #[test]
    fn q45_a_cleaning_does_not_answer_expired_or_invalid_cleaning_media() {
        for code in [22u8, 23] {
            let want = [(
                "drive:HUJ808A5L4".to_string(),
                format!(
                    "{}; {VERIFY_CLEARS_IT}",
                    crate::tape::alert_flags::cleaning_action(u16::from(code)).unwrap()
                ),
            )];
            let (conn, a, _) = q36_catalog(&[code]);
            assert_eq!(q36_found(&conn), want, "positive control: flag {code}");
            q36_cleaned(&conn, a, "HUJ808A5L4", "2026-10-06 09:00:00");
            assert_eq!(q36_found(&conn), want, "flag {code} after a cleaning");
            assert_eq!(
                run(
                    &conn,
                    &Config::default(),
                    NO_KEYS.as_ref(),
                    None,
                    false,
                    true
                )
                .unwrap(),
                1,
                "flag {code}: audit still warns"
            );
        }
    }

    /// Q45: a sighting of 20 and 22 followed by a cleaning keeps 22 only:
    /// the cleaning answers the request to clean, never the spent cleaning
    /// cartridge beside it.
    #[test]
    fn q45_a_cleaning_answers_20_and_keeps_22_beside_it() {
        let (conn, a, _) = q36_catalog(&[20, 22]);
        q36_cleaned(&conn, a, "HUJ808A5L4", "2026-10-06 09:00:00");
        assert_eq!(
            q36_found(&conn),
            [(
                "drive:HUJ808A5L4".to_string(),
                format!(
                    "{}; {VERIFY_CLEARS_IT}",
                    crate::tape::alert_flags::cleaning_action(0x16).unwrap()
                )
            )]
        );
        let (_, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();
        let drive = warnings
            .iter()
            .find(|f| f.unit == "drive:HUJ808A5L4")
            .unwrap();
        assert!(
            drive.message.contains("about itself — 22 ")
                && !drive.message.contains("Cleaning required"),
            "{}",
            drive.message
        );
    }

    /// Issue #138 / C4 architecture review: `CHECKS` is now the scope table
    /// that used to be a comment above `collect_findings`. These tests pin
    /// the table's shape and the runner's use of it, independent of any
    /// single check's own fixtures above.
    mod checks_table {
        use super::*;

        /// The 30 distinct `check` name literals this file's findings can
        /// carry (grep-verified against every `check: "..."` / `check ==
        /// "..."` in this file, non-test code). Every `CHECKS` row name
        /// must be one of these, and every one of these must be covered by
        /// exactly one row, with two documented exceptions.
        const KNOWN_CHECK_NAMES: &[&str] = &[
            "policy_unresolvable",
            "copy_count",
            "warehouse_copies",
            "location_presence",
            "location_count",
            "verify_age",
            "escrow_coverage",
            "no_archive",
            "dirty",
            "encryption",
            "tenancy",
            "compaction_candidate",
            "escrow_kit_missing",
            "escrow_kit_stale",
            "escrow_identity_mismatch",
            "read_error_trend",
            "no_full_verify",
            "volume_verify_age",
            "tape_alert",
            "collection_unsynced",
            "completed_past_ending",
            "completed_without_every_slice",
            "range_written_past_ending",
            "range_not_one_run",
            "range_without_written_slice",
            "span_in_progress",
            "released_unwritten",
            "source_missing",
            "last_verify_failed",
            "version_conflict",
            "catalog_imported",
            "key_files",
        ];

        #[test]
        fn every_check_name_in_the_file_is_a_table_row_exactly_once() {
            let names: Vec<&str> = CHECKS.iter().map(|c| c.name).collect();

            let mut sorted = names.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(
                sorted.len(),
                names.len(),
                "duplicate name in CHECKS: {names:?}"
            );

            // 10 per-unit checks + 11 archive-wide checks (#534 added
            // `collection_unsynced`, #548 `drill_age`). `policy_unresolvable`
            // is not one of them (see below), `escrow_kit_missing`/
            // `escrow_kit_stale` share one row, and so do
            // `completed_past_ending` (#420) and the
            // four range invariants (#478, X27).
            assert_eq!(
                names.len(),
                26,
                "expected 11 per-unit + 15 archive-wide CHECKS rows, got: {names:?}"
            );

            for &known in KNOWN_CHECK_NAMES {
                let canonical = match known {
                    // Emitted by the runner itself when `policy::resolve`
                    // fails, in place of running any `CHECKS` row for that
                    // unit (see `collect_findings`) — never a row.
                    "policy_unresolvable" => continue,
                    // Two mutually exclusive outcomes of the single
                    // `escrow_kit` archive row: one function,
                    // `escrow_kit_findings`, returns whichever finding
                    // applies (or none) — never both.
                    "escrow_kit_missing" | "escrow_kit_stale" => "escrow_kit",
                    // The two invariants of a short-sealed volume's rows,
                    // and the four of a range (#478, X27): one `short_seal`
                    // row, one statement (#420).
                    "completed_past_ending"
                    | "completed_without_every_slice"
                    | "range_written_past_ending"
                    | "range_not_one_run"
                    | "range_without_written_slice" => "short_seal",
                    // Review 15 Q5 (B7-1): the dirty scan's verdict on a
                    // clean unit, emitted by the `dirty` row.
                    "released_unwritten" => "dirty",
                    other => other,
                };
                assert!(
                    names.contains(&canonical),
                    "known check `{known}` (row `{canonical}`) is missing from CHECKS: {names:?}"
                );
            }
        }

        /// The #138 property, now enforced as data instead of documented as
        /// prose: every per-unit check except `dirty` covers `tape_only`
        /// and `missing` alongside `active`; `dirty` covers only `active`;
        /// and every status named is one the live schema permits (issue
        /// #362: this used to say "nothing ever covers `retired`", a status
        /// migration 026 dropped).
        #[test]
        fn per_unit_scope_is_data_not_prose() {
            let legal = crate::db::live_status_check("units");
            let mut saw_per_unit = 0;
            for check in CHECKS {
                if let Scope::PerUnit { statuses, .. } = &check.scope {
                    saw_per_unit += 1;
                    assert!(
                        statuses.iter().all(|s| legal.iter().any(|l| l == s)),
                        "`{}` names a unit status the schema does not have: {statuses:?}",
                        check.name
                    );
                    if check.name == "dirty" {
                        assert_eq!(
                            *statuses,
                            &["active"],
                            "`dirty` must be scoped to exactly `[\"active\"]`"
                        );
                    } else {
                        assert!(
                            statuses.contains(&"tape_only") && statuses.contains(&"missing"),
                            "`{}` must audit tape_only and missing units (issue #138): {statuses:?}",
                            check.name
                        );
                    }
                }
            }
            assert_eq!(saw_per_unit, 11, "expected 11 PerUnit rows in CHECKS");
        }

        /// Issue #105 / ADR-behaviour: a unit whose policy will not resolve
        /// gets exactly one finding (`policy_unresolvable`) and no others —
        /// every other per-unit check is skipped for it, not merely the
        /// policy-dependent ones. Unlike the `unresolvable_via_dotfile_*`
        /// fixtures above, this unit also carries a sealed, unencrypted
        /// stage set that WOULD trigger `copy_count` (1 volume < default
        /// min_copies 2) and `encryption` if policy resolved — so this is a
        /// real negative control, not a fixture with nothing else to find.
        #[test]
        fn the_runner_skips_a_unit_whose_policy_will_not_resolve() {
            let root = tempfile::TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();

            let dir = root.path().join("bad_policy_multi");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(".tapectl-unit.toml"),
                "[policy\nnot valid toml = = =\n",
            )
            .unwrap();

            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
                 VALUES ('u-bad-multi', 'bad-policy-multi', ?1, ?2, 'mtime_size', 1, 'active')",
                params![tid, dir.to_string_lossy().to_string()],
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
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted)
                 VALUES (?1, 'staged', 524288, 0)",
                params![snap_id],
            )
            .unwrap();
            let stage_set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('BADMULTI-VOL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, vol_id],
            )
            .unwrap();

            let (violations, warnings) = collect_findings(&conn, &Config::default(), None).unwrap();

            assert_eq!(
                violations.len(),
                1,
                "this fixture has exactly one unit, so exactly one finding \
                 (policy_unresolvable) is expected total: {violations:?}"
            );
            assert_eq!(violations[0].unit, "bad-policy-multi");
            assert_eq!(violations[0].check, "policy_unresolvable");

            assert!(
                warnings.iter().all(|f| f.unit != "bad-policy-multi"),
                "no warning may be attributed to a unit whose policy did not resolve: {warnings:?}"
            );
        }

        /// The runner's execution order — outer loop over units in
        /// selection order, inner loop over `CHECKS` in table order, then
        /// archive-wide checks in table order — must be exactly what
        /// `CHECKS`'s own order says. This fixture puts every firing
        /// per-unit check on a SINGLE unit (mixing units would make the
        /// global order unit-major-then-check-minor, not pure table order)
        /// plus one archive-wide check on a volume of that same unit.
        #[test]
        fn findings_order_is_table_order() {
            const ESCROW_KEY: &str = "age1escrowescrowescrow";
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            crate::db::queries::insert_escrow_key(
                &conn, tid, "escrow", ESCROW_KEY, ESCROW_KEY, None,
            )
            .unwrap();

            // Unit under test: one sealed, UNENCRYPTED volume with a
            // recipient list that does not include the escrow key.
            // Triggers copy_count (V, 2 < min_copies 3 -- the second copy
            // is ORDVOL-COMPACT below) and
            // encryption (V, unencrypted on an in-service volume): both
            // scope to the CURRENT snapshot only.
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('uuid-order', 'order-test', ?1, 'mtime_size', 1, 'active')",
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
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted)
                 VALUES (?1, 'staged', 524288, 0)",
                params![snap_id],
            )
            .unwrap();
            let stage_set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('ORDVOL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, vol_id],
            )
            .unwrap();

            // An older, RECLAIMABLE snapshot for the SAME unit, encrypted,
            // with a recipient list that does not include the escrow key.
            // `escrow_coverage`'s underlying query
            // (`policy::escrow::stage_set_coverage`) has no snapshot-status
            // filter, so this fires escrow_coverage (W) without adding a
            // second CURRENT-snapshot volume that would push copy_count to
            // 2 and silence that violation, and without being encrypted=0
            // itself — `Volumes::InService` already excludes `encrypted =
            // 0` stage sets from escrow coverage (the `encryption`
            // violation above already owns that fact).
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 0, 'full', 'reclaimable', '/src-old')",
                params![unit_id],
            )
            .unwrap();
            let old_snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
                 VALUES (?1, 'staged', 524288, 1, ?2)",
                params![old_snap_id, r#"["age1alice","age1operator"]"#],
            )
            .unwrap();
            let old_stage_set_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('ORDVOL-ESCROW', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let old_vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![old_stage_set_id, old_snap_id, old_vol_id],
            )
            .unwrap();

            // The archive-wide `compaction_candidate` check needs a sealed
            // volume at 10% utilization. It holds this same unit's data
            // (issue #362: it used to hang off a second, `retired` unit,
            // "excluded from the per-unit loop entirely", and `retired` is
            // no longer a status): 100 B of the current v1 and 900 B of the
            // reclaimable v0. Both stage sets name the escrow key, so
            // neither `encryption` nor `escrow_coverage` gains a finding;
            // it is v1's second copy, which is why `min_copies` is 3 below.
            // Issue #353: utilization is live data over the archive data
            // written (never `bytes_written`), and a volume with nothing
            // reclaimable is never a candidate -- hence the dead 900 B.
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, bytes_written, status)
                 VALUES ('ORDVOL-COMPACT', 'lto', 'lto0', 'LTO-6', 1000000, 1000, 'sealed')",
                [],
            )
            .unwrap();
            let compact_vol_id = conn.last_insert_rowid();
            for (snapshot, bytes) in [(snap_id, 100_i64), (old_snap_id, 900)] {
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, encrypted, key_fingerprints)
                     VALUES (?1, 'staged', 524288, 1, ?2)",
                    params![snapshot, format!(r#"["{ESCROW_KEY}"]"#)],
                )
                .unwrap();
                let set_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
                     VALUES (?1, 0, ?2, ?2, 'p', 'e')",
                    params![set_id, bytes],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![set_id, snapshot, compact_vol_id],
                )
                .unwrap();
            }

            let mut config = Config::default();
            config.defaults.min_copies = 3;
            let (violations, warnings) = collect_findings(&conn, &config, None).unwrap();

            let index_of = |name: &str| -> usize {
                let canonical = match name {
                    "escrow_kit_missing" | "escrow_kit_stale" => "escrow_kit",
                    // The two invariants of a short-sealed volume's rows,
                    // and the four of a range (#478, X27): one `short_seal`
                    // row, one statement (#420).
                    "completed_past_ending"
                    | "completed_without_every_slice"
                    | "range_written_past_ending"
                    | "range_not_one_run"
                    | "range_without_written_slice" => "short_seal",
                    // Review 15 Q5 (B7-1): the dirty scan's verdict on a
                    // clean unit, emitted by the `dirty` row.
                    "released_unwritten" => "dirty",
                    other => other,
                };
                CHECKS
                    .iter()
                    .position(|c| c.name == canonical)
                    .unwrap_or_else(|| panic!("finding `{name}` has no CHECKS row"))
            };

            // Fixture guards: every check this test is actually about must
            // have really fired, or the ordering assertions below prove
            // nothing.
            assert!(
                violations
                    .iter()
                    .any(|f| f.check == "copy_count" && f.unit == "order-test"),
                "fixture guard (copy_count): {violations:?}"
            );
            assert!(
                violations
                    .iter()
                    .any(|f| f.check == "encryption" && f.unit == "order-test"),
                "fixture guard (encryption): {violations:?}"
            );
            assert!(
                warnings
                    .iter()
                    .any(|f| f.check == "escrow_coverage" && f.unit == "order-test"),
                "fixture guard (escrow_coverage): {warnings:?}"
            );
            assert!(
                warnings.iter().any(|f| f.check == "compaction_candidate"),
                "fixture guard (compaction_candidate): {warnings:?}"
            );

            let violation_indices: Vec<usize> =
                violations.iter().map(|f| index_of(&f.check)).collect();
            assert!(
                violation_indices.windows(2).all(|w| w[0] <= w[1]),
                "violations are not in CHECKS order: {violations:?} -> {violation_indices:?}"
            );

            let warning_indices: Vec<usize> = warnings.iter().map(|f| index_of(&f.check)).collect();
            assert!(
                warning_indices.windows(2).all(|w| w[0] <= w[1]),
                "warnings are not in CHECKS order: {warnings:?} -> {warning_indices:?}"
            );

            let per_unit_max = CHECKS
                .iter()
                .enumerate()
                .filter(|(_, c)| matches!(c.scope, Scope::PerUnit { .. }))
                .map(|(i, _)| i)
                .max()
                .expect("at least one PerUnit row exists");
            assert!(
                warning_indices.iter().any(|&i| i > per_unit_max),
                "the archive-wide compaction_candidate warning must come after every \
                 per-unit warning: {warning_indices:?}"
            );
        }
    }

    /// Issue #421 (ADR-0012 2026-10-06 item 12): `audit` flags a cartridge
    /// whose corrected read errors per GiB climb verify over verify, names
    /// the trend and the remedy, and only that cartridge. Two cartridges,
    /// each verified twice through the journal route `volume verify` uses
    /// (`read_errors::record_for_verify` on a contact's journalled page
    /// 0x03): C-RISE goes 1 -> 5 per GiB, C-FLAT goes 1 -> 1.5. At the
    /// default factor only C-RISE is flagged; at a factor of 10 neither is
    /// (the positive control for the factor being what decides).
    mod read_error_trend {
        use super::*;
        use crate::tape::read_errors;

        #[test]
        fn a_cartridge_whose_corrected_error_rate_climbs_is_flagged() {
            let conn = crate::db::open_memory().unwrap();
            read_errors::tests::seed_verifies(&conn, "C-RISE", &[1, 5]);
            read_errors::tests::seed_verifies(&conn, "C-FLAT", &[2, 3]);

            let findings =
                read_error_trend_findings(&conn, read_errors::DEFAULT_RISE_FACTOR).unwrap();
            assert_eq!(findings.len(), 1, "only the climbing one: {findings:?}");
            let f = &findings[0];
            assert_eq!(f.unit, "cartridge:C-RISE");
            assert_eq!(f.check, "read_error_trend");
            assert!(
                f.message.contains("rose from 1.000 to 5.000")
                    && f.message
                        .contains("1.000 -> 5.000 corrected/GiB over 2 verifies"),
                "the trend is shown: {}",
                f.message
            );
            assert!(
                f.message.contains("read_error_rise_factor"),
                "{}",
                f.message
            );
            assert!(
                f.action
                    .contains("volume read-slices <UNIT> --from V-C-RISE"),
                "{}",
                f.action
            );

            // The factor decides: at 10x nothing climbs past it.
            assert!(read_error_trend_findings(&conn, 10.0).unwrap().is_empty());

            // And it is a warning in the full audit, through `[health]`.
            let mut config = Config::default();
            let (_, warnings) = collect_findings(&conn, &config, None).unwrap();
            assert!(
                warnings.iter().any(|w| w.check == "read_error_trend"),
                "{warnings:?}"
            );
            config.health = Some(crate::config::HealthConfig {
                read_error_rise_factor: 10.0,
            });
            let (_, warnings) = collect_findings(&conn, &config, None).unwrap();
            assert!(
                !warnings.iter().any(|w| w.check == "read_error_trend"),
                "{warnings:?}"
            );
        }

        /// #468 item 4: the remedy names a write of a NEW volume, and
        /// `volume write <label>` alone is `VolumeNotFound` for a label no
        /// `volume init` made. Every command the action names is parsed by
        /// the CLI's own definition (placeholders filled in), and the
        /// bare write is not among them.
        #[test]
        fn the_remedy_names_commands_the_cli_accepts() {
            use clap::Parser;
            let conn = crate::db::open_memory().unwrap();
            read_errors::tests::seed_verifies(&conn, "C-RISE", &[1, 5]);
            let findings =
                read_error_trend_findings(&conn, read_errors::DEFAULT_RISE_FACTOR).unwrap();
            let action = &findings[0].action;

            for command in [
                "tapectl volume read-slices <UNIT> --from V-C-RISE",
                "tapectl volume write <NEW_LABEL> --init",
                "tapectl volume init <NEW_LABEL>",
            ] {
                assert!(action.contains(command), "{command:?} is not in: {action}");
                let argv: Vec<String> = command
                    .replace("<UNIT>", "photos")
                    .replace("<NEW_LABEL>", "L6-0009")
                    .split_whitespace()
                    .map(String::from)
                    .collect();
                crate::cli::Cli::try_parse_from(&argv)
                    .unwrap_or_else(|e| panic!("{command:?} is not a command line: {e}"));
            }
            assert_eq!(
                action.matches("volume write <NEW_LABEL>").count(),
                action.matches("volume write <NEW_LABEL> --init").count(),
                "every write of the new label carries --init: {action}"
            );
        }

        /// T6 (review round 1, ADR-0012 item 347 Q23): a rise between
        /// verifies on two different drives is still a warning (the same
        /// check, the same exit), but its action is a verify again in the
        /// first drive — a command the CLI accepts — not a copy to a fresh
        /// cartridge.
        #[test]
        fn t6_a_rise_across_drives_asks_for_a_verify_in_the_first_drive() {
            use clap::Parser;
            let conn = crate::db::open_memory().unwrap();
            read_errors::tests::seed_verifies(&conn, "C-RISE", &[1, 5]);
            conn.execute(
                "UPDATE events SET details = json_set(details, '$.drive_serial', 'LENT-1')
                  WHERE id = (SELECT MAX(id) FROM events WHERE action = ?1)",
                [read_errors::EVENT_ACTION],
            )
            .unwrap();
            let findings =
                read_error_trend_findings(&conn, read_errors::DEFAULT_RISE_FACTOR).unwrap();
            assert_eq!(findings.len(), 1, "{findings:?}");
            let f = &findings[0];
            assert_eq!(f.check, "read_error_trend");
            assert!(
                f.message.contains("SEED-HP") && f.message.contains("LENT-1"),
                "{}",
                f.message
            );
            assert!(
                f.action.contains("SEED-HP")
                    && f.action.contains("tapectl volume verify V-C-RISE")
                    && !f.action.contains("read-slices"),
                "{}",
                f.action
            );
            let argv: Vec<&str> = "tapectl volume verify V-C-RISE".split(' ').collect();
            crate::cli::Cli::try_parse_from(&argv).unwrap();
        }

        /// T6, the review of the first fix (item 347 Q23: the trend compares
        /// only points taken on the same drive): verifies in SEED-HP, then
        /// LENT-1, then SEED-HP again are a rise in SEED-HP, 1 to 5 per GiB.
        /// The warning's action is the copy, and it never asks for a verify
        /// in LENT-1.
        #[test]
        fn t6_a_rise_back_in_the_first_drive_is_the_cartridges_and_asks_for_the_copy() {
            let conn = crate::db::open_memory().unwrap();
            read_errors::tests::seed_verifies(&conn, "C-ABA", &[1, 1, 5]);
            conn.execute(
                "UPDATE events SET details = json_set(details, '$.drive_serial', 'LENT-1')
                  WHERE id = (SELECT id FROM events WHERE action = ?1
                               ORDER BY id LIMIT 1 OFFSET 1)",
                [read_errors::EVENT_ACTION],
            )
            .unwrap();
            let findings =
                read_error_trend_findings(&conn, read_errors::DEFAULT_RISE_FACTOR).unwrap();
            assert_eq!(findings.len(), 1, "{findings:?}");
            let f = &findings[0];
            assert_eq!(f.check, "read_error_trend");
            assert!(
                f.message.contains("rose from 1.000 to 5.000")
                    && f.message.contains("in drive SEED-HP")
                    && !f.message.contains("LENT-1 then"),
                "{}",
                f.message
            );
            assert!(
                f.action.contains("read-slices") && !f.action.contains("LENT-1"),
                "{}",
                f.action
            );
        }

        /// The review of #421: once the operator has done what the warning
        /// says — copied the units off and retired the cartridge — the
        /// cartridge is never verified again, so its last two points never
        /// change. The warning must clear, or `audit` exits 1 forever.
        #[test]
        fn a_retired_cartridge_is_no_longer_flagged() {
            let conn = crate::db::open_memory().unwrap();
            read_errors::tests::seed_verifies(&conn, "C-RISE", &[1, 5]);
            let config = Config::default();
            let flagged = |conn: &Connection| {
                let (_, warnings) = collect_findings(conn, &config, None).unwrap();
                warnings.iter().any(|w| w.check == "read_error_trend")
            };
            assert!(flagged(&conn), "positive control: rising and in service");
            conn.execute(
                "UPDATE cartridges SET status = 'retired_permanent' WHERE barcode = 'C-RISE'",
                [],
            )
            .unwrap();
            assert!(!flagged(&conn), "retired: the warning clears");
        }
    }

    /// #420: the invariants of a short-sealed volume's rows
    /// (layout-session.md, `volumes.ended_after`), on the shared fixture.
    mod short_seal {
        use super::*;
        use crate::volume::restore::short_tape;

        fn short_seal_warnings(conn: &Connection) -> Vec<AuditFinding> {
            let (violations, warnings) = collect_findings(conn, &Config::default(), None).unwrap();
            assert!(
                violations.iter().all(|f| f.check != "completed_past_ending"
                    && f.check != "completed_without_every_slice"),
                "{violations:?}"
            );
            warnings
                .into_iter()
                .filter(|f| {
                    f.check == "completed_past_ending" || f.check == "completed_without_every_slice"
                })
                .collect()
        }

        /// A short tape as the write left it keeps both: no finding, and a
        /// short seal is not itself one.
        #[test]
        fn a_short_tape_as_written_draws_no_finding() {
            let t = short_tape::short_tape();
            assert!(short_seal_warnings(&t.conn).is_empty());
            assert!(short_seal_findings(&t.conn).unwrap().is_empty());
        }

        /// The coordinator's fact: `ended_after` is recorded with
        /// `sealed_at`, before confirm, so a short write whose confirm
        /// quarantined it keeps its ending with every row `aborted` and none
        /// `cut`. That records where the seal physically is, and is no
        /// finding.
        #[test]
        fn an_ending_with_no_cut_rows_on_an_unsealed_volume_is_no_finding() {
            let t = short_tape::short_tape();
            t.conn
                .execute("UPDATE writes SET status = 'aborted'", [])
                .unwrap();
            t.conn
                .execute(
                    "UPDATE volumes SET status = 'initialized', observed_condition = 'quarantined'",
                    [],
                )
                .unwrap();
            assert!(short_seal_warnings(&t.conn).is_empty());
        }

        #[test]
        fn a_completed_row_past_the_end_is_named() {
            let t = short_tape::short_tape();
            let k = t.ended_after;
            let last = t.positions_of("bravo")[1];
            t.conn
                .execute(
                    "UPDATE writes SET status = 'completed' WHERE stage_set_id =
                       (SELECT ss.id FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
                          JOIN units u ON u.id = s.unit_id WHERE u.name = 'bravo')",
                    [],
                )
                .unwrap();
            let found = short_seal_warnings(&t.conn);
            // bravo's second slice is past the end, so its `completed` row
            // is also one that lacks a `written` position of every slice.
            assert_eq!(found.len(), 2, "{found:?}");
            let found: Vec<AuditFinding> = found
                .into_iter()
                .filter(|f| f.check == "completed_past_ending")
                .collect();
            assert_eq!(found[0].check, "completed_past_ending");
            assert!(
                found[0]
                    .message
                    .contains(&format!("ended after tape file {k}")),
                "{}",
                found[0].message
            );
            assert!(
                found[0].message.contains(&format!("up to file {last}")),
                "{}",
                found[0].message
            );
        }
    }

    /// #478 (coordinator fork X27): the four invariants of a `range` row,
    /// folded into `short_seal`'s one statement. Each is silent on the rows
    /// confirm leaves (item 93's layout, tape 1 sealed short) and fires on a
    /// hand-made bad row, named by volume.
    mod range_invariants {
        use super::*;
        use crate::policy::coverage::tests::SpanCatalog;

        const RANGE_CHECKS: [&str; 4] = [
            "completed_without_every_slice",
            "range_written_past_ending",
            "range_not_one_run",
            "range_without_written_slice",
        ];

        /// Item 93's layout as confirm records it: SPAN-1 sealed short after
        /// slice 2 (positions 6 and 7 `written`, 8-11 `pending`), SPAN-2 the
        /// version whole, SPAN-3 the range 3-6. Returns the catalog and the
        /// ids of tape 1's and tape 3's range writes.
        fn item_93() -> (SpanCatalog, i64, i64) {
            let c = SpanCatalog::new();
            let snap = c.version(1, "current");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            let t2 = c.volume("SPAN-2", None);
            let t3 = c.volume("SPAN-3", None);
            let w1 = c.range(set, t1, 1, 2, 6);
            c.whole(set, 6, t2);
            let w3 = c.range(set, t3, 3, 6, 6);
            c.conn
                .execute(
                    "UPDATE volumes SET ended_after = 7 WHERE id = ?1",
                    params![t1],
                )
                .unwrap();
            (c, w1, w3)
        }

        /// `(check, unit)` of every range finding, through the whole audit
        /// and through the statement itself (the same set).
        fn found(c: &SpanCatalog) -> Vec<(String, String)> {
            let (violations, warnings) =
                collect_findings(&c.conn, &Config::default(), None).unwrap();
            assert!(
                violations
                    .iter()
                    .all(|f| !RANGE_CHECKS.contains(&f.check.as_str())),
                "warnings only: {violations:?}"
            );
            let mut via_audit: Vec<(String, String)> = warnings
                .into_iter()
                .filter(|f| RANGE_CHECKS.contains(&f.check.as_str()))
                .map(|f| (f.check, f.unit))
                .collect();
            via_audit.sort();
            let mut direct: Vec<(String, String)> = short_seal_findings(&c.conn)
                .unwrap()
                .into_iter()
                .map(|f| (f.check, f.unit))
                .collect();
            direct.sort();
            assert_eq!(via_audit, direct);
            via_audit
        }

        fn one(check: &str, label: &str) -> Vec<(String, String)> {
            vec![(check.to_string(), format!("volume:{label}"))]
        }

        #[test]
        fn confirms_rows_draw_no_finding() {
            let (c, _, _) = item_93();
            assert!(found(&c).is_empty());
            assert!(short_seal_findings(&c.conn).unwrap().is_empty());
        }

        /// Item 288's new invariant: a `completed` row holds a `written`
        /// position of every slice of its set.
        #[test]
        fn a_completed_row_lacking_a_written_slice_is_named() {
            let (c, _, _) = item_93();
            c.conn
                .execute(
                    "UPDATE write_positions SET status = 'pending'
                      WHERE write_id = (SELECT id FROM writes WHERE status = 'completed')
                        AND id = (SELECT MIN(id) FROM write_positions
                                   WHERE write_id = (SELECT id FROM writes
                                                      WHERE status = 'completed'))",
                    [],
                )
                .unwrap();
            assert_eq!(found(&c), one("completed_without_every_slice", "SPAN-2"));
            let f = short_seal_findings(&c.conn).unwrap();
            assert!(
                f[0].message.contains("1 writes") || f[0].message.contains("1 write"),
                "{}",
                f[0].message
            );
        }

        #[test]
        fn a_range_slice_written_past_the_ending_is_named() {
            let (c, w1, _) = item_93();
            c.conn
                .execute(
                    "UPDATE write_positions SET status = 'written'
                      WHERE write_id = ?1 AND position = '8'",
                    params![w1],
                )
                .unwrap();
            assert_eq!(found(&c), one("range_written_past_ending", "SPAN-1"));
            let f = short_seal_findings(&c.conn).unwrap();
            assert!(
                f[0].message.contains("ended after tape file 7")
                    && f[0].message.contains("up to file 8"),
                "{}",
                f[0].message
            );
            assert_eq!(f[0].action, "tapectl volume verify SPAN-1");
        }

        #[test]
        fn a_range_that_is_not_one_run_is_named() {
            let (c, _, w3) = item_93();
            // Slices 3, 5 and 6 written, 4 not: two runs.
            c.conn
                .execute(
                    "UPDATE write_positions SET status = 'pending'
                      WHERE write_id = ?1 AND position = '7'",
                    params![w3],
                )
                .unwrap();
            assert_eq!(found(&c), one("range_not_one_run", "SPAN-3"));
        }

        #[test]
        fn a_range_without_a_written_slice_is_named() {
            let (c, _, w3) = item_93();
            c.conn
                .execute(
                    "UPDATE write_positions SET status = 'pending' WHERE write_id = ?1",
                    params![w3],
                )
                .unwrap();
            assert_eq!(found(&c), one("range_without_written_slice", "SPAN-3"));
        }
    }

    /// #478 (ADR-0012 item 128): `audit` names a span still in progress, the
    /// slices it is missing and the sealed tapes that hold the rest, by the
    /// promotion rule's own reading of "on a sealed volume".
    mod span_in_progress {
        use super::*;
        use crate::policy::coverage::tests::SpanCatalog;

        fn spans(c: &SpanCatalog) -> Vec<AuditFinding> {
            spans_at(c, 2)
        }

        /// [`spans`] at copy target `min_copies`.
        fn spans_at(c: &SpanCatalog, min_copies: i32) -> Vec<AuditFinding> {
            let mut config = Config::default();
            config.defaults.min_copies = min_copies;
            let (violations, warnings) = collect_findings(&c.conn, &config, None).unwrap();
            assert!(
                violations.iter().all(|f| f.check != "span_in_progress"),
                "a warning, never a violation: {violations:?}"
            );
            warnings
                .into_iter()
                .filter(|f| f.check == "span_in_progress")
                .collect()
        }

        /// Tape 1 of a span sealed short after slice 2: v1 is `staged`, and
        /// slices 3-6 are on no sealed volume. One finding names the unit,
        /// the missing slices and tape 1's run; a range on a volume that is
        /// not sealed holds nothing the promotion rule counts.
        #[test]
        fn a_staged_span_names_its_missing_slices_and_its_holders() {
            let c = SpanCatalog::new();
            let snap = c.version(1, "staged");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            c.range(set, t1, 1, 2, 6);
            let t2 = c.volume("SPAN-2", None);
            c.conn
                .execute(
                    "UPDATE volumes SET status = 'initialized', sealed_at = NULL WHERE id = ?1",
                    params![t2],
                )
                .unwrap();
            c.range(set, t2, 3, 4, 6);

            let found = spans(&c);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].unit, "span");
            assert_eq!(
                found[0].message,
                "v1 is a span still in progress: slices 3-6 of 6 are on no sealed volume \
                 yet, and SPAN-1 (slices 1-2) holds the rest. The version stays `staged`, and \
                 counts no copy, until every slice is on a sealed volume"
            );
            assert!(
                found[0]
                    .action
                    .contains("tapectl volume write <NEW-LABEL> --init --full-confirm"),
                "{}",
                found[0].action
            );
            // #597 7-C2: the generation the next cartridge must be, from the
            // range the continuing write joins (item 86).
            assert!(
                found[0].action.contains("cartridge of LTO-6")
                    && found[0].action.contains("SPAN-1"),
                "{}",
                found[0].action
            );
        }

        /// The span's last tape seals: every slice is on a sealed volume, and
        /// once promoted (confirm, adoption, or a rebuild by item 144) it is
        /// no span in progress. Item 93's layout draws nothing either; a
        /// released version is not named.
        #[test]
        fn a_finished_or_released_span_draws_nothing() {
            let c = SpanCatalog::new();
            let snap = c.version(1, "staged");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            let t3 = c.volume("SPAN-3", None);
            c.range(set, t1, 1, 2, 6);
            assert_eq!(spans(&c).len(), 1, "positive control");
            c.range(set, t3, 3, 6, 6);
            // At copy target 1: one sealed copy of every slice owes nothing (#589).
            assert!(spans_at(&c, 1).is_empty(), "every slice on a sealed volume");
            c.conn
                .execute(
                    "UPDATE snapshots SET status = 'current' WHERE id = ?1",
                    params![snap],
                )
                .unwrap();
            assert!(spans_at(&c, 1).is_empty(), "promoted");

            // A released span is not in progress, whatever it is missing.
            let c = SpanCatalog::new();
            let snap = c.version(1, "staged");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            c.range(set, t1, 1, 2, 6);
            assert_eq!(spans(&c).len(), 1, "positive control");
            c.conn
                .execute(
                    "UPDATE snapshots SET status = 'reclaimable' WHERE id = ?1",
                    params![snap],
                )
                .unwrap();
            assert!(spans(&c).is_empty());
        }

        /// #589 (plan T5.1 Build item 5): a `current` version owed by copy
        /// count is named too. At copy target 2, after tapes 1 and 2 (each
        /// holding slices 1-2) and tape 3 (slices 3-6), every slice is on a
        /// sealed volume and the version is `current`, yet slices 3-6 have 1
        /// copy against 2: the next write plans them as an owed run, and
        /// `audit` says so. A second sealed copy of 3-6 ends it.
        #[test]
        fn a_current_version_owed_by_copy_count_names_its_owed_run() {
            let c = SpanCatalog::new();
            let snap = c.version(1, "current");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            let t2 = c.volume("SPAN-2", None);
            let t3 = c.volume("SPAN-3", None);
            c.range(set, t1, 1, 2, 6);
            c.range(set, t2, 1, 2, 6);
            c.range(set, t3, 3, 6, 6);

            let found = spans(&c);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].unit, "span");
            assert_eq!(
                found[0].message,
                "v1 is a span still in progress: slices 3-6 of 6 are on fewer sealed volumes \
                 than its copy floor of 2, and the continuing write is owed"
            );
            assert!(
                found[0].action.contains("tapectl volume write <NEW-LABEL>"),
                "{}",
                found[0].action
            );
            assert!(
                found[0].action.contains("cartridge of LTO-6")
                    && found[0].action.contains("SPAN-1"),
                "{}",
                found[0].action
            );

            // Negative control: a second sealed copy of 3-6.
            let t4 = c.volume("SPAN-4", None);
            c.range(set, t4, 3, 6, 6);
            assert!(spans(&c).is_empty(), "{:?}", spans(&c));
        }

        #[test]
        fn slice_runs_compress_consecutive_numbers() {
            let set = |v: &[i64]| v.iter().copied().collect();
            assert_eq!(slice_runs(&set(&[1, 2, 3, 5, 7, 8])), "1-3, 5, 7-8");
            assert_eq!(slice_runs(&set(&[4])), "4");
            assert_eq!(slice_runs(&set(&[])), "");
        }
    }
}
