use std::fs;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use tracing::{info, warn};

use crate::config::{Config, TapectlPaths};
use crate::db::{events, queries};
use crate::error::{Result, TapectlError};

/// Purge a reclaimable snapshot (remove its `files` rows, mark purged).
pub fn snapshot_purge(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    json_output: bool,
) -> Result<()> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    let (snap_id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| {
            TapectlError::Other(format!("snapshot v{version} not found for \"{unit_name}\""))
        })?;

    if status != "reclaimable" {
        return Err(TapectlError::Other(format!(
            "snapshot v{version} status is \"{status}\", must be \"reclaimable\" to purge"
        )));
    }

    // Delete the file list atomically — keep the snapshot row as 'purged'
    let tx = conn.unchecked_transaction()?;
    crate::db::files::delete_version(&tx, snap_id)?;
    tx.execute(
        "UPDATE snapshots SET status = 'purged' WHERE id = ?1",
        params![snap_id],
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
        Some(unit.tenant_id),
    )?;
    tx.commit()?;

    if json_output {
        crate::render::print_json(
            &serde_json::json!({"unit": unit_name, "version": version, "status": "purged"}),
        );
    } else {
        println!("snapshot {unit_name} v{version} purged");
    }
    Ok(())
}

/// What `unit check-integrity` found: the version whose checksums it
/// compared the source against, and the verdict for each of its paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    pub unit: String,
    /// The version whose staged checksums the source was compared against
    /// (issue #375): the newest live version that carries checksums.
    pub version: i64,
    /// A newer live version with no checksums yet (snapshotted, never
    /// staged), if there is one — named so the operator knows the baseline
    /// is an older version.
    pub newer_without_checksums: Option<i64>,
    /// A newer live version that records no files at all, only
    /// directories (the unit was empty when it was snapshotted): it has no
    /// checksums because it has nothing to hash, staged or not.
    pub newer_without_files: Option<i64>,
    pub ok: i64,
    /// Content that differs, at the recorded size or not, while the file's
    /// mtime has moved since the baseline was snapshotted: an edit, not
    /// damage (ADR-0012 items 208 and 224).
    pub changed: i64,
    /// Content that differs at the recorded size and the recorded mtime,
    /// and (counted with it) content that differs where the baseline
    /// recorded no mtime to tell an edit from damage.
    pub bitrot: i64,
    pub missing: i64,
    /// A size that differs at the recorded mtime, or where the baseline
    /// recorded no mtime (ADR-0012 item 224).
    pub size_mismatch: i64,
    /// Every path that is not OK.
    pub details: Vec<IntegrityDetail>,
}

/// One path `unit check-integrity` did not find intact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityDetail {
    pub path: String,
    /// `MISSING`, `SIZE_MISMATCH`, `CHANGED` or `BITROT`.
    pub status: &'static str,
    /// The recorded and the on-disk size, for `SIZE_MISMATCH` only.
    pub sizes: Option<(i64, i64)>,
    /// For `BITROT` only: the baseline recorded no mtime, so whether the
    /// file was edited or damaged cannot be told ("CHANGED or BITROT").
    pub no_mtime: bool,
}

impl IntegrityDetail {
    /// What the human report says about this path.
    fn verdict(&self) -> &'static str {
        if self.no_mtime {
            "CHANGED or BITROT (no mtime recorded)"
        } else {
            self.status
        }
    }
}

impl IntegrityReport {
    /// How many paths were checked — each one stat'd, and hashed at most
    /// once.
    pub fn paths_checked(&self) -> i64 {
        self.ok + self.changed + self.bitrot + self.missing + self.size_mismatch
    }

    /// Damaged or missing files: `BITROT` (with the cannot-tell ones),
    /// `MISSING` or `SIZE_MISMATCH`. Exit 1 (ADR-0012 item 220).
    pub fn damaged(&self) -> i64 {
        self.bitrot + self.missing + self.size_mismatch
    }

    /// The exit code `unit check-integrity` ends with: 1 on any damaged or
    /// missing file, [`changed_exit_code`] when the only finding is CHANGED,
    /// 0 when every file is OK.
    pub fn exit_code(&self) -> i32 {
        let mut code = crate::error::EXIT_SUCCESS;
        if self.changed > 0 {
            code = code.max(changed_exit_code());
        }
        if self.damaged() > 0 {
            code = code.max(crate::error::EXIT_WARNING);
        }
        code
    }
}

/// The exit code of a `unit check-integrity` whose only finding is CHANGED
/// files (edited since the baseline was snapshotted). The one place it is
/// decided: ADR-0012 item 223 (2026-11-09, Q40) ruled 0, with a one-line note
/// naming `snapshot create`, since an edit is not damage (pinned by
/// `changed_exit_code_is_item_223s_ruling`).
pub fn changed_exit_code() -> i32 {
    crate::error::EXIT_SUCCESS
}

/// Compare a unit's source directory against ONE version's staged
/// checksums (issue #375).
///
/// The baseline is the newest live version (`current`, `staged` or
/// `created`) that carries checksums. A unit keeps several live versions at
/// once — the write session promotes a version and never demotes its
/// predecessor — so comparing against all of them, as this used to,
/// reported every file changed since v1 as BITROT or SIZE_MISMATCH and
/// every file deleted since v1 as MISSING, and hashed the unit once per
/// version. A version that is `created` but not yet staged has no checksums
/// and cannot be the baseline; the report names it instead.
pub fn check_integrity(conn: &Connection, unit_name: &str) -> Result<IntegrityReport> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    let current_path = unit
        .current_path
        .as_deref()
        .ok_or_else(|| TapectlError::Other("unit has no current path".into()))?;

    // The newest live version that carries checksums.
    let baseline: Option<(i64, i64)> = conn
        .query_row(
            "SELECT s.id, s.version FROM snapshots s
             WHERE s.unit_id = ?1 AND s.status IN ('current', 'staged', 'created')
               AND EXISTS (SELECT 1 FROM file_versions fv
                           WHERE fv.snapshot_id = s.id
                             AND fv.kind <> 0 AND fv.sha256 IS NOT NULL)
             ORDER BY s.version DESC LIMIT 1",
            params![unit.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((snapshot_id, version)) = baseline else {
        return Err(TapectlError::Other(format!(
            "no staged files with checksums for \"{unit_name}\" — stage at least once first"
        )));
    };
    // The newest live version above the baseline, and whether it records
    // any file: one that does lacks checksums because it is not staged yet;
    // one that does not has nothing to hash, staged or not.
    let newer: Option<(i64, bool)> = conn
        .query_row(
            "SELECT s.version,
                    EXISTS (SELECT 1 FROM file_versions fv
                            WHERE fv.snapshot_id = s.id AND fv.kind <> 0)
             FROM snapshots s
             WHERE s.unit_id = ?1 AND s.status IN ('current', 'staged', 'created')
               AND s.version > ?2
             ORDER BY s.version DESC LIMIT 1",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let newer_without_checksums = newer.filter(|(_, has_files)| *has_files).map(|(v, _)| v);
    let newer_without_files = newer.filter(|(_, has_files)| !*has_files).map(|(v, _)| v);

    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.size_bytes, fv.sha256, fv.mtime_ns
         FROM {}
         WHERE fv.snapshot_id = ?1 AND fv.kind <> 0 AND fv.sha256 IS NOT NULL
         ORDER BY p.path",
        crate::db::files::VERSION_FILES
    ))?;
    let staged_files: Vec<(String, i64, String, Option<i64>)> = stmt
        .query_map(params![snapshot_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                crate::db::files::sha256_to_hex(&row.get::<_, Vec<u8>>(2)?),
                row.get(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // ADR-0012, 2026-10-07 item 24 (#378): the unit's own dotfile is not
    // content. `unit tag`/`unit rename` rewrite it after it was hashed, so
    // its recorded hash says nothing about the source's integrity.
    let staged_files: Vec<_> = staged_files
        .into_iter()
        .filter(|(p, ..)| !crate::unit::dotfile::is_unit_dotfile(p))
        .collect();

    let mut report = IntegrityReport {
        unit: unit_name.to_string(),
        version,
        newer_without_checksums,
        newer_without_files,
        ..IntegrityReport::default()
    };

    for (rel_path, expected_size, expected_sha, recorded_mtime) in &staged_files {
        // The catalog's path is the escaped form (§1.5; ADR-0012 item 297): the
        // name on disk is its bytes.
        let full_path = Path::new(current_path).join(crate::volume::index::on_disk(rel_path));
        if !full_path.exists() {
            report.missing += 1;
            report.details.push(IntegrityDetail {
                path: rel_path.clone(),
                status: "MISSING",
                sizes: None,
                no_mtime: false,
            });
            continue;
        }
        let meta = fs::metadata(&full_path)?;
        // ADR-0012 item 208: an edit moves the mtime, damage does not. The
        // walk records whole seconds (`mtime_ns_from_secs`), so the live
        // file is read at the same resolution.
        let mtime_moved = {
            use std::os::unix::fs::MetadataExt;
            let now = crate::db::files::mtime_ns_from_secs(meta.mtime());
            recorded_mtime.is_some_and(|then| now != Some(then))
        };
        if meta.len() as i64 != *expected_size {
            // ADR-0012 item 224: the mtime decides a size change too. A size
            // change whose mtime moved since the snapshot is an edit,
            // CHANGED like a same-size edit, and is not hashed. One at the
            // recorded mtime stays SIZE_MISMATCH. Where the baseline
            // recorded no mtime, an edit cannot be told from damage, so a
            // size change stays SIZE_MISMATCH, as it was before item 224.
            if mtime_moved {
                report.changed += 1;
                report.details.push(IntegrityDetail {
                    path: rel_path.clone(),
                    status: "CHANGED",
                    sizes: None,
                    no_mtime: false,
                });
                continue;
            }
            report.size_mismatch += 1;
            report.details.push(IntegrityDetail {
                path: rel_path.clone(),
                status: "SIZE_MISMATCH",
                sizes: Some((*expected_size, meta.len() as i64)),
                no_mtime: false,
            });
            continue;
        }
        // SHA256 check — streamed (issue #32/H6, the last H9-class
        // whole-file-in-RAM site): reuses `staging::validate::hash_source_file`
        // instead of `fs::read`-ing the whole file, so peak RAM here is a
        // fixed buffer, never the file's size, and this can never disagree
        // with the hash `stage_create`'s own baseline was established with.
        let (actual, _) = crate::staging::validate::hash_source_file(&full_path, rel_path)?;
        if actual == *expected_sha {
            report.ok += 1;
            continue;
        }
        let (status, no_mtime) = match recorded_mtime {
            Some(_) if mtime_moved => ("CHANGED", false),
            Some(_) => ("BITROT", false),
            None => ("BITROT", true),
        };
        if status == "CHANGED" {
            report.changed += 1;
        } else {
            report.bitrot += 1;
        }
        report.details.push(IntegrityDetail {
            path: rel_path.clone(),
            status,
            sizes: None,
            no_mtime,
        });
    }
    Ok(report)
}

/// The human rendering of an [`IntegrityReport`]. It names the version the
/// source was compared against (issue #375).
fn render_integrity(r: &IntegrityReport) -> String {
    let mut out = format!(
        "integrity check for \"{}\" against v{}'s checksums:\n",
        r.unit, r.version
    );
    if let Some(newer) = r.newer_without_checksums {
        out.push_str(&format!(
            "  v{newer} is newer but not staged yet, so it has no checksums; \
             v{} is the baseline\n",
            r.version
        ));
    }
    if let Some(newer) = r.newer_without_files {
        out.push_str(&format!(
            "  v{newer} is newer but records no files (the unit held only directories \
             when it was snapshotted), so it has no checksums; v{} is the baseline\n",
            r.version
        ));
    }
    out.push_str(&format!("  OK:            {}\n", r.ok));
    if r.changed > 0 {
        out.push_str(&format!("  CHANGED:       {}\n", r.changed));
    }
    if r.bitrot > 0 {
        let cannot_tell = r.details.iter().filter(|d| d.no_mtime).count();
        if cannot_tell > 0 {
            out.push_str(&format!(
                "  BITROT:        {} ({cannot_tell} CHANGED or BITROT: no mtime recorded)\n",
                r.bitrot
            ));
        } else {
            out.push_str(&format!("  BITROT:        {}\n", r.bitrot));
        }
    }
    if r.missing > 0 {
        out.push_str(&format!("  MISSING:       {}\n", r.missing));
    }
    if r.size_mismatch > 0 {
        out.push_str(&format!("  SIZE_MISMATCH: {}\n", r.size_mismatch));
    }
    for d in &r.details {
        out.push_str(&format!("    {} — {}\n", d.path, d.verdict()));
    }
    if r.changed > 0 {
        out.push_str(&format!(
            "{} changed since the snapshot (v{}): `tapectl snapshot create {}` archives {}\n",
            crate::render::plural(r.changed, "file", "files"),
            r.version,
            r.unit,
            if r.changed == 1 { "it" } else { "them" }
        ));
    }
    out
}

/// The `--json` rendering of an [`IntegrityReport`]. `version` and
/// `newer_version_without_checksums` were added by issue #375, and
/// `newer_version_without_files` after it; every older key keeps its
/// shape.
fn integrity_json(r: &IntegrityReport) -> serde_json::Value {
    let details: Vec<serde_json::Value> = r
        .details
        .iter()
        .map(|d| match d.sizes {
            Some((expected, actual)) => serde_json::json!({
                "path": d.path, "status": d.status,
                "expected": expected, "actual": actual,
            }),
            None if d.no_mtime => serde_json::json!({
                "path": d.path, "status": d.status, "mtime_recorded": false,
            }),
            None => serde_json::json!({"path": d.path, "status": d.status}),
        })
        .collect();
    serde_json::json!({
        "unit": r.unit,
        "version": r.version,
        "newer_version_without_checksums": r.newer_without_checksums,
        "newer_version_without_files": r.newer_without_files,
        "ok": r.ok, "changed": r.changed, "bitrot": r.bitrot,
        "missing": r.missing, "size_mismatch": r.size_mismatch,
        "details": details,
    })
}

/// `unit check-integrity`: compare the source against one version's staged
/// checksums ([`check_integrity`]), print the result, and return the exit
/// code ([`IntegrityReport::exit_code`]; it exited 0 whatever it found until
/// ADR-0012 item 220).
pub fn unit_check_integrity(conn: &Connection, unit_name: &str, json_output: bool) -> Result<i32> {
    let report = check_integrity(conn, unit_name)?;
    if json_output {
        crate::render::print_json(&integrity_json(&report));
    } else {
        print!("{}", render_integrity(&report));
    }
    Ok(report.exit_code())
}

// A test's step between a destructive command's prompt and the transaction
// that commits it (A-2 with LC-1, #613; ADR-0012 item 323): another command,
// on another connection, changing what the prompt was answered on. One-shot:
// the step is taken before it runs, so a step that itself runs a retirement
// does not run again inside it.
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_THE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_the_commit() {
    if let Some(step) = BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take()) {
        step();
    }
}

#[cfg(not(test))]
pub(crate) fn before_the_commit() {}

/// **The retire family's floor, read again inside the transaction that
/// commits the change** (A-2 with LC-1, #613; ADR-0012 item 323).
///
/// The floor before the prompt ([`refuse_last_eligible_copy`]) is what the
/// operator answers, and it stays as it is. But a prompt can wait for
/// minutes, and another command can retire, erase or quarantine the unit's
/// other copy meanwhile: two retirements of a unit's last two copies, run
/// together, each passed the floor before this. So each of `volume retire`,
/// `cartridge retire`, `cartridge mark-erased` and `volume compact-finish`
/// begins an IMMEDIATE transaction after the prompt (a second writer waits
/// for it; `db::busy` rule 2) and calls this first, inside it, for every
/// volume it gives up: the same [`retire_impacts`] and
/// [`refuse_last_eligible_copy`] the prompt's check ran. A refusal here is
/// returned before anything is written, the caller drops the transaction,
/// and the words say what changed since the prompt and that nothing was
/// changed, then the floor's own reading with its remedies.
///
/// Like the floor, it takes no `force`: nothing reaches past it.
pub(crate) fn refuse_if_the_floor_moved(
    tx: &Connection,
    act: &str,
    volumes: &[(i64, &str)],
) -> Result<()> {
    for (vol_id, label) in volumes {
        let impacts = retire_impacts(tx, *vol_id)?;
        if let Err(floor) = refuse_last_eligible_copy(tx, act, label, &impacts) {
            return Err(TapectlError::Other(format!(
                "cannot {act}: the catalog changed since the question was answered. A copy \
                 that counted then no longer counts (another command retired, erased or \
                 quarantined it in the meantime), and the last-copy floor, read again just \
                 before the change was written, now refuses. Nothing was changed.\n\
                 \n\
                 What the floor says now:\n\
                 \n\
                 {floor}"
            )));
        }
    }
    Ok(())
}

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
///    ([`below_policy_facts`]), the facts are displayed and consent is
///    required; `--yes` overrides, and a non-interactive session with no
///    `--yes` refuses rather than assuming consent (see `cli::consent`).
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
    assume_yes: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    let (vol_id, status, condition): (i64, String, String) = conn
        .query_row(
            "SELECT id, status, observed_condition FROM volumes WHERE label = ?1",
            params![label],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| TapectlError::VolumeNotFound(label.to_string()))?;

    // Issue #461: a live session on this volume (a write, a resume, a
    // verify, a re-confirm) records the volume's status when it finishes, so
    // retiring it underneath is refused, without waiting, before anything is
    // read, asked or changed — a fact, ahead of consent. Held through the
    // impact analysis, the floor, the prompt and the write, so they all see
    // one volume. A dry run changes nothing and takes no lock.
    let _volume_lock = if dry_run {
        None
    } else {
        Some(crate::staging::lock::acquire_volume_to_change(
            conn,
            vol_id,
            label,
            &format!("retire volume \"{label}\""),
        )?)
    };

    let impacts = retire_impacts(conn, vol_id)?;

    let at_risk: Vec<String> = impacts
        .iter()
        .filter(|impact| impact.other_copies == 0)
        .map(|impact| impact.unit_name.clone())
        .collect();

    // --dry-run: report the impact analysis and stop, before any consent
    // prompt and before any mutation.
    if dry_run {
        if json_output {
            let mut obj = serde_json::json!({
                "volume": label,
                "affected_units": retire_impacts_json(&impacts),
                "at_risk_units": at_risk,
            });
            obj["dry_run"] = serde_json::json!(true);
            crate::render::print_json(&obj);
        } else {
            print_retire_impact(label, &status, &condition, &impacts, &at_risk);
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let action = format!("retire volume \"{label}\"");

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147). First,
    // and structurally undefeatable -- `refuse_last_eligible_copy` takes no
    // `force`, so `assume_yes` is not even in scope for this decision.
    if let Err(e) = refuse_last_eligible_copy(conn, &action, label, &impacts) {
        if json_output {
            return Err(TapectlError::with_json(
                retire_refusal_json(label, &impacts, &at_risk, &e.to_string()),
                e,
            ));
        } else {
            // Impact analysis only -- it already carries the per-version
            // "REFUSED" line. The floor's own text is long, and `main`'s
            // error handler prints it to stderr on the way out; echoing it
            // here too would give the operator the same three paragraphs
            // twice at the one moment they most need to read them once.
            print_retire_impact(label, &status, &condition, &impacts, &at_risk);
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
    let below_policy = below_policy_facts(conn, config, &impacts)?;
    if !at_risk.is_empty() || !below_policy.is_empty() {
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
        for impact in &impacts {
            if impact.other_copies != 0 {
                if let Some(line) =
                    crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
                {
                    facts.push(line);
                }
            }
        }

        if let Err(e) = crate::cli::consent::confirm(&action, &facts, assume_yes) {
            let reason = e.to_string();
            if json_output {
                return Err(TapectlError::with_json(
                    retire_refusal_json(label, &impacts, &at_risk, &reason),
                    e,
                ));
            } else {
                // Impact analysis only, same as the Tier-3 path above: the
                // refusal now carries its facts (`cli::consent`), and
                // `main` prints it to stderr on the way out. One copy.
                print_retire_impact(label, &status, &condition, &impacts, &at_risk);
            }
            return Err(e);
        }
    }

    if !json_output {
        print_retire_impact(label, &status, &condition, &impacts, &at_risk);
    }

    // Actually retire. ONE transaction: the volume's status and the
    // cartridge's are the two halves of the same fact (ADR-0011, "Retiring a
    // volume frees its cartridge"), and a crash between them would leave a
    // cartridge marked in_use with nothing live on it — a tape the operator
    // is told not to reuse and has no reason not to.
    //
    // A-2 (#613): IMMEDIATE, and the floor read again inside it before
    // anything is written, since the prompt above can wait while another
    // command gives up the unit's other copy.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    if let Err(e) = refuse_if_the_floor_moved(&tx, &action, &[(vol_id, label)]) {
        drop(tx);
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
    tx.execute(
        "UPDATE volumes SET status = 'retired' WHERE id = ?1",
        params![vol_id],
    )?;
    events::log_field_change(
        &tx,
        "volume",
        vol_id,
        label,
        "retired",
        "status",
        Some(&status),
        "retired",
        None,
    )?;
    let freed = free_cartridge_if_last_live(&tx, vol_id)?;
    tx.commit()?;

    // `--json` speaks once the change is written: a refusal above is its
    // own JSON object, never a second one after this.
    if json_output {
        crate::render::print_json(
            &serde_json::json!({"volume": label, "affected_units": retire_impacts_json(&impacts)}),
        );
    } else {
        println!("  Volume \"{label}\" retired.");
        if let Some(barcode) = &freed {
            println!("{}", freed_cartridge_hint(barcode));
        }
    }
    Ok(())
}

/// How `volume retire` gave a volume up, read back from what it recorded,
/// and what [`volume_unretire`] puts back ([`plan_volume_return`]).
struct VolumeReturn {
    /// The status the volume had before the retirement, to write back.
    status_before: String,
    /// The cartridge the retirement moved `in_use` -> `pending_erase`
    /// (`free_cartridge_if_last_live`), to move back: its id and barcode.
    cartridge_back: Option<(i64, String)>,
}

/// Read what `volume retire` recorded of `vol_id`'s retirement and decide
/// whether [`volume_unretire`] may undo it, or refuse, naming why. Read
/// again inside the transaction that writes the change.
fn plan_volume_return(conn: &Connection, vol_id: i64, label: &str) -> Result<VolumeReturn> {
    let status: String = conn.query_row(
        "SELECT status FROM volumes WHERE id = ?1",
        params![vol_id],
        |r| r.get(0),
    )?;
    match status.as_str() {
        "retired" => {}
        "erased" => {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is erased: its cartridge was erased or marked erased, and \
                 the bytes are gone. Nothing returns it to service. Nothing was changed."
            )))
        }
        other => {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is not retired (status: {other}): there is no retirement \
                 to take back. Nothing was changed."
            )))
        }
    }

    // The event that moved it INTO retired: the newest status change to
    // `retired` from anything else. A `retired -> retired` row is a later
    // retirement of a volume already retired (`volume retire` accepts any
    // status; `cartridge retire` logs every volume on its cartridge), which
    // records no status to return to.
    let retirement: Option<(i64, String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT id, action, old_value, details FROM events
             WHERE entity_type = 'volume' AND entity_id = ?1
               AND field = 'status' AND new_value = 'retired'
               AND (old_value IS NULL OR old_value <> 'retired')
             ORDER BY id DESC LIMIT 1",
            params![vol_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((event_id, action, before, details)) = retirement else {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\" is retired, but the catalog has no record of how: no event \
             moved it to retired (a catalog rebuilt from tape keeps no history). `volume \
             unretire` takes back only a `volume retire`, from what that recorded. Nothing \
             was changed."
        )));
    };
    let by = match (action.as_str(), details.as_deref()) {
        ("retired", None) => None,
        ("retired", Some(d)) if d.contains("\"by\":\"volume rewrite\"") => Some(
            "`volume rewrite`, which retired it once its copy was written to the new \
             volume"
                .to_string(),
        ),
        ("retired", Some(d)) if d.contains("was retired permanently") => Some(
            "`cartridge retire`, with its cartridge; `tapectl cartridge unretire <barcode>` is \
             that one's way back"
                .to_string(),
        ),
        ("compact_finish", _) => Some(
            "`volume compact-finish`, which retired it once its slices were written to \
             another volume"
                .to_string(),
        ),
        (other, _) => Some(format!("a `{other}` event, not `volume retire`")),
    };
    if let Some(by) = by {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\" was retired by {by}. `volume unretire` takes back only a \
             `volume retire`. Nothing was changed."
        )));
    }
    let status_before = match before.as_deref() {
        Some(s @ ("initialized" | "active" | "sealed")) => s.to_string(),
        other => {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" was {} when `volume retire` gave it up, which is no \
                 status to return to. Nothing was changed.",
                other.unwrap_or("(no status recorded)")
            )))
        }
    };

    // Its cartridge: not erased or marked erased since, and not retired
    // permanently. An erase or a mark-erased closes the mount and records an
    // `erased` event on the cartridge.
    let mounts: Vec<(i64, String, String, bool)> = {
        let mut stmt = conn.prepare(
            "SELECT c.id, c.barcode, c.status, cv.unmounted_at IS NULL
             FROM cartridge_volumes cv JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 ORDER BY cv.id",
        )?;
        let rows = stmt
            .query_map(params![vol_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    let open = mounts.iter().find(|m| m.3);
    if open.is_none() {
        if let Some((_, barcode, _, _)) = mounts.last() {
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is no longer on cartridge {barcode}: its mount was closed \
                 (the cartridge was erased or marked erased, or bound to another volume), so \
                 the bytes are not there to return to service. Nothing was changed."
            )));
        }
    }
    let mut cartridge_back = None;
    if let Some((cartridge_id, barcode, cartridge_status, _)) = open {
        let erased_since: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events
                            WHERE entity_type = 'cartridge' AND entity_id = ?1
                              AND action = 'erased' AND id > ?2)",
            params![cartridge_id, event_id],
            |r| r.get(0),
        )?;
        if erased_since || cartridge_status == "available" {
            return Err(TapectlError::Other(format!(
                "cartridge {barcode}, which volume \"{label}\" is on, was erased or marked \
                 erased since the retirement, so the bytes are not there to return to \
                 service. Nothing was changed."
            )));
        }
        if cartridge_status == "retired_permanent" {
            return Err(TapectlError::Other(format!(
                "cartridge {barcode}, which volume \"{label}\" is on, is retired_permanent: \
                 its medium is declared unfit, and a volume on it does not return to service \
                 while it is. `tapectl cartridge unretire {barcode}` is the cartridge's way \
                 back. Nothing was changed."
            )));
        }
        // The retirement freed the cartridge (it was the last live volume on
        // it): the cartridge's own status change, at or after the
        // retirement's, is undone with it. A volume in service is never on a
        // `pending_erase` cartridge the retirement made so.
        if cartridge_status == "pending_erase" {
            let freed: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM events
                                WHERE entity_type = 'cartridge' AND entity_id = ?1
                                  AND field = 'status' AND old_value = 'in_use'
                                  AND new_value = 'pending_erase' AND id > ?2)",
                params![cartridge_id, event_id],
                |r| r.get(0),
            )?;
            if freed {
                cartridge_back = Some((*cartridge_id, barcode.clone()));
            }
        }
    }
    Ok(VolumeReturn {
        status_before,
        cartridge_back,
    })
}

/// Return a volume `volume retire` gave up to service: `volume unretire`,
/// `volume retire`'s inverse while the volume's cartridge is not yet erased
/// (ADR-0012 items 316 and 326).
///
/// What `volume retire` records is all this reads ([`plan_volume_return`]):
/// the volume's move to `retired` (an `events` row, action `retired`, field
/// `status`, the status before as `old_value`, no details) and, when the
/// volume was the last live one on its cartridge, the cartridge's move
/// `in_use` -> `pending_erase` (a row of its own,
/// [`free_cartridge_if_last_live`]). Both are put back, each with its own
/// audit row (`unretired` for the volume, `updated` for the cartridge), in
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
pub fn volume_unretire(
    conn: &Connection,
    label: &str,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    let vol_id: i64 = conn
        .query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            params![label],
            |row| row.get(0),
        )
        .map_err(|_| TapectlError::VolumeNotFound(label.to_string()))?;
    let _volume_lock = if dry_run {
        None
    } else {
        Some(crate::staging::lock::acquire_volume_to_change(
            conn,
            vol_id,
            label,
            &format!("unretire volume \"{label}\""),
        )?)
    };

    let plan = plan_volume_return(conn, vol_id, label)?;
    if dry_run {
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

    let tx = crate::db::busy::immediate_tx(conn)?;
    let plan = plan_volume_return(&tx, vol_id, label)?;
    let changed = tx.execute(
        "UPDATE volumes SET status = ?2 WHERE id = ?1 AND status = 'retired'",
        params![vol_id, plan.status_before],
    )?;
    if changed != 1 {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\" changed while it was being returned to service. Nothing was \
             changed."
        )));
    }
    events::log_field_change(
        &tx,
        "volume",
        vol_id,
        label,
        "unretired",
        "status",
        Some("retired"),
        &plan.status_before,
        None,
    )?;
    if let Some((cartridge_id, barcode)) = &plan.cartridge_back {
        let changed = tx.execute(
            "UPDATE cartridges SET status = 'in_use' WHERE id = ?1 AND status = 'pending_erase'",
            params![cartridge_id],
        )?;
        if changed != 1 {
            return Err(TapectlError::Other(format!(
                "cartridge {barcode} changed while volume \"{label}\" was being returned to \
                 service. Nothing was changed."
            )));
        }
        events::log_field_change(
            &tx,
            "cartridge",
            *cartridge_id,
            barcode,
            "updated",
            "status",
            Some("pending_erase"),
            "in_use",
            None,
        )?;
    }
    tx.commit()?;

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

/// Move the cartridge this volume was on to `pending_erase`, if this was the
/// last live volume on it. Returns the barcode when the cartridge changed.
///
/// ADR-0011's lifecycle diagram names `volume retire` as a writer of
/// `pending_erase`, and until ADR-0010's binding no volume knew which
/// cartridge it was on, so only `compact-finish` ever wrote that state. This
/// is what makes it reachable by the ordinary path.
///
/// Three refusals, each for its own reason:
///
/// - **Other live volumes remain.** The cartridge still holds data someone
///   could restore from; nothing about it has changed. "Live" is
///   `policy::coverage::in_service`, the named predicate, never an inlined
///   status list (an `initialized` volume is deliberately NOT live here: it
///   is provisioned and holds no bytes, and `volume init` binds a
///   `pending_erase` cartridge without consent anyway, so this costs nothing
///   and reopening the tape for reuse is the point).
/// - **The cartridge is `retired_permanent`.** `cartridge unretire` is its
///   only exit (ADR-0011, corrected 2026-09-14) — "the operator saying they
///   were wrong about the medium". Retiring a volume is not that statement,
///   and must not quietly undo a condemnation.
/// - **The cartridge is already `available` or `pending_erase`.** Nothing to
///   do; both already mean "not holding live data".
///
/// The mount is deliberately left OPEN (`cartridge_volumes.unmounted_at`
/// untouched): the bytes are still physically there until someone erases
/// them, and `cartridge mark-erased` is the step that says otherwise.
pub(crate) fn free_cartridge_if_last_live(
    conn: &Connection,
    vol_id: i64,
) -> Result<Option<String>> {
    let mounted: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT c.id, c.barcode, c.status FROM cartridge_volumes cv
             JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
            params![vol_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((cartridge_id, barcode, status)) = mounted else {
        return Ok(None);
    };

    if status != "in_use" {
        return Ok(None);
    }

    let sql = format!(
        "SELECT COUNT(*) FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
           AND cv.volume_id != ?2 AND {}",
        crate::policy::coverage::in_service("v")
    );
    let others: i64 = conn.query_row(&sql, params![cartridge_id, vol_id], |row| row.get(0))?;
    if others > 0 {
        return Ok(None);
    }

    // `AND status = 'in_use'` again in the UPDATE, not only in the check
    // above: belt and braces against a future caller reaching this with a
    // cartridge it has not read.
    let changed = conn.execute(
        "UPDATE cartridges SET status = 'pending_erase' WHERE id = ?1 AND status = 'in_use'",
        params![cartridge_id],
    )?;
    if changed != 1 {
        return Ok(None);
    }
    events::log_field_change(
        conn,
        "cartridge",
        cartridge_id,
        &barcode,
        "updated",
        "status",
        Some(&status),
        "pending_erase",
        None,
    )?;
    Ok(Some(barcode))
}

/// One impacted unit's retire-impact row: its name/status, its remaining
/// ADR-0004-eligible copy count after the volume being retired is
/// excluded, and (issue #91) the per-volume evidence backing that
/// remaining coverage.
#[derive(Clone)]
pub(crate) struct RetireImpact {
    pub(crate) unit_name: String,
    pub(crate) unit_status: String,
    pub(crate) other_copies: i64,
    pub(crate) evidence: Vec<crate::policy::evidence::CoverageEvidence>,
    /// The CURRENT versions of this unit whose coverage the retirement
    /// actually CONSUMES, and what each would have left (ADR-0012, issue
    /// #147) — `policy::coverage::versions_at_stake`, the one derivation
    /// both consent tiers read.
    ///
    /// Deliberately NOT the same question as `other_copies`, which stays
    /// what it always was: a per-UNIT count across ANY snapshot the volume
    /// participates in, for DISPLAY and `--json`. The tiers cannot be read
    /// off that number. A unit can show two remaining copies there and
    /// still be losing the last copy of v2 (issue #153: a newer version is
    /// not a copy of an older one), and a unit can show zero there while
    /// the retirement removes nothing at all — the volume was quarantined,
    /// or every version on it was released. Both readings are wrong in a
    /// direction that matters, so the gates read these rows instead.
    ///
    /// EMPTY is the ordinary case for a volume that counts for nothing:
    /// quarantined, unsealed, already retired, or holding only released
    /// versions. Nothing gates on it then, which is the point.
    pub(crate) at_stake: Vec<crate::policy::coverage::VersionAtStake>,
}

/// The impact analysis behind `volume_retire`: one [`RetireImpact`] per
/// unit with a write that REACHED THE TAPE
/// (`policy::coverage::write_reaches_tape` — `completed`, `range`,
/// `in_progress`, or `interrupted`; issue #276, and #478 for `range`: a
/// range's slices are on the tape, maybe the only copy of them while its
/// span is in progress) on `vol_id`. Split out from the call site
/// (same reasoning as `report::copies_rows`/`audit::copy_count_for_unit`)
/// so the `other_copies` derivation is directly testable without going
/// anywhere near `volume_retire`'s consent gate — which reads real stdin
/// when `assume_yes` is false and a unit is genuinely at risk, exactly the
/// hazard `volume_retire_consent`'s tests are written to avoid.
///
/// Widened past plain `'completed'` for the same reason
/// `policy::coverage::versions_at_stake` was (issue #276): a volume whose
/// `seal()` succeeded but whose confirm went `Inconclusive` (or crashed
/// before confirm ran at all) leaves its `writes` row `in_progress` or
/// `interrupted`, never `completed` — and this DISPLAY must not be
/// narrower than that GATE, or an operator sees "no units impacted"
/// immediately above a refusal that names units.
///
/// `other_copies` is the ADR-0004 coverage derivation: does this unit
/// have a claim on some OTHER volume that is currently eligible (sealed,
/// unquarantined, unretired)? Routes through the shared predicate
/// (`policy::coverage::eligible`) — a write's own `completed` status only
/// proves its volume was sealed at write time, not that it still is
/// (issue #89). The volume being retired (`vol_id`) is excluded from its
/// own "other copies" by identity, not by status, since we are retiring
/// it regardless of what its current status happens to be. Issue #73: it
/// goes through `coverage::copy_count_expr`, so a recorded warehouse
/// deposit of some OTHER eligible volume counts as another copy.
pub(crate) fn retire_impacts(conn: &Connection, vol_id: i64) -> Result<Vec<RetireImpact>> {
    let sql = format!(
        "SELECT DISTINCT u.id, u.name, u.status,
                {} as other_copies
         FROM units u
         JOIN snapshots s ON s.unit_id = u.id
         JOIN stage_sets ss ON ss.snapshot_id = s.id
         JOIN writes w ON w.stage_set_id = ss.id
         WHERE w.volume_id = ?1 AND {}
         ORDER BY u.name",
        crate::policy::coverage::copy_count_expr(&crate::policy::coverage::CoverageQuery {
            scope: crate::policy::coverage::CoverageScope::Unit {
                id_expr: "u.id",
                current_only: false,
            },
            exclude_volume: Some("?1"),
        }),
        crate::policy::coverage::write_reaches_tape("w")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(i64, String, String, i64)> = stmt
        .query_map(params![vol_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut impacts = Vec::with_capacity(rows.len());
    for (unit_id, unit_name, unit_status, other_copies) in rows {
        let evidence =
            crate::policy::evidence::remaining_coverage_evidence(conn, unit_id, Some(vol_id))?;
        // Issue #147: the per-version rows both ADR-0008 tiers read. Derived
        // HERE rather than at each gate, so `volume retire`, `cartridge
        // retire` and `volume compact-finish` cannot come to different
        // conclusions about the same retirement -- the whole reason this
        // function is shared in the first place.
        let at_stake = crate::policy::coverage::versions_at_stake(conn, unit_id, vol_id)?;
        impacts.push(RetireImpact {
            unit_name,
            unit_status,
            other_copies,
            evidence,
            at_stake,
        });
    }
    Ok(impacts)
}

/// **ADR-0008 Tier 3, the retire family's absolute floor.** Refuse when
/// retiring `volume_label` would take any live version to zero copies
/// (ADR-0012, issue #147).
///
/// **This takes no `force` parameter, structurally**, and that is the
/// design, not an omission. It joins the family `src/volume/binding.rs`
/// documents — `refuse_retired`, `require_named_cartridge`,
/// `refuse_unwitnessed_displacement`, `corroborate_contact` — plus
/// `session.rs`'s `check_tape_contact`/`AlreadySealed`: a caller cannot
/// defeat any of them even by mistake, because there is no argument to
/// pass. ADR-0008 says Tier 3 conditions "must NEVER call
/// [`crate::cli::consent::confirm`]" (see that module's header); routing
/// this one through consent would itself be the bug, since `--yes` would
/// then waive a guard ADR-0008 says nothing may waive.
///
/// The three callers are `volume retire`, `cartridge retire` and
/// `volume compact-finish` — the three commands ADR-0012 names as having
/// shipped the tiers inverted. Each calls this BEFORE reaching any
/// Tier-2 prompt, so no ordering can let consent arrive first.
///
/// **A fourth caller, found later:** `cartridge mark-erased` (issue #289)
/// shipped the same inversion but was not part of ADR-0012's original
/// three — issue #147's sweep did not visit it. It now calls this too,
/// before its own Tier-2 consent branch, for the identical reason.
///
/// `act` names what the operator asked for, in the imperative
/// (`retire volume "L6-0007"`), and `volume_label` is the volume whose
/// coverage is at stake — for a cartridge those differ, and the recovery
/// commands must name the VOLUME.
///
/// Returns `Ok(())` when nothing is at stake, which is the ordinary case:
/// `impacts` carries no `at_stake` rows at all for a quarantined,
/// unsealed or already-retired volume, nor for one holding only released
/// versions.
/// Whether `unit`'s version `version` still has a stage set with live
/// slices — i.e. its ciphertext is still sitting in staging.
///
/// Routed through [`crate::staging::stage_set_has_live_slices`] rather than
/// inlining the status list, so this and `stage create`'s own refusal
/// (`cli::stage.rs`) cannot drift apart; five inlined status lists is how
/// issue #96 happened.
fn version_has_live_stage_set(conn: &Connection, unit: &str, version: i64) -> Result<bool> {
    let statuses: Vec<String> = conn
        .prepare(
            "SELECT ss.status FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             WHERE u.name = ?1 AND s.version = ?2",
        )?
        .query_map(params![unit, version], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(statuses
        .iter()
        .any(|st| crate::staging::stage_set_has_live_slices(st)))
}

pub(crate) fn refuse_last_eligible_copy(
    conn: &Connection,
    act: &str,
    volume_label: &str,
    impacts: &[RetireImpact],
) -> Result<()> {
    // Split by what the version is (#478, ADR-0012 item 128): a `current`
    // one has a copy to replace; one that is not is a span still in
    // progress (the floor admits a non-current version only for a range it
    // alone holds slices of), and its remedy is to finish the span.
    let mut whole: Vec<(&str, i64)> = Vec::new();
    let mut spans: Vec<(&str, i64)> = Vec::new();
    for impact in impacts {
        for version in &impact.at_stake {
            if version.copies_after == 0 {
                let status: String = conn.query_row(
                    "SELECT status FROM snapshots WHERE id = ?1",
                    params![version.snapshot_id],
                    |row| row.get(0),
                )?;
                let at = (impact.unit_name.as_str(), version.version);
                if status == "current" {
                    whole.push(at);
                } else {
                    spans.push(at);
                }
            }
        }
    }
    let doomed: Vec<(&str, i64)> = whole.iter().chain(&spans).copied().collect();
    if doomed.is_empty() {
        return Ok(());
    }

    let named = doomed
        .iter()
        .map(|(unit, version)| {
            if spans.contains(&(*unit, *version)) {
                format!(
                    "unit \"{unit}\" v{version} (a span in progress: this tape holds the only \
                     copy of some of its slices)"
                )
            } else {
                format!("unit \"{unit}\" v{version}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (count, those) = if doomed.len() == 1 {
        ("1 live version".to_string(), "that version with no copy")
    } else {
        (
            format!("{} live versions", doomed.len()),
            "those versions with no copies",
        )
    };

    // One recovery line per DISTINCT unit, and one release line per
    // (unit, version): the operator has to act on each separately, and a
    // single example would leave them guessing at the rest.
    let mut units: Vec<&str> = whole.iter().map(|(unit, _)| *unit).collect();
    units.dedup();
    let copy_out = units
        .iter()
        .map(|unit| format!("    tapectl volume read-slices {unit} --from {volume_label}"))
        .collect::<Vec<_>>()
        .join("\n");
    // Issue #544 part 2 (ADR-0012 item 249): each line is the command that
    // works in this state. `snapshot mark-reclaimable` releases a version no
    // current version supersedes (precondition 1 of
    // `policy::reclaimable::assess`) only under its own `--force`, so that
    // line carries it; where a newer current version exists, the line has
    // none and the command keeps its Tier-2 question about that version.
    // The retire itself stays without a --force, as the text says.
    let mut release_lines = Vec::with_capacity(doomed.len());
    for (unit, version) in &doomed {
        let superseded: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM snapshots s JOIN units u ON u.id = s.unit_id
                             WHERE u.name = ?1 AND s.version > ?2 AND s.status = 'current')",
            params![unit, version],
            |row| row.get(0),
        )?;
        release_lines.push(if superseded {
            format!("    tapectl snapshot mark-reclaimable {unit} --version {version}")
        } else {
            format!("    tapectl snapshot mark-reclaimable {unit} --version {version} --force")
        });
    }
    let release = release_lines.join("\n");
    // Per (unit, VERSION), not per unit: the doomed version need not be the
    // newest — v2 only here while v3 sits elsewhere is a perfectly legal
    // at-stake row — and `stage create` without `--version` takes the
    // latest unstaged one, which would re-copy the version that was never
    // in danger. `snapshot create` is deliberately NOT offered as the first
    // step: under ADR-0012 it mints nothing when content is unchanged, so
    // it cannot reproduce a version the operator still has on disk.
    //
    // Split by whether the version's slices are STILL STAGED, because
    // `stage create --version` refuses exactly then ("already has a stage
    // set with live slices"). That is reachable rather than theoretical:
    // `volume write` leaves every set it writes `staged` and `stage
    // clean` is the release half, so a version written and never released
    // is still staged when this refusal fires. A recipe that hands the
    // operator a command which will be refused is not a recipe.
    let mut restage_lines: Vec<String> = Vec::new();
    let mut already_staged: Vec<String> = Vec::new();
    for (unit, version) in &whole {
        if version_has_live_stage_set(conn, unit, *version)? {
            already_staged.push(format!("unit \"{unit}\" v{version}"));
        } else {
            restage_lines.push(format!(
                "    tapectl stage create {unit} --version {version}"
            ));
        }
    }
    let restage = restage_lines.join("\n");

    // Three shapes, because the honest instruction differs and a single
    // hedged paragraph would make the operator work out which half applies
    // to them mid-incident.
    // The one copy loop (ADR-0012 item 218): init, write and full readback.
    let write_tail =
        "    tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>";
    let on_disk_branch = match (restage.is_empty(), already_staged.is_empty()) {
        // Nothing left in staging: re-stage from the source, if it is there.
        (false, true) => format!(
            "or, if the content is still on disk, stage it again — one line per version \
             at stake — and write that:\n{restage}\n{write_tail}\n"
        ),
        // Everything is still staged: the bytes are already in staging, so
        // `stage create` would be refused and re-staging is not the act.
        (true, false) => format!(
            "or skip the copy-out entirely — {} still {} slices in staging from the \
             write that put {} on this volume, so nothing needs re-staging. Write \
             what is already there:\n{write_tail}\n",
            already_staged.join(", "),
            if already_staged.len() == 1 {
                "has"
            } else {
                "have"
            },
            if already_staged.len() == 1 {
                "it"
            } else {
                "them"
            },
        ),
        // Mixed: name which half is which, then one write covers both.
        (false, false) => format!(
            "or work from what is already staged plus the rest from disk. {} still {} \
             slices in staging and {} nothing re-staged. Stage the others:\n{restage}\n\
             then one write covers both:\n{write_tail}\n",
            already_staged.join(", "),
            if already_staged.len() == 1 {
                "has"
            } else {
                "have"
            },
            if already_staged.len() == 1 {
                "needs"
            } else {
                "need"
            },
        ),
        // Only spans are at stake: no current version to copy (below).
        (true, true) => String::new(),
    };
    let copy_section = if whole.is_empty() {
        String::new()
    } else {
        format!(
            "Make another copy first, then re-run this:\n\
             {copy_out}\n    \
             tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>\n    \
             (a blank or erased cartridge)\n\
             {on_disk_branch}\
             \n"
        )
    };
    // #478 (layout-session.md, "The plan order" and "Promotion and the
    // retire floor"): a span in progress is not a copy to replace but the
    // start of one. The next write lays out the slices the span still owes
    // first, from staging; while the copy floor asks for more than one copy,
    // those include another copy of the slices this tape alone holds.
    let span_section = if spans.is_empty() {
        String::new()
    } else {
        let named_spans = spans
            .iter()
            .map(|(unit, version)| format!("unit \"{unit}\" v{version}"))
            .collect::<Vec<_>>()
            .join(", ");
        let (is, its) = if spans.len() == 1 {
            ("is a version", "its")
        } else {
            ("are versions", "their")
        };
        format!(
            "Finish the span first: {named_spans} {is} still being written across \
             cartridges, not current until every slice is on a sealed volume, and \
             \"{volume_label}\" holds the only copy of some of {its} slices. The next write \
             takes the slices a span still owes first, from staging (it names the `volume \
             read-slices` command for a slice staging no longer has):\n    \
             tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>\n    \
             (a blank or erased cartridge)\n\
             then re-run this once every slice on this tape has a copy on another one. With a \
             copy floor of one copy, finishing the span leaves those slices on this tape \
             alone, and giving the version up is the way.\n\
             \n"
        )
    };

    // Issue #276: when `volume_label` itself is sealed-but-unconfirmed, the
    // cheapest correct first act is neither copying out nor releasing the
    // version — it is re-entering the readback that never completed.
    // `volume resume` either seals the tape (it then counts as a copy and
    // this refusal is re-judged from an ordinary last-copy state),
    // quarantines it (Tier 2 at most, the `volume verify` escape below), or
    // goes inconclusive again (a drive problem, said with the drive per
    // ADR-0012) — every outcome is strictly more informative than accepting
    // this refusal at face value. Additive: every existing paragraph below
    // stays, this one is prepended before them.
    let resume_para = if crate::policy::coverage::is_sealed_but_unconfirmed(conn, volume_label)? {
        format!(
            "\"{volume_label}\" IS physically sealed already — the seal marker is on the \
             tape — but its confirm readback never completed, so the catalog cannot yet \
             count it as a copy. The cheapest thing to try first is re-entering that \
             readback: `tapectl volume resume {volume_label}`. A pass makes it an ordinary \
             sealed copy and this refusal is re-evaluated from there; a quarantine (a \
             drive-proven medium fault) makes it Tier 2 at most; going inconclusive again \
             means the drive, not the tape.\n\
             \n"
        )
    } else {
        String::new()
    };

    Err(TapectlError::Other(format!(
        "cannot {act}: \"{volume_label}\" holds the LAST eligible copy of {count} \
         — {named}.\n\
         \n\
         {resume_para}\
         Going through with that leaves {those} at all: nothing else sealed, unquarantined and \
         unretired carries the content, and no recorded warehouse deposit stands in for \
         it. That is not a thinner safety margin to accept — it is the data ceasing to \
         exist, and ADR-0008 puts it in Tier 3. There is no --force for this, and --yes \
         does not reach it.\n\
         \n\
         {copy_section}\
         {span_section}\
         Or give the version up on purpose — a different statement, with its own command \
         and its own preconditions (its --force, where a line has one, is that command's \
         consent to release a unit's only current version, never this one's):\n\
         {release}\n\
         \n\
         If you are discarding this tape BECAUSE it no longer reads, say that with the drive \
         rather than with the catalog: `tapectl volume verify {volume_label}` quarantines \
         the volume when the failure PROVES the medium is bad — a checksum mismatch, or a \
         block it cannot read where the layout says data lives. A quarantined volume counts \
         for nothing, and discarding it is then Tier 2 at most. If it instead reports a read \
         or transport failure the volume is left untouched on purpose (ADR-0012): that is \
         the drive talking, not the tape, so clean it, check the block size and the cabling, \
         and verify again. A catalog saying \"one copy, unverified\" is telling the truth; \
         \"no copy\" for data nobody has tried to read is not."
    )))
}

/// **ADR-0008 Tier 2, the gate the retire family never had** (issue #147):
/// the retirement leaves a live version below its RESOLVED policy, but
/// above zero.
///
/// Returns one already-formatted fact line per shortfall, for
/// [`crate::cli::consent::confirm`] to display at the moment consent is
/// asked (ADR-0004: the one place the operator is guaranteed to read
/// them). An empty result means every version the act touches stays at or
/// above policy — no prompt, no flag, exactly as before.
///
/// Zero cannot appear here: zero-after-removal is
/// [`refuse_last_eligible_copy`]'s absolute floor, and every caller runs
/// that first. So "degraded but non-zero", ADR-0008's own words for Tier 2,
/// is a property of the ordering rather than a filter written here.
///
/// **Policy comes from the 3-level resolver** (`policy::resolve`: dotfile >
/// archive_set > defaults), never from `config.defaults` directly — a unit
/// that carries its own `min_copies` must be gated on ITS number, not on
/// the fleet default.
///
/// **Locations are judged by NAME, as `audit`, `unit mark-tape-only` and
/// `snapshot mark-reclaimable` judge them** (issue #463; ADR-0012 2026-10-07
/// items 15 and 34), asked of the present tense "after this volume is given
/// up": for each version the act consumes, the locations of the resolved
/// `copies_at` map (#493, ADR-0012 items 149 and 156: an archive set's
/// `required_locations` folded in at one copy each) where it would hold
/// fewer than their target
/// ([`short_of_copies_at`](crate::policy::coverage::short_of_copies_at), the
/// volume pretended away), and — for a tape-only unit — fewer distinct
/// places than `[defaults] min_locations`
/// ([`short_of_location_floor_excluding`](crate::policy::coverage::short_of_location_floor_excluding)).
/// A COUNT of locations is not that question: copies at `home`, `garage` and
/// `offsite`, with `offsite` the volume retired, leave two places and no
/// copy at the required name `offsite`. A map with no target and a status
/// with no place floor mean no location requirement, and silence is then
/// correct rather than a gate on a number nobody set.
///
/// For a tape-only unit the copy floor is multiplied by the one tape-only
/// rule (`policy::coverage::copy_floor`, ADR-0012 2026-10-12 item 43), and so
/// is each location's target (`coverage::location_target`); the place floor
/// is a count of distinct places, which the multiplier never raises (item
/// 46), so its fact carries no multiplier note.
///
/// An unresolvable policy PROPAGATES (issue #105's rule, applied at a
/// destructive moment): tapectl cannot say whether the retirement is within
/// policy, and quietly falling back to the weaker defaults would gate — or
/// fail to gate — against a policy the operator never chose.
pub(crate) fn below_policy_facts(
    conn: &Connection,
    config: &Config,
    impacts: &[RetireImpact],
) -> Result<Vec<String>> {
    use crate::policy::coverage;
    let mut facts = Vec::new();
    for impact in impacts {
        // Nothing at stake, or every touched version is Tier 3's business
        // already: no policy to resolve and nothing to say.
        if impact.at_stake.iter().all(|v| v.copies_after == 0) {
            continue;
        }
        let unit = queries::get_unit_by_name(conn, &impact.unit_name)?
            .ok_or_else(|| TapectlError::UnitNotFound(impact.unit_name.clone()))?;
        let policy = crate::policy::resolve(conn, config, &unit)?;
        let needed_copies = coverage::copy_floor(config, policy.copy_floor_base(), &unit.status);
        let note = coverage::tape_only_note(config, &unit.status);
        let requires = coverage::describe_targets(&policy.copies_at);
        for version in &impact.at_stake {
            if version.copies_after == 0 {
                continue;
            }
            if version.copies_after < needed_copies {
                facts.push(format!(
                    "unit \"{}\" v{} would be left with {}, below its policy of \
                     {needed_copies}{note}",
                    impact.unit_name,
                    version.version,
                    crate::render::plural(version.copies_after, "copy", "copies")
                ));
            }
            // Each version this act consumes coverage from, with the volume
            // it gives up excluded: the scope is that ONE version, because
            // the per-unit form would take the minimum over versions the act
            // never touches.
            let scope = coverage::NamedScope::Snapshot(version.snapshot_id);
            let short = coverage::short_of_copies_at(
                conn,
                config,
                scope,
                &policy,
                &unit.status,
                Some(version.volume_id),
            )?;
            let missing = coverage::locations_without_a_copy(&short);
            if !missing.is_empty() {
                facts.push(format!(
                    "unit \"{}\" v{} would be left with no copy at required {} {} \
                     (policy requires {requires})",
                    impact.unit_name,
                    version.version,
                    if missing.len() == 1 {
                        "location"
                    } else {
                        "locations"
                    },
                    missing.join(", ")
                ));
            }
            // Locations that keep a copy but fewer than their target (a
            // tape-only unit's multiplied one, item 34, or a map's count above
            // 1, #493); a location with none is already named above.
            let partly: Vec<coverage::LocationShort> =
                short.iter().filter(|s| s.copies > 0).cloned().collect();
            if !partly.is_empty() {
                facts.push(format!(
                    "unit \"{}\" v{} would be left with {}{note} (policy requires {requires})",
                    impact.unit_name,
                    version.version,
                    coverage::describe_short_locations(&partly)
                ));
            }
            if let Some(places) = coverage::short_of_location_floor_excluding(
                conn,
                config,
                scope,
                &unit.status,
                Some(version.volume_id),
            )? {
                facts.push(format!(
                    "unit \"{}\" v{} would be left in {}, below the {} that \
                     [defaults] min_locations requires of a tape-only unit",
                    impact.unit_name,
                    version.version,
                    crate::render::plural(places.places, "location", "locations"),
                    places.floor
                ));
            }
        }
    }
    Ok(facts)
}

/// The `--json` shape for ONE piece of remaining-coverage evidence,
/// written once so `volume retire`, `unit mark-tape-only` and
/// `volume compact-finish` cannot drift (issue #99 wired all three).
///
/// `kind` and `deposited_at` are ADDITIVE (issue #73): `last_verified`
/// keeps its meaning and stays `null` for a warehouse deposit, which has
/// never been verified and never will be. A consumer that folded
/// `deposited_at` into `last_verified` would be asserting a verification
/// that did not happen.
pub(crate) fn evidence_json(e: &crate::policy::evidence::CoverageEvidence) -> serde_json::Value {
    serde_json::json!({
        "volume": e.volume_label,
        "kind": match e.kind {
            crate::policy::evidence::EvidenceKind::Tape => "tape",
            crate::policy::evidence::EvidenceKind::WarehouseDeposit => "warehouse_deposit",
        },
        "last_verified": e.last_verified,
        "deposited_at": e.deposited_at,
        "location": e.location,
    })
}

fn retire_impacts_json(impacts: &[RetireImpact]) -> Vec<serde_json::Value> {
    impacts
        .iter()
        .map(|impact| {
            let evidence: Vec<serde_json::Value> =
                impact.evidence.iter().map(evidence_json).collect();
            let now = chrono::Utc::now().naive_utc();
            let evidence_summary =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now);
            // `last_copy_versions` is ADDITIVE (issue #147) and is the ONLY
            // field that answers the Tier-3 question. `remaining_copies`
            // keeps its meaning exactly -- a per-unit count across any
            // snapshot -- and deliberately cannot be read as the tier: a
            // unit can show 2 there and still be losing the last copy of
            // v2 (issue #153), and show 0 there while this retirement
            // removes nothing at all.
            let last_copy_versions: Vec<i64> = impact
                .at_stake
                .iter()
                .filter(|v| v.copies_after == 0)
                .map(|v| v.version)
                .collect();
            serde_json::json!({
                "unit": impact.unit_name,
                "status": impact.unit_status,
                "remaining_copies": impact.other_copies,
                "last_copy_versions": last_copy_versions,
                "evidence": evidence,
                "evidence_summary": evidence_summary,
            })
        })
        .collect()
}

/// The JSON object `volume_retire` emits to stdout when the Tier-2 consent
/// gate refuses. Split out from the call site so its shape — in
/// particular, that `reason` carries the actual refusal text — is
/// directly testable without capturing stdout (issue #38 / H12: "a JSON
/// consumer must be able to see the refusal reason, not just a non-zero
/// exit").
fn retire_refusal_json(
    label: &str,
    impacts: &[RetireImpact],
    at_risk: &[String],
    reason: &str,
) -> serde_json::Value {
    serde_json::json!({
        "volume": label,
        "affected_units": retire_impacts_json(impacts),
        "at_risk_units": at_risk,
        "consent": "refused",
        "reason": reason,
    })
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
    println!("  Affected units:");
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
        // ADR-0008 Tier 3 (issue #147): name the versions this volume is
        // the LAST eligible copy of. In `--dry-run` this is the whole
        // point -- a dry run that stayed silent about an absolute refusal
        // the real run is about to hit would be worse than no dry run.
        for version in impact.at_stake.iter().filter(|v| v.copies_after == 0) {
            println!(
                "      *** v{} — this volume is its LAST eligible copy; retirement is \
                 REFUSED (ADR-0008 Tier 3) ***",
                version.version
            );
        }
        // ADR-0004 Tier 1: display evidence age wherever a destructive
        // operation consumes copy coverage -- never gate, never a flag.
        // Zero-copy units have no evidence to describe (they keep only the
        // ZERO-copies line above).
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                println!("      {line}");
            }
        }
    }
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
#[allow(clippy::too_many_arguments)]
pub fn cartridge_retire(
    conn: &Connection,
    config: &Config,
    barcode: &str,
    reason: Option<&str>,
    force: bool,
    assume_yes: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    let (id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| TapectlError::Other(format!("cartridge \"{barcode}\" not found")))?;

    if status == "retired_permanent" {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "barcode": barcode, "status": status, "changed": false,
            }));
        } else {
            println!("cartridge \"{barcode}\" is already retired_permanent; nothing to do");
        }
        return Ok(());
    }

    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.status FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
         ORDER BY v.label",
    )?;
    let mounted: Vec<(i64, String, String)> = stmt
        .query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let volume_labels: Vec<String> = mounted.iter().map(|(_, l, _)| l.clone()).collect();

    // Issue #461: the volumes this retires with the cartridge, as `volume
    // retire` guards one. A live session on any of them refuses, before
    // anything is read or asked, and nothing is changed. A dry run takes none.
    let _volume_locks = if dry_run {
        Vec::new()
    } else {
        mounted
            .iter()
            .map(|(vol_id, vol_label, _)| {
                crate::staging::lock::acquire_volume_to_change(
                    conn,
                    *vol_id,
                    vol_label,
                    &format!("retire cartridge \"{barcode}\" permanently"),
                )
            })
            .collect::<Result<Vec<_>>>()?
    };

    // One merged impact per unit across every volume on the cartridge.
    //
    // `bind_cartridge` closes every other open mount when it binds, so in
    // practice a cartridge has AT MOST ONE open mount and this loop runs
    // once. The merge is defensive, and it keeps the WORST reading of each
    // unit (the lowest remaining copy count) so it can never under-report
    // risk at the moment consent is asked.
    let mut merged: Vec<RetireImpact> = Vec::new();
    // Kept per-VOLUME as well as merged: the Tier-3 refusal's recovery
    // commands name a volume (`volume read-slices --from <LABEL>`), so the
    // merge — which deliberately keeps only the worst reading per unit —
    // is the wrong shape to refuse from.
    let mut per_volume: Vec<(String, Vec<RetireImpact>)> = Vec::new();
    for (vol_id, vol_label, _) in &mounted {
        let impacts = retire_impacts(conn, *vol_id)?;
        per_volume.push((vol_label.clone(), impacts.clone()));
        for impact in impacts {
            match merged.iter_mut().find(|m| m.unit_name == impact.unit_name) {
                Some(existing) if impact.other_copies < existing.other_copies => {
                    *existing = impact;
                }
                Some(_) => {}
                None => merged.push(impact),
            }
        }
    }
    merged.sort_by(|a, b| a.unit_name.cmp(&b.unit_name));

    let at_risk: Vec<String> = merged
        .iter()
        .filter(|impact| impact.other_copies == 0)
        .map(|impact| impact.unit_name.clone())
        .collect();

    if dry_run {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "barcode": barcode,
                "status": status,
                "volumes_to_retire": volume_labels,
                "affected_units": retire_impacts_json(&merged),
                "at_risk_units": at_risk,
                "dry_run": true,
            }));
        } else {
            print_cartridge_retire_impact(barcode, &status, &volume_labels, &merged, &at_risk);
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let action = format!("retire cartridge \"{barcode}\" permanently");

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147). Before
    // consent, and with no `force` in scope to defeat it. Per volume, so
    // the refusal can name the one whose slices have to be copied off.
    for (vol_label, impacts) in &per_volume {
        if let Err(e) = refuse_last_eligible_copy(conn, &action, vol_label, impacts) {
            let reason_text = e.to_string();
            if json_output {
                return Err(TapectlError::with_json(
                    serde_json::json!({
                        "barcode": barcode,
                        "status": status,
                        "affected_units": retire_impacts_json(&merged),
                        "at_risk_units": at_risk,
                        "consent": "refused",
                        "reason": reason_text,
                    }),
                    e,
                ));
            } else {
                // Impact analysis only; `main` prints the floor's own text
                // once, on stderr. See `volume_retire`.
                print_cartridge_retire_impact(barcode, &status, &volume_labels, &merged, &at_risk);
            }
            return Err(e);
        }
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
    facts.extend(below_policy_facts(conn, config, &merged)?);
    let now = chrono::Utc::now().naive_utc();
    for impact in &merged {
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                facts.push(line);
            }
        }
    }
    for label in &volume_labels {
        facts.push(format!(
            "volume \"{label}\" is on this cartridge and will be retired with it"
        ));
    }
    facts.push(format!(
        "cartridge \"{barcode}\" will never be written again; \
         `tapectl cartridge unretire {barcode}` is the way back if this is a mistake"
    ));

    if let Err(e) = crate::cli::consent::confirm(&action, &facts, force || assume_yes) {
        let reason_text = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(&merged),
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason_text,
                }),
                e,
            ));
        } else {
            // Impact analysis only; see `volume_retire`.
            print_cartridge_retire_impact(barcode, &status, &volume_labels, &merged, &at_risk);
        }
        return Err(e);
    }

    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that writes the change, as `volume_retire` does.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let giving_up: Vec<(i64, &str)> = mounted
        .iter()
        .map(|(vol_id, label, _)| (*vol_id, label.as_str()))
        .collect();
    if let Err(e) = refuse_if_the_floor_moved(&tx, &action, &giving_up) {
        drop(tx);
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
    tx.execute(
        "UPDATE cartridges SET status = 'retired_permanent' WHERE id = ?1",
        params![id],
    )?;
    if let Some(reason) = reason {
        // Append, never overwrite: the note is a maintenance log, and the
        // reason a cartridge was retired is exactly the sort of thing that
        // must not silently replace what someone wrote before it.
        let line = format!(
            "[{}] retired_permanent: {reason}",
            chrono::Utc::now().format("%Y-%m-%d")
        );
        tx.execute(
            "UPDATE cartridges
             SET notes = CASE WHEN notes IS NULL OR notes = '' THEN ?1
                              ELSE notes || char(10) || ?1 END
             WHERE id = ?2",
            params![line, id],
        )?;
    }
    // `log_event` rather than `log_field_change`, for the `details` column:
    // the reason a cartridge was declared unfit is the single most useful
    // thing in its audit trail, and the field-change helper has no room for
    // it (its last parameter is a tenant id).
    events::log_event(
        &tx,
        "cartridge",
        id,
        Some(barcode),
        "retired",
        Some("status"),
        Some(&status),
        Some("retired_permanent"),
        reason,
        None,
    )?;
    for (vol_id, label, prior) in &mounted {
        tx.execute(
            "UPDATE volumes SET status = 'retired' WHERE id = ?1",
            params![vol_id],
        )?;
        events::log_event(
            &tx,
            "volume",
            *vol_id,
            Some(label),
            "retired",
            Some("status"),
            Some(prior),
            Some("retired"),
            Some(&format!(
                "cartridge \"{barcode}\" was retired permanently (ADR-0011); \
                 this volume's medium must never be written again"
            )),
            None,
        )?;
    }
    tx.commit()?;

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode,
            "status": "retired_permanent",
            "volumes_retired": volume_labels,
            "affected_units": retire_impacts_json(&merged),
            "at_risk_units": at_risk,
            "changed": true,
        }));
    } else {
        print_cartridge_retire_impact(barcode, &status, &volume_labels, &merged, &at_risk);
        println!("  Cartridge \"{barcode}\" retired permanently.");
        for label in &volume_labels {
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
    println!("  Affected units:");
    if impacts.is_empty() {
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
        // ADR-0008 Tier 3 (issue #147): name the versions this cartridge
        // carries the last eligible copy of, same as `volume retire`.
        for version in impact.at_stake.iter().filter(|v| v.copies_after == 0) {
            println!(
                "      *** v{} — this cartridge holds its LAST eligible copy; retirement \
                 is REFUSED (ADR-0008 Tier 3) ***",
                version.version
            );
        }
        // ADR-0004 Tier 1: evidence age is displayed wherever a destructive
        // operation consumes coverage, and never gates.
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                println!("      {line}");
            }
        }
    }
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
    println!("  Affected units:");
    if impacts.is_empty() {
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
        // ADR-0008 Tier 3 (issue #147, #289): name the versions this
        // cartridge holds the last eligible copy of, same as
        // `print_cartridge_retire_impact`.
        for version in impact.at_stake.iter().filter(|v| v.copies_after == 0) {
            println!(
                "      *** v{} — this cartridge holds its LAST eligible copy; marking it \
                 erased is REFUSED (ADR-0008 Tier 3) ***",
                version.version
            );
        }
        // ADR-0004 Tier 1: evidence age is displayed wherever a destructive
        // operation consumes coverage, and never gates.
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                println!("      {line}");
            }
        }
    }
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
/// `retire_refusal_json` pattern above).
pub fn cartridge_mark_erased(
    conn: &Connection,
    barcode: &str,
    force: bool,
    assume_yes: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    let (id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| TapectlError::Other(format!("cartridge \"{barcode}\" not found")))?;

    // ADR-0011 (corrected 2026-09-14): `cartridge unretire` REPLACED
    // mark-erased as the way back from `retired_permanent` -- the
    // lifecycle diagram draws no edge from that state through this
    // command. This is a fact about the medium, not a risk to accept, so
    // -- structurally like `binding::refuse_retired` on the write path --
    // it takes no `force`/`--yes` parameter at all and is checked before
    // the consent branch below (issue #207).
    if status == "retired_permanent" {
        return Err(TapectlError::Other(format!(
            "cartridge \"{barcode}\" is retired_permanent and cannot be marked erased: \
             that would also return it to available, and no amount of consent makes a \
             medium declared permanently unfit fit again (ADR-0011) -- there is no \
             --force/--yes for this. If the cartridge is in fact usable, say so with \
             `tapectl cartridge unretire {barcode}`, \
             which is the way back."
        )));
    }

    // Currently-mounted volume(s), if any -- these physically lose their
    // data the instant the cartridge is erased, so they move to
    // 'erased' regardless of which path (pending_erase, or an override)
    // got us here.
    let mut stmt = conn.prepare(
        "SELECT v.id, v.label FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL",
    )?;
    let mounted_volumes: Vec<(i64, String)> = stmt
        .query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let volume_labels: Vec<String> = mounted_volumes.iter().map(|(_, l)| l.clone()).collect();

    // Issue #461: as `cartridge retire` — the volumes this records erased are
    // guarded against a live session, which would seal one of them after.
    let _volume_locks = if dry_run {
        Vec::new()
    } else {
        mounted_volumes
            .iter()
            .map(|(vol_id, vol_label)| {
                crate::staging::lock::acquire_volume_to_change(
                    conn,
                    *vol_id,
                    vol_label,
                    &format!("mark cartridge \"{barcode}\" erased"),
                )
            })
            .collect::<Result<Vec<_>>>()?
    };

    // ADR-0008 Tier-3 impact analysis (issue #289), computed unconditionally
    // and BEFORE the dry-run return -- same shape `cartridge_retire` builds.
    // Kept per-VOLUME (`per_volume`) because the floor's recovery commands
    // name a volume (`volume read-slices --from <LABEL>`), and separately
    // MERGED by unit (`merged`, worst reading kept) for display and `--json`,
    // exactly as `cartridge_retire` does.
    let mut per_volume: Vec<(String, Vec<RetireImpact>)> = Vec::new();
    let mut merged: Vec<RetireImpact> = Vec::new();
    for (vol_id, vol_label) in &mounted_volumes {
        let impacts = retire_impacts(conn, *vol_id)?;
        per_volume.push((vol_label.clone(), impacts.clone()));
        for impact in impacts {
            match merged.iter_mut().find(|m| m.unit_name == impact.unit_name) {
                Some(existing) if impact.other_copies < existing.other_copies => {
                    *existing = impact;
                }
                Some(_) => {}
                None => merged.push(impact),
            }
        }
    }
    merged.sort_by(|a, b| a.unit_name.cmp(&b.unit_name));

    let at_risk: Vec<String> = merged
        .iter()
        .filter(|impact| impact.other_copies == 0)
        .map(|impact| impact.unit_name.clone())
        .collect();

    if dry_run {
        if json_output {
            let mut obj = serde_json::json!({
                "barcode": barcode,
                "status": status,
                "volumes_to_erase": volume_labels,
                "affected_units": retire_impacts_json(&merged),
                "at_risk_units": at_risk,
            });
            obj["dry_run"] = serde_json::json!(true);
            crate::render::print_json(&obj);
        } else {
            println!("would mark cartridge \"{barcode}\" erased (currently: {status})");
            for label in &volume_labels {
                println!("  would move volume \"{label}\" to \"erased\"");
            }
            print_mark_erased_impact(barcode, &status, &volume_labels, &merged, &at_risk);
            println!("DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let action = format!("mark cartridge \"{barcode}\" erased");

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
    for (vol_label, impacts) in &per_volume {
        if let Err(e) = refuse_last_eligible_copy(conn, &action, vol_label, impacts) {
            let reason = e.to_string();
            if json_output {
                return Err(TapectlError::with_json(
                    serde_json::json!({
                        "barcode": barcode,
                        "status": status,
                        "affected_units": retire_impacts_json(&merged),
                        "at_risk_units": at_risk,
                        "consent": "refused",
                        "reason": reason,
                    }),
                    e,
                ));
            } else {
                // Impact analysis only; `main` prints the floor's own text
                // once, on stderr. See `cartridge_retire`.
                print_mark_erased_impact(barcode, &status, &volume_labels, &merged, &at_risk);
            }
            return Err(e);
        }
    }

    // ADR-0008 Tier 2: the normal path (cartridge already pending_erase)
    // needs no consent at all -- it's the expected end of the retire ->
    // erase -> mark-erased lifecycle. Any OTHER status is a
    // precondition violation and needs an explicit override.
    if status != "pending_erase" {
        let facts = mark_erased_consent_facts(barcode, &status, &volume_labels);
        if let Err(e) = crate::cli::consent::confirm(&action, &facts, force || assume_yes) {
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
    // transaction that records the erase, as `volume_retire` does. Here and
    // not in `record_cartridge_erased`, which `cartridge erase` and `volume
    // rewrite` share and which writes only.
    before_the_commit();
    let tx = crate::db::busy::immediate_tx(conn)?;
    let giving_up: Vec<(i64, &str)> = mounted_volumes
        .iter()
        .map(|(vol_id, label)| (*vol_id, label.as_str()))
        .collect();
    if let Err(e) = refuse_if_the_floor_moved(&tx, &action, &giving_up) {
        drop(tx);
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
    let volume_ids: Vec<i64> = mounted_volumes.iter().map(|(v, _)| *v).collect();
    record_cartridge_erased(&tx, id, barcode, &status, &volume_ids, "available", None)?;
    tx.commit()?;

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode, "status": "available", "volumes_erased": volume_labels,
        }));
    } else {
        println!("cartridge \"{barcode}\" marked as erased (available for reuse)");
        for label in &volume_labels {
            println!("  volume \"{label}\" marked erased");
        }
    }
    Ok(())
}

/// The catalog half of "the bytes on this cartridge are gone", shared by
/// `cartridge mark-erased` (the operator's statement) and `cartridge erase`
/// (tapectl's own, after it erased the tape and read it back blank; ADR-0012
/// 2026-10-12 item 51). The caller holds the transaction and has already
/// passed every refusal; this only writes:
///
/// - the cartridge to `new_status` — `available`, or, for `cartridge erase`
///   on a `retired_permanent` cartridge (erased before it leaves the
///   operator's hands), its own status unchanged: erasing a medium declared
///   unfit does not make it fit (ADR-0011);
/// - every open mount on it closed;
/// - each of `erased_volume_ids` to `erased`, with an `erased` event on the
///   volume naming its label and the status it had (#606 R-2), as `cartridge
///   retire` and `cartridge erase`'s unknown-cartridge branch record theirs;
///   a volume already `erased` is not logged again;
/// - one `erased` event on the cartridge, `details` carrying what the
///   caller knows about the act (`cartridge erase`: the mode, the contact,
///   what File 0 said). Each volume's row carries the same `details`, or,
///   with none (`cartridge mark-erased`), a line naming the cartridge.
pub(crate) fn record_cartridge_erased(
    tx: &Connection,
    cartridge_id: i64,
    barcode: &str,
    prior_status: &str,
    erased_volume_ids: &[i64],
    new_status: &str,
    details: Option<&str>,
) -> Result<()> {
    tx.execute(
        "UPDATE cartridges SET status = ?2 WHERE id = ?1",
        params![cartridge_id, new_status],
    )?;
    tx.execute(
        "UPDATE cartridge_volumes SET unmounted_at = datetime('now')
         WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
        params![cartridge_id],
    )?;
    let volume_details = details.map(str::to_string).unwrap_or_else(|| {
        format!(
            "cartridge \"{barcode}\" was marked erased (`cartridge mark-erased`); this \
             volume's bytes are no longer on it"
        )
    });
    for vol_id in erased_volume_ids {
        // Read BEFORE the change, so the row records the real transition.
        let (label, prior): (String, String) = tx.query_row(
            "SELECT label, status FROM volumes WHERE id = ?1",
            params![vol_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "UPDATE volumes SET status = 'erased' WHERE id = ?1",
            params![vol_id],
        )?;
        if prior != "erased" {
            events::log_event(
                tx,
                "volume",
                *vol_id,
                Some(&label),
                "erased",
                Some("status"),
                Some(&prior),
                Some("erased"),
                Some(&volume_details),
                None,
            )?;
        }
    }
    events::log_event(
        tx,
        "cartridge",
        cartridge_id,
        Some(barcode),
        "erased",
        Some("status"),
        Some(prior_status),
        Some(new_status),
        details,
        None,
    )?;
    Ok(())
}

/// `volumes.status` values the live CHECK admits -- migration 032's
/// (`032_drop_volume_status_full.sql`, ADR-0012 amendment 2026-10-07 item
/// 16), which dropped `'full'` after 026 had dropped `'blank'` and
/// `'missing'` (issue #362) and 017 `'quarantined'`. A status recovered
/// from `events.old_value` is checked against this SAME set before ever
/// being written back to `status`, for the identical reason 017's own
/// migrating subquery does (see its header): an unfiltered read of older
/// history can legally carry a value the CHECK no longer admits, and
/// writing that straight back trips it (issue #250).
const LEGAL_VOLUME_STATUSES: [&str; 5] = ["initialized", "active", "retired", "erased", "sealed"];

/// Issue #287: [`LEGAL_VOLUME_STATUSES`] hand-copies the set the `volumes`
/// table's own CHECK constraint permits, and nothing pinned the two
/// together. Migrations are forward-only and this archive is about to take
/// production data, so the drift window is every future migration, forever.
///
/// **This is deliberately NOT routed through `policy::coverage`** — that
/// module owns coverage PREDICATES ("does this count as a copy"), and this
/// is a LEGALITY filter ("may this string be written to the column"). The
/// third review's completeness critic made that call and it is preserved
/// here rather than re-argued.
///
/// The test reads the live CHECK out of `sqlite_master` instead of
/// restating the list, so it follows the schema rather than duplicating it
/// a third time. Both drift directions fail:
///   * a status the schema permits but the constant omits — which produces
///     a WRONG REFUSAL, the direction an insert-probe test cannot catch;
///   * a status in the constant the schema has dropped — accepted by the
///     CLI, then rejected by SQLite as a raw constraint violation.
#[cfg(test)]
mod legal_volume_statuses_match_the_schema {
    use super::LEGAL_VOLUME_STATUSES;
    use std::collections::BTreeSet;

    /// Pull `CHECK(status IN ('a','b',...))` out of a `CREATE TABLE`
    /// statement and return the quoted values.
    ///
    /// Scans for the `status` column's own CHECK specifically: `volumes`
    /// also carries one for `observed_condition` (migration 017), and a
    /// looser search would happily compare against the wrong one and pass.
    fn check_set(create_sql: &str) -> BTreeSet<String> {
        let flat = create_sql.replace('\n', " ");
        let needle = "CHECK(status IN (";
        let start = flat
            .find(needle)
            .or_else(|| flat.find("CHECK (status IN ("))
            .unwrap_or_else(|| {
                panic!("no `CHECK(status IN (...))` found on volumes; schema was: {flat}")
            });
        let rest = &flat[start..];
        let open = rest.find("IN (").expect("IN (") + 4;
        let close = rest[open..].find(')').expect("closing paren") + open;
        rest[open..close]
            .split(',')
            .map(|tok| tok.trim().trim_matches('\'').to_string())
            .filter(|t| !t.is_empty())
            .collect()
    }

    #[test]
    fn the_constant_equals_the_volumes_status_check() {
        let conn = crate::db::open_memory().unwrap();
        let create_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'volumes'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        let schema: BTreeSet<String> = check_set(&create_sql);
        let constant: BTreeSet<String> = LEGAL_VOLUME_STATUSES
            .iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(
            constant,
            schema,
            "\n`LEGAL_VOLUME_STATUSES` and the `volumes.status` CHECK have drifted.\n\
             THE SCHEMA IS AUTHORITATIVE: a migration changed the CHECK and the constant \
             was not updated (or vice versa).\n\
             Only in the constant (the CLI would accept these, then SQLite would reject \
             the write): {:?}\n\
             Only in the schema (the CLI would refuse these though the database permits \
             them): {:?}\n",
            constant.difference(&schema).collect::<Vec<_>>(),
            schema.difference(&constant).collect::<Vec<_>>()
        );
    }

    /// The parser is the part of the test above that can silently stop
    /// working — a CHECK it fails to locate, or one it locates loosely
    /// enough to match `observed_condition`'s, would make the comparison
    /// meaningless rather than red. Pin it against both shapes.
    #[test]
    fn the_check_parser_finds_the_status_clause_and_not_its_neighbour() {
        let sql = "CREATE TABLE volumes (\n  status TEXT NOT NULL DEFAULT 'blank'\n    \
                   CHECK(status IN ('blank','sealed')),\n  observed_condition TEXT \
                   NOT NULL DEFAULT 'ok'\n    CHECK(observed_condition IN \
                   ('ok','quarantined'))\n)";
        let got = check_set(sql);
        assert_eq!(
            got,
            ["blank", "sealed"]
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>(),
            "must read the status CHECK, not observed_condition's"
        );
    }
}

/// What [`cartridge_unretire`] should do with one volume's pre-retirement
/// status, recovered from the `events` audit trail (issue #250).
struct VolumeUnretirePlan {
    /// `Some(status)` when a legal status was recovered and should be
    /// written back to `volumes.status`; `None` when nothing usable was
    /// found and the volume is left exactly as it is (`'retired'`).
    restore_status: Option<String>,
    /// True when the most recent retirement event's `old_value` was itself
    /// `'quarantined'`. Migration 017 only rewrote rows whose `status` WAS
    /// `'quarantined'` at migration time; this volume's was already
    /// `'retired'` by then, so 017 never touched it and the fact survives
    /// only here. It must be recovered into `observed_condition` -- the
    /// column that now owns it -- never dropped: `policy::coverage`'s
    /// `eligible` predicate consults `observed_condition`, so silently
    /// losing this would return a volume the operator once proved bad to
    /// full service.
    recovered_quarantine: bool,
}

/// Reads the most recent `action = 'retired', field = 'status'` event for
/// `vol_id` and decides what [`cartridge_unretire`] should restore.
///
/// Three shapes, all reachable purely from history already on disk (no new
/// column, no migration):
///
/// - The common case: `old_value` is already a legal status (including a
///   `'retired' -> 'retired'` self-loop for a volume that was independently
///   retired before its cartridge was) -- restore to it verbatim, same as
///   before this fix.
/// - `old_value` is specifically `'quarantined'` -- the legacy shape this
///   issue exists for. The pre-quarantine status is a SEPARATE, earlier
///   `events` row: the verify path (`quarantine_on_medium_evidence`,
///   pre-017) always logged `field = 'status', new_value = 'quarantined'`
///   when it fired, so walking back to that row (filtered to the same
///   legal set, for the same reason 017 filters it -- a verify-while
///   -already-quarantined self-loop can legally read `'quarantined' ->
///   'quarantined'` too) recovers the true prior status whenever that
///   event exists. When it does not, the quarantine can only have come
///   from one of `session.rs`'s three write-path writers, which quarantine
///   a session that never reached `seal` and (pre-017, like post-017) log
///   no event at all -- migration 017's header gives exactly this shape
///   its documented fallback, `'initialized'`, and the same reasoning
///   applies here: `observed_condition`, not `status`, is what blocks the
///   write path, so `'initialized'` does not silently become writable
///   again. Both branches are therefore fully recoverable -- there is no
///   "give up" case for a genuine `'quarantined'` old_value.
/// - `old_value` is NULL (no event at all) or an unrecognized, hand-edited
///   value that is neither a legal status nor `'quarantined'` -- honestly
///   left alone (`restore_status: None`), exactly as a missing event
///   always has been. A garbage value is not assumed to mean quarantine.
fn plan_volume_unretire(conn: &Connection, vol_id: i64) -> Result<VolumeUnretirePlan> {
    let raw_prior: Option<String> = conn
        .query_row(
            "SELECT old_value FROM events
             WHERE entity_type = 'volume' AND entity_id = ?1
               AND action = 'retired' AND field = 'status'
             ORDER BY id DESC LIMIT 1",
            params![vol_id],
            |row| row.get(0),
        )
        .optional()?;

    match raw_prior.as_deref() {
        Some(v) if LEGAL_VOLUME_STATUSES.contains(&v) => Ok(VolumeUnretirePlan {
            restore_status: raw_prior,
            recovered_quarantine: false,
        }),
        Some("quarantined") => {
            // Built from `LEGAL_VOLUME_STATUSES` rather than a second
            // hardcoded literal, so the two can never drift apart: every
            // member is one of our own fixed lowercase-ASCII literals, not
            // external input, so string-building the `IN (...)` list is
            // safe.
            let legal_list = LEGAL_VOLUME_STATUSES
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT old_value FROM events
                 WHERE entity_type = 'volume' AND entity_id = ?1
                   AND field = 'status' AND new_value = 'quarantined'
                   AND old_value IN ({legal_list})
                 ORDER BY id DESC LIMIT 1"
            );
            let pre_quarantine: Option<String> = conn
                .query_row(&sql, params![vol_id], |row| row.get(0))
                .optional()?;
            let restore_status = Some(pre_quarantine.unwrap_or_else(|| "initialized".to_string()));
            Ok(VolumeUnretirePlan {
                restore_status,
                recovered_quarantine: true,
            })
        }
        _ => Ok(VolumeUnretirePlan {
            restore_status: None,
            recovered_quarantine: false,
        }),
    }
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
/// header describes fixing in its migrating subquery. [`plan_volume_unretire`]
/// checks the SAME legal set 017's CHECK enforces before ever writing to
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
pub fn cartridge_unretire(
    conn: &Connection,
    barcode: &str,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    let (id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| TapectlError::Other(format!("cartridge \"{barcode}\" not found")))?;

    if status != "retired_permanent" {
        return Err(TapectlError::Other(format!(
            "cartridge \"{barcode}\" is not retired_permanent (status: \"{status}\"); \
             nothing to unretire"
        )));
    }

    let prior_cartridge_status: Option<String> = conn
        .query_row(
            "SELECT old_value FROM events
             WHERE entity_type = 'cartridge' AND entity_id = ?1
               AND action = 'retired' AND field = 'status'
             ORDER BY id DESC LIMIT 1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let cartridge_event_found = prior_cartridge_status.is_some();
    let restored_cartridge_status =
        prior_cartridge_status.unwrap_or_else(|| "available".to_string());

    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.status FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
         ORDER BY v.label",
    )?;
    let mounted: Vec<(i64, String, String)> = stmt
        .query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    // Only volumes still `retired` are this command's business: anything
    // else (already erased, or moved on some other route since) is not
    // this retirement's doing to undo.
    let mut restorable: Vec<(i64, String, VolumeUnretirePlan)> = Vec::new();
    for (vol_id, label, vol_status) in &mounted {
        if vol_status != "retired" {
            continue;
        }
        let plan = plan_volume_unretire(conn, *vol_id)?;
        restorable.push((*vol_id, label.clone(), plan));
    }
    let volumes_restored: Vec<(String, String)> = restorable
        .iter()
        .filter_map(|(_, label, plan)| {
            plan.restore_status
                .as_ref()
                .map(|s| (label.clone(), s.clone()))
        })
        .collect();
    let volumes_not_restored: Vec<String> = restorable
        .iter()
        .filter(|(_, _, plan)| plan.restore_status.is_none())
        .map(|(_, label, _)| label.clone())
        .collect();
    let volumes_quarantine_recovered: Vec<String> = restorable
        .iter()
        .filter(|(_, _, plan)| plan.recovered_quarantine)
        .map(|(_, label, _)| label.clone())
        .collect();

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
            for (label, prior) in &volumes_restored {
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
            for label in &volumes_not_restored {
                println!(
                    "  volume \"{label}\" would be LEFT AS \"retired\" -- no retirement \
                     event found to recover its prior status"
                );
            }
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE cartridges SET status = ?1 WHERE id = ?2",
        params![restored_cartridge_status, id],
    )?;
    events::log_field_change(
        &tx,
        "cartridge",
        id,
        barcode,
        "unretired",
        "status",
        Some(&status),
        &restored_cartridge_status,
        None,
    )?;
    for (vol_id, label, plan) in &restorable {
        if let Some(prior_status) = &plan.restore_status {
            tx.execute(
                "UPDATE volumes SET status = ?1 WHERE id = ?2",
                params![prior_status, vol_id],
            )?;
            events::log_field_change(
                &tx,
                "volume",
                *vol_id,
                label,
                "unretired",
                "status",
                Some("retired"),
                prior_status,
                None,
            )?;
        }
        if plan.recovered_quarantine {
            // Read the CURRENT condition inside the transaction rather than
            // assuming 'ok' -- issue #250's documented scenario always has
            // it, but nothing enforces that, and the logged `old_value`
            // must be the true one.
            let previous_condition: String = tx.query_row(
                "SELECT observed_condition FROM volumes WHERE id = ?1",
                params![vol_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                params![vol_id],
            )?;
            events::log_field_change(
                &tx,
                "volume",
                *vol_id,
                label,
                "unretired",
                "observed_condition",
                Some(&previous_condition),
                "quarantined",
                None,
            )?;
        }
    }
    tx.commit()?;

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
        for (label, prior) in &volumes_restored {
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
        for label in &volumes_not_restored {
            println!(
                "  volume \"{label}\" left as \"retired\" -- no retirement event found to \
                 recover its prior status"
            );
        }
    }
    Ok(())
}

/// Issue #153 / ADR-0012: which of a unit's `'current'` versions has the
/// FEWEST copies, and how many. `copy_count_expr` under
/// `CoverageScope::Unit { current_only: true }` already returns exactly
/// this minimum as a single number ("a unit is as covered as its
/// least-covered live version") — this answers the operator's next
/// question, staring at that number: WHICH version, out of how many.
struct ThinnestCurrentVersion {
    version: i64,
    copies: i64,
    total_current_versions: i64,
}

impl ThinnestCurrentVersion {
    /// A standalone-safe evidence line (the #91 lesson: this is printed
    /// with zero surrounding context, so it must read as true alone).
    /// Naming the VERSION — not the unit — is load-bearing: "coverage
    /// rests on 1 copy" would misread as the unit's overall coverage,
    /// when `copy_count` (the unit-wide minimum, printed alongside this)
    /// already IS that number; this line exists only to say which
    /// version it came from.
    fn describe(&self) -> String {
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
fn thinnest_current_version(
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

/// `unit mark-tape-only`'s fact for a newest version that no tape in
/// service holds as a copy (#606 R-1): one that is not `current`, or is
/// `current` with no copy left. `None` for a current version with a copy.
fn newest_version_fact(version: i64, status: &str, copies: i64) -> Option<String> {
    let says = match status {
        "current" if copies > 0 => return None,
        "current" => "has no copy on a volume in service (each one is retired, erased or \
                      quarantined)"
            .to_string(),
        "created" => "was never staged, so it is on no tape".to_string(),
        "staged" => "is staged and not yet written, so it is on no tape (its slices in \
                     staging are not a copy)"
            .to_string(),
        "reclaimable" => "is reclaimable: its copies are released, and are not counted".to_string(),
        "purged" => "is purged: no tape holds it".to_string(),
        other => format!("is {other}, not current"),
    };
    Some(format!(
        "the unit's newest version v{version} {says}: the content on disk now is not on tape"
    ))
}

/// Mark a unit as tape-only with enforcement.
///
/// `force` is ADR-0008's Tier-2 confirmation for this command: it answers
/// the consent prompt in advance, as the global `--yes` does for every
/// Tier-2 prompt — a caller holding `--yes` passes `force || yes`, the
/// shape `volume compact-finish` uses. It never reaches the Tier-3
/// never-archived refusal.
pub fn unit_mark_tape_only(
    conn: &Connection,
    config: &Config,
    unit_name: &str,
    force: bool,
    json_output: bool,
) -> Result<()> {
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

    // TIER 2 (ADR-0008): degraded but non-zero coverage — each shortfall is
    // a fact, and any fact at all sends this through the one consent gate
    // (`cli::consent::confirm`: prompt on a terminal; `--force`/`--yes`
    // confirm in advance; a non-interactive run without either refuses with
    // the facts). A compliant unit has no facts and never reaches the gate,
    // so a scripted run of a policy-meeting unit is not blocked.
    //
    // Issue #89 / ADR-0004 interaction, as the CTO's ruling of 2026-11-24
    // (#606 C-1) now has it: `copy_count` above excludes ineligible
    // (quarantined/retired/erased/missing) volumes, and so does the
    // any-version count the Tier-3 guard above refuses on. A unit whose
    // every copy has become ineligible has no copy on any tape and is
    // refused there, with no override; the coordinator's earlier decision
    // that a quarantined-only unit stays Tier 2 is superseded by the ruling's
    // definition of a copy. What reaches here has at least one copy, so a
    // shortfall below is degraded coverage, Tier 2 and confirmable.
    let mut facts: Vec<String> = Vec::new();
    if copy_count < min_copies {
        facts.push(format!(
            "insufficient copies: {copy_count} < {min_copies} required by unit \
             \"{unit_name}\"'s policy{tape_only_note}"
        ));
        // Which version the shortfall is on — only worth a line when the
        // unit carries more than one current version.
        if let Some(t) = thinnest_version
            .as_ref()
            .filter(|t| t.total_current_versions > 1)
        {
            facts.push(format!("  {}", t.describe()));
        }
    }
    if let Some(short) = place_shortfall {
        facts.push(format!(
            "insufficient locations: {} < {} required ([defaults] location floor)",
            short.places, short.floor
        ));
    }
    if !missing_locations.is_empty() {
        facts.push(format!(
            "insufficient locations: no copy at required {} {} (policy requires {})",
            if missing_locations.len() == 1 {
                "location"
            } else {
                "locations"
            },
            missing_locations.join(", "),
            crate::policy::coverage::describe_targets(&policy.copies_at)
        ));
    } else if !short_locations.is_empty() {
        facts.push(format!(
            "insufficient locations: has {}{tape_only_note} (policy requires {})",
            crate::policy::coverage::describe_short_locations(&short_locations),
            crate::policy::coverage::describe_targets(&policy.copies_at)
        ));
    }
    // Dirty is Tier 2, not Tier 3: the tape copy is stale relative to
    // disk, but it exists. An operator may legitimately know the delta
    // is junk. `tape_only` is the signal that local data may be deleted,
    // so a stale copy still warrants asking by default.
    if let Some(p) = &pending {
        use crate::collection::fingerprint::PendingReason;
        match p.reason {
            PendingReason::Dirty => facts.push(format!(
                "unit is dirty: on-disk contents changed since the last snapshot — {}",
                p.changes.describe()
            )),
            // #529: the source equals its newest snapshot, which no tape
            // holds: the older version on tape is not what is on disk.
            PendingReason::Unstaged => facts.push(
                "unit is unstaged: its newest snapshot was never staged, so the \
                 content on disk now is on no tape"
                    .to_string(),
            ),
            PendingReason::New => {}
        }
    }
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
    let unstaged_said = pending.as_ref().is_some_and(|p| {
        matches!(
            p.reason,
            crate::collection::fingerprint::PendingReason::Unstaged
        )
    });
    if let Some(fact) = newest_version_fact(newest_version, &newest_status, newest_copies) {
        // `created` with the source equal to it is the Unstaged line already.
        if !(newest_status == "created" && unstaged_said) {
            facts.push(fact);
        }
    }
    if !facts.is_empty() {
        if let Some(line) = &evidence_summary {
            facts.push(line.clone());
        }
        // `force` is the caller's OR of `--force` and the global `--yes`
        // (`cli::unit::run`, issue #348), so the line names both.
        facts.push("(`--force` or `--yes` confirms this in advance)".to_string());
        crate::cli::consent::confirm(
            &format!("mark unit \"{unit_name}\" tape-only"),
            &facts,
            force,
        )?;
    }

    // The status and its audit row are one transaction (#606 R-6), as the
    // other state changes in this file are: an event that cannot be written
    // (a busy database, which invites a retry) leaves the status as it was,
    // never `tape_only` with no row saying from what.
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE units SET status = 'tape_only' WHERE id = ?1",
        params![unit.id],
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

    if json_output {
        let evidence_json: Vec<serde_json::Value> = evidence.iter().map(evidence_json).collect();
        let thinnest_json = thinnest_version.as_ref().map(|t| {
            serde_json::json!({
                "version": t.version,
                "copies": t.copies,
                "total_current_versions": t.total_current_versions,
                "note": t.describe(),
            })
        });
        crate::render::print_json(&serde_json::json!({
            "unit": unit_name,
            "status": "tape_only",
            "copies": copy_count,
            "locations": location_count,
            "evidence": evidence_json,
            "evidence_summary": evidence_summary,
            "thinnest_current_version": thinnest_json,
        }));
    } else {
        println!(
            "unit \"{unit_name}\" marked tape-only ({}, {})",
            crate::render::plural(copy_count, "copy", "copies"),
            crate::render::plural(location_count, "location", "locations"),
        );
        if let Some(t) = &thinnest_version {
            println!("  {}", t.describe());
        }
        if let Some(line) = &evidence_summary {
            println!("  {line}");
        }
    }
    Ok(())
}

/// Export encrypted slices to a directory.
pub fn export_unit(
    conn: &Connection,
    unit_name: &str,
    dest_dir: &str,
    json_output: bool,
    dry_run: bool,
) -> Result<()> {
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
        "SELECT COALESCE(SUM(w.status = 'completed'), 0), COALESCE(SUM(w.status = 'range'), 0)
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         WHERE ss.snapshot_id = ?1 AND w.status IN ('completed', 'range')",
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
            "snapshot v{version} has {}: a run of its slices is on tape, part of a version \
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
/// running now and from a pending `volume rewrite` (`staging::clean`'s
/// `drop_held`); a delete also takes the record, so it refuses a session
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
    use crate::staging::clean::{
        live_session_labels, pending_rewrite_hold, reconfirmable_aborted_on,
    };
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
        if let Some(hold) = pending_rewrite_hold(conn, set)? {
            return Ok(Some(format!(
                "{what}'s staged slices are held by the rewrite of volume \"{}\", and may be \
                 the only copy until \"{}\" has passed a full readback — cannot delete. \
                 Finish the rewrite with `{}`",
                hold.source,
                hold.destination,
                hold.resume_command()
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

/// Delete an unwritten snapshot.
pub fn snapshot_delete(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    force: bool,
    json_output: bool,
) -> Result<()> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // A-5 (#613), a sibling of #540: what the delete checks (no write on
    // tape, no session holding the staged slices, `--force` for staged
    // data) and the paths it collects are read INSIDE the immediate
    // transaction that deletes, so a write cannot reach the tape, or be
    // planned, between the checks and the cascade. A refusal drops the
    // transaction, which rolls back nothing written.
    let tx = crate::db::busy::immediate_tx(conn)?;

    let (snap_id, status): (i64, String) = tx
        .query_row(
            "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| {
            TapectlError::Other(format!("snapshot v{version} not found for \"{unit_name}\""))
        })?;

    // Check if snapshot has been written to tape: a completed write, or a
    // range of one (#478), whose slices are on its tape as surely.
    if let Some(refusal) = snapshot_on_tape_refusal(&tx, snap_id, version)? {
        return Err(TapectlError::Other(refusal));
    }
    // Issue #540: a write session that holds the staged slices, running now
    // or one that can be taken up again, before the cascade and whatever
    // `--force` says.
    if let Some(refusal) = snapshot_write_hold_refusal(&tx, snap_id, unit_name, version)? {
        return Err(TapectlError::Other(refusal));
    }

    // Check if staged (allow with --force)
    let staged_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM stage_sets WHERE snapshot_id = ?1 AND status = 'staged'",
        params![snap_id],
        |row| row.get(0),
    )?;
    if staged_count > 0 && !force {
        return Err(TapectlError::Other(format!(
            "snapshot v{version} has staged data — use --force to delete anyway"
        )));
    }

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
    let session_dirs: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT session_dir FROM writes
             WHERE snapshot_id = ?1 AND session_dir IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![snap_id], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    // Cascade delete: verification_results -> write_positions -> writes ->
    // stage_slices -> stage_sets -> files -> snapshot
    //
    // One transaction, including the event (issue #55): as bare
    // `conn.execute` calls, a failure partway left a half-deleted snapshot —
    // e.g. `stage_slices` gone but `stage_sets` still present, referencing
    // slices that no longer exist. Mirrors `snapshot_purge` above, which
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
    crate::db::files::delete_version(&tx, snap_id)?;
    tx.execute("DELETE FROM snapshots WHERE id = ?1", params![snap_id])?;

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
        Some(unit.tenant_id),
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
    // directory would leave a live, resumable snapshot pointing at
    // nothing. A directory another surviving `writes` row still names (a
    // multi-unit `collection run` session) is left alone — `stage
    // clean`'s RETAIN/RECLAIM rules still govern it.
    let mut session_dirs_removed = 0usize;
    for dir in &session_dirs {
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
            snapshot = %format!("{unit_name}/v{version}"),
            "removed write session directories no snapshot references any more"
        );
    }

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "unit": unit_name,
            "version": version,
            "deleted": true,
        }));
    } else {
        println!("snapshot {unit_name} v{version} deleted (was: {status})");
    }
    Ok(())
}

/// Mark a snapshot as reclaimable with enforced preconditions.
pub fn snapshot_mark_reclaimable(
    conn: &Connection,
    config: &Config,
    unit_name: &str,
    version: i64,
    force: bool,
    assume_yes: bool,
    json_output: bool,
) -> Result<()> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    let (snap_id, status): (i64, String) = conn
        .query_row(
            "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| {
            TapectlError::Other(format!("snapshot v{version} not found for \"{unit_name}\""))
        })?;

    if status == "reclaimable" {
        return Err(TapectlError::Other(format!(
            "snapshot v{version} is already reclaimable"
        )));
    }

    // Issue #90: the preconditions live in `policy::reclaimable::assess`,
    // not here, so that `report reclaimable` measures releasability with
    // this exact code rather than a second copy of it.
    //
    // Issue #348: a failed precondition is ADR-0008 Tier 2 — degraded
    // coverage the operator may knowingly accept — so it goes through the
    // one consent gate (`cli::consent::confirm`: a terminal asks, `--force`
    // or the global `--yes` confirms in advance, a non-interactive run
    // without either refuses with the fact), as `unit mark-tape-only`'s
    // does. `Blocked.reason` is that fact. The policy is resolved even
    // under `--force`: a gate that greenlights deletion must not guess at a
    // policy it cannot read.
    //
    // One blocker is NOT a coverage shortfall: no current version supersedes
    // this one, so marking it reclaimable would release the unit's only
    // current version. Before #348 nothing but an explicit `--force` passed
    // it, and the #348 reroute must not widen that — so it stays a refusal
    // that neither a terminal's "y" nor the global `--yes` can answer
    // (review of 2026-09-29).
    if let crate::policy::reclaimable::ReclaimVerdict::Blocked {
        reason,
        superseding_version,
        ..
    } = crate::policy::reclaimable::assess(conn, config, &unit, version)?
    {
        match superseding_version {
            None if !force => {
                return Err(TapectlError::Other(format!(
                    "{reason} — marking it reclaimable would release \"{unit_name}\"'s only \
                     current version. That is not a shortfall a prompt or --yes can accept; \
                     only an explicit --force overrides it."
                )));
            }
            None => {}
            Some(_) => crate::cli::consent::confirm(
                &format!("mark snapshot \"{unit_name}\" v{version} reclaimable"),
                &[
                    reason,
                    "(`--force` or `--yes` confirms this in advance)".to_string(),
                ],
                force || assume_yes,
            )?,
        }
    }

    // A-4 (#613): the change and its audit row in one transaction.
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE snapshots SET status = 'reclaimable' WHERE id = ?1",
        params![snap_id],
    )?;
    events::log_field_change(
        &tx,
        "snapshot",
        snap_id,
        &format!("{unit_name}/v{version}"),
        "mark_reclaimable",
        "status",
        Some(&status),
        "reclaimable",
        Some(unit.tenant_id),
    )?;
    tx.commit()?;

    if json_output {
        crate::render::print_json(
            &serde_json::json!({"unit": unit_name, "version": version, "status": "reclaimable"}),
        );
    } else {
        println!("snapshot {unit_name} v{version} marked reclaimable (was: {status})");
    }
    Ok(())
}

/// Snapshot diff: compare two versions of a unit.
pub fn snapshot_diff(
    conn: &Connection,
    unit_name: &str,
    v1: i64,
    v2: i64,
    json_output: bool,
) -> Result<()> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    let snap1_id: i64 = conn
        .query_row(
            "SELECT id FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, v1],
            |row| row.get(0),
        )
        .map_err(|_| TapectlError::Other(format!("snapshot v{v1} not found")))?;

    let snap2_id: i64 = conn
        .query_row(
            "SELECT id FROM snapshots WHERE unit_id = ?1 AND version = ?2",
            params![unit.id, v2],
            |row| row.get(0),
        )
        .map_err(|_| TapectlError::Other(format!("snapshot v{v2} not found")))?;

    // Get files from both snapshots
    let files1 = get_file_map(conn, snap1_id)?;
    let files2 = get_file_map(conn, snap2_id)?;

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();
    let mut unchanged = 0;

    for (path, (size2, hash2)) in &files2 {
        match files1.get(path) {
            None => added.push((path.clone(), *size2)),
            Some((size1, hash1)) => {
                if hash1 != hash2 || size1 != size2 {
                    modified.push((path.clone(), *size1, *size2));
                } else {
                    unchanged += 1;
                }
            }
        }
    }
    for path in files1.keys() {
        if !files2.contains_key(path) {
            removed.push((path.clone(), files1[path].0));
        }
    }

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "unit": unit_name, "v1": v1, "v2": v2,
            "added": added.len(), "removed": removed.len(),
            "modified": modified.len(), "unchanged": unchanged,
        }));
    } else {
        println!("diff {} v{v1} → v{v2}:", unit_name);
        for (path, size) in &added {
            println!("  + {path} ({size} bytes)");
        }
        for (path, size) in &removed {
            println!("  - {path} ({size} bytes)");
        }
        for (path, old_size, new_size) in &modified {
            println!("  ~ {path} ({old_size} → {new_size} bytes)");
        }
        println!(
            "  {} added, {} removed, {} modified, {unchanged} unchanged",
            added.len(),
            removed.len(),
            modified.len(),
        );
    }
    Ok(())
}

fn get_file_map(
    conn: &Connection,
    snapshot_id: i64,
) -> Result<std::collections::HashMap<String, (i64, Option<String>)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.size_bytes, fv.sha256 FROM {}
         WHERE fv.snapshot_id = ?1 AND fv.kind <> 0",
        crate::db::files::VERSION_FILES
    ))?;
    let map = stmt
        .query_map(params![snapshot_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (
                    row.get::<_, i64>(1)?,
                    crate::db::files::sha256_column(row.get(2)?),
                ),
            ))
        })?
        .collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()?;
    Ok(map)
}

/// Where `db backup --include-keys` copies the private-key directory for a
/// backup written to `dest`: `dest` with its extension replaced by `keys`
/// (`/mnt/usb/tapectl.db` → `/mnt/usb/tapectl.keys/`; `backup` →
/// `backup.keys/`). Every backup made so far has this layout, so it is kept
/// as the rule (issue #350) — the help text used to say `<dest>.keys`, which
/// is only right for a backup file with no extension.
pub fn keys_backup_path(dest: &Path) -> std::path::PathBuf {
    dest.with_extension("keys")
}

/// The file `db backup PATH` writes (ADR-0012 item 210, OQ20): `path`
/// itself, or, when `path` is a directory, `tapectl-YYYYmmddTHHMMSSZ.db`
/// inside it (`now`, UTC) — the name the scheduled backup gives its copies.
/// A directory used to be refused with a file name to use instead.
pub fn backup_file(path: &Path, now: chrono::DateTime<chrono::Utc>) -> std::path::PathBuf {
    if path.is_dir() {
        path.join(format!("tapectl-{}.db", now.format("%Y%m%dT%H%M%SZ")))
    } else {
        path.to_path_buf()
    }
}

/// The refusal of a backup over `path`, which exists: a backup is never
/// written over another file, and never renamed aside (OQ20).
fn backup_exists_refusal(path: &Path) -> TapectlError {
    TapectlError::Other(format!(
        "db backup refuses: {} exists: name another file (a backup never overwrites one), \
         or a directory, where it gets a dated name",
        path.display()
    ))
}

/// Refuse, by name, a backup file that cannot be written (issue #350), or
/// that exists (OQ20), before anything is opened. SQLite's own answer to
/// each of the first kind was a bare `unable to open database file`.
///
/// A missing directory is refused rather than created: the backup usually
/// goes to removable or network media, and a mistyped or unmounted path
/// would otherwise quietly grow a directory tree on the local disk and put
/// the backup — with `--include-keys`, the private keys — where nobody will
/// look for it.
fn check_backup_destination(dest: &Path, include_keys: bool) -> Result<()> {
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !dir.exists() {
        return Err(TapectlError::Other(format!(
            "db backup refuses: the destination directory {} does not exist — create it, \
             or mount the medium it lives on, and run again (db backup does not create \
             directories)",
            dir.display()
        )));
    }
    if !dir.is_dir() {
        return Err(TapectlError::Other(format!(
            "db backup refuses: {} is not a directory, so {} cannot be written",
            dir.display(),
            dest.display()
        )));
    }
    if include_keys && keys_backup_path(dest) == dest {
        return Err(TapectlError::Other(format!(
            "db backup refuses: {} ends in .keys, which is exactly where --include-keys \
             puts the private-key directory — the database file and the key directory would \
             be the same path; give the backup file another extension, e.g. .db",
            dest.display()
        )));
    }
    // A dangling symlink is there too: `symlink_metadata`, not `exists`.
    if dest.symlink_metadata().is_ok() {
        return Err(backup_exists_refusal(dest));
    }
    let keys = keys_backup_path(dest);
    if include_keys && keys.symlink_metadata().is_ok() {
        return Err(TapectlError::Other(format!(
            "db backup refuses: {} exists, and --include-keys copies the private keys there: \
             name another backup file",
            keys.display()
        )));
    }
    Ok(())
}

/// Create `path` empty with mode 0600, so SQLite opens an inode that was
/// never readable by anyone else (and gives its journal the same mode).
/// `create_new`: a file that appeared after [`check_backup_destination`]
/// is refused too, never written over (OQ20). Any other failure is left to
/// SQLite's own open, which reports an unwritable destination by name.
/// Whether this call created the file.
fn precreate_private_file(path: &Path) -> Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(backup_exists_refusal(path)),
        Err(_) => Ok(false),
    }
}

/// What a real `db backup` copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    /// The file written: `PATH`, or the dated file in the directory `PATH`
    /// named ([`backup_file`]).
    pub file: std::path::PathBuf,
    /// Where the private keys went — `None` without `--include-keys`, or
    /// when there was no key directory to copy — so the caller can name it
    /// (issue #350).
    pub keys_dir: Option<std::path::PathBuf>,
    /// The size of the database file written (issue #310): what
    /// grows with the never-pruned journals is the time this copy takes.
    pub db_bytes: u64,
    /// The summed size of the key files copied; 0 when none were.
    pub keys_bytes: u64,
    /// Why the copy fails SQLite's integrity check, or `None` when it
    /// passes (ADR-0012 item 250: a reporting tool learns the check from
    /// `status --json`). A failing copy is kept, never removed.
    pub check_failure: Option<String>,
}

/// SQLite's integrity check on a backup, opened read only so no sidecar is
/// left beside it. `None` is a pass. The env hook
/// `TAPECTL_TEST_BACKUP_CHECK_FAILS` makes a test copy fail.
fn backup_check_failure(file: &Path) -> Option<String> {
    if std::env::var_os("TAPECTL_TEST_BACKUP_CHECK_FAILS").is_some() {
        return Some("integrity check failed (test hook)".to_string());
    }
    let rows = crate::db::with_read_only(file, |conn| {
        let mut stmt = conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    });
    match rows {
        Ok(rows) if rows.len() == 1 && rows[0] == "ok" => None,
        Ok(rows) => Some(rows.into_iter().take(3).collect::<Vec<_>>().join("; ")),
        Err(e) => Some(e.to_string()),
    }
}

/// DB backup using SQLite backup API.
///
/// `dry_run` (issue #247) is checked before EITHER `Connection::open` call
/// below: `rusqlite`/SQLite creates its target file the instant `open` is
/// called, before a single page is copied, so even opening `dest` would
/// already be the side effect a dry run promises not to have — a half-built
/// or zero-byte backup file is worse than none. The destination checks run
/// first, dry run included, so a preview refuses exactly what a real run
/// would.
///
/// Returns what was copied ([`BackupReport`]); a dry run copies nothing
/// and returns `None`.
pub fn db_backup(
    paths: &TapectlPaths,
    dest: &str,
    include_keys: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<Option<BackupReport>> {
    let file = backup_file(Path::new(dest), chrono::Utc::now());
    check_backup_destination(&file, include_keys)?;
    let keys_backup = keys_backup_path(&file);
    let dest = file.display().to_string();

    if dry_run {
        let keys_dir = (include_keys && paths.keys_dir.exists()).then_some(&keys_backup);
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "backup": dest, "keys_included": include_keys,
                "keys_dir": keys_dir, "dry_run": true,
            }));
        } else if let Some(keys_dir) = keys_dir {
            println!(
                "would back up database to {dest} and private keys to {}/ (DRY RUN — no \
                 changes made)",
                keys_dir.display()
            );
        } else if include_keys {
            println!(
                "would back up database to {dest} (DRY RUN — no changes made; there is no \
                 key directory at {} to copy)",
                paths.keys_dir.display()
            );
        } else {
            println!(
                "would back up database to {dest} (DRY RUN — no changes made; private keys \
                 not included — pass --include-keys to copy them)"
            );
        }
        return Ok(None);
    }

    let src_conn = rusqlite::Connection::open(&paths.db_file)?;
    // Issue #459 item 4: the backup is the whole catalog — every tenant's
    // unit names and paths — so it is private like the live one (`db::open`
    // makes the live file 0600). The file is created 0600 FROM THE FIRST
    // byte rather than at the process umask and tightened afterwards (and
    // tightened again below). Best effort, as `secure_path` is: the
    // destination may be removable or foreign-owned media that cannot be
    // chmod'ed, and that is no reason to fail a backup. Only a file that is
    // there already refuses (OQ20).
    let created = precreate_private_file(&file)?;
    // The file is this run's own from here: a copy that fails (a busy
    // catalog, a full disk) removes the file this run created, so running
    // the same command again is not refused as "exists" by what the failure
    // left. The connection is closed with the closure, before the file is
    // measured, so the size is the finished file's.
    let copied = rusqlite::Connection::open(&file)
        .map_err(TapectlError::from)
        .and_then(|mut dst_conn| copy_database_in_one_step(&src_conn, &mut dst_conn));
    if let Err(e) = copied {
        if created {
            let _ = fs::remove_file(&file);
        }
        return Err(e);
    }
    crate::config::secure_path(&file, 0o600);
    let db_bytes = fs::metadata(&file)?.len();

    // Issue #40: unconditionally copying every private key to an arbitrary
    // operator-chosen destination (USB stick, network share, cloud-synced
    // folder) with no flag and no warning made that destination a silent
    // key-escrow point. `--include-keys` is opt-in (default off — the DB
    // alone is the common case), and the copy path still ONLY existed
    // because ADR-0005's Heir Kit (#69) is deferred and unbuilt: gating +
    // warning is the right call today, not deprecating the only key-export
    // path there is.
    let mut keys_copied_to = None;
    let mut keys_bytes = 0;
    if include_keys {
        if paths.keys_dir.exists() {
            keys_bytes = copy_dir_all(&paths.keys_dir, &keys_backup)?;
            warn!(
                destination = %keys_backup.display(),
                "private key material copied to backup destination — treat this location as secret"
            );
            keys_copied_to = Some(keys_backup);
        }
    } else {
        info!("--include-keys not set; private keys were not copied to this backup");
    }

    let check_failure = backup_check_failure(&file);
    info!(dest = %dest, bytes = db_bytes, "database backup complete");
    Ok(Some(BackupReport {
        check_failure,
        file,
        keys_dir: keys_copied_to,
        db_bytes,
        keys_bytes,
    }))
}

/// DB import: restore a backup file over the live database.
///
/// Always destructive — the live database's entire contents are replaced
/// with `import_path`'s. Always gated on consent (ADR-0008 Tier 2: `--yes`
/// overrides; a non-interactive session with no `--yes` refuses rather
/// than assuming consent — see `cli::consent`). `--dry-run` reports what
/// would happen and changes nothing.
///
/// Issue #530, in this order:
/// 1. **The source is checked** ([`crate::db::check_import_source`]): it is
///    an SQLite database that passes its integrity check, a tapectl
///    catalog, and of a schema version this binary can open. A refusal
///    replaces nothing, and a dry run refuses the same.
/// 2. **The live catalog is never opened as a database.** `main.rs` lets
///    this command past the initialization gate, the config load and
///    `db::open`, so it runs when `tapectl.db` is missing, empty, not a
///    database, or failing its integrity check: the four states a catalog
///    to be replaced is in.
/// 3. **What it replaces is kept**, byte for byte, beside it as
///    `tapectl-replaced-<UTC stamp>.db` ([`kept_catalog_path`]), with its
///    `-wal` (the commits not yet checkpointed into the file) or a hot
///    `-journal` as the kept copy's own. Both are synced, and the directory, before
///    anything is replaced: a process killed between the two leaves the
///    live catalog as it was and the copy whole.
/// 4. **The replacement is a rename.** The source is copied into a new file
///    beside the catalog, synced, and renamed over it, after the old
///    `-wal`/`-shm` are removed: a stale `-wal` beside the new file would
///    be replayed into it.
pub fn db_import(
    paths: &TapectlPaths,
    import_path: &str,
    assume_yes: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    db_import_stepping(
        paths,
        import_path,
        assume_yes,
        dry_run,
        json_output,
        &mut || Ok(()),
    )
}

/// The file `db import` keeps the catalog it replaces in: beside it, named
/// `tapectl-replaced-<YYYYmmddTHHMMSSZ>.db` (`now`, UTC), in the dated form
/// `db backup` gives a directory's copies.
pub fn kept_catalog_path(db_file: &Path, now: chrono::DateTime<chrono::Utc>) -> std::path::PathBuf {
    let stem = db_file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tapectl".to_string());
    db_file.with_file_name(format!(
        "{stem}-replaced-{}.db",
        now.format("%Y%m%dT%H%M%SZ")
    ))
}

/// `path` with SQLite's sidecar `suffix` (`-wal`, `-shm`) appended to the
/// whole file name, as SQLite names them.
fn with_sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

/// `fsync` the directory `file` is in, so a rename or a new name in it is
/// on the disk.
fn sync_parent_dir(file: &Path) -> Result<()> {
    let dir = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Copy `from` to `to`, a name that must not exist yet, created 0600, and
/// sync it to the disk.
fn copy_file_synced(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut src = fs::File::open(from)?;
    let mut dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(|e| TapectlError::Other(format!("cannot create {}: {e}", to.display())))?;
    std::io::copy(&mut src, &mut dst)?;
    dst.sync_all()?;
    Ok(())
}

/// [`db_import`] with `after_keep` run between the kept copy and the
/// replacement — the point a test stops it at, as a killed process would
/// stop (issue #530). An `Err` from it returns at once, as a death there
/// would: nothing after it runs.
fn db_import_stepping(
    paths: &TapectlPaths,
    import_path: &str,
    assume_yes: bool,
    dry_run: bool,
    json_output: bool,
    after_keep: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let source = Path::new(import_path);
    if !source.exists() {
        return Err(TapectlError::Other(format!(
            "import source not found: {import_path}"
        )));
    }
    if !paths.home.is_dir() {
        return Err(TapectlError::Other(format!(
            "db import refuses: there is no tapectl home at {}. It puts a catalog back into a \
             home that exists, beside its config.toml and keys/: put the home back first \
             (install.md §8), then import",
            paths.home.display()
        )));
    }
    let live = &paths.db_file;
    if let (Ok(a), Ok(b)) = (fs::canonicalize(source), fs::canonicalize(live)) {
        if a == b {
            return Err(TapectlError::Other(format!(
                "db import refuses: {import_path} is the live catalog itself"
            )));
        }
    }
    let checked = crate::db::check_import_source(source)?;
    let live_exists = live.symlink_metadata().is_ok();
    let kept = kept_catalog_path(live, chrono::Utc::now());
    if live_exists && kept.symlink_metadata().is_ok() {
        return Err(TapectlError::Other(format!(
            "db import refuses: {} exists, where the catalog it replaces would be kept; \
             run it again in a second",
            kept.display()
        )));
    }

    let dest_display = live.display().to_string();
    let kept_display = kept.display().to_string();
    let version_fact = if checked.schema_version < checked.latest {
        format!(
            "{import_path} is a catalog of schema version {}, older than this tapectl's {}: \
             the next command migrates it",
            checked.schema_version, checked.latest
        )
    } else {
        format!(
            "{import_path} is a catalog of schema version {}, this tapectl's own, and passes \
             SQLite's integrity check",
            checked.schema_version
        )
    };
    let kept_fact = if live_exists {
        format!("the catalog it replaces is kept, as it is, at {kept_display}")
    } else {
        format!("there is no catalog at {dest_display} to replace")
    };

    if dry_run {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "source": import_path, "destination": dest_display, "dry_run": true,
                "source_schema_version": checked.schema_version,
                "kept": live_exists.then_some(&kept_display),
            }));
        } else {
            println!(
                "would import {import_path} over the live database at {dest_display} — no changes made"
            );
            println!("  {version_fact}");
            println!("  {}", kept_fact.replacen("is kept", "would be kept", 1));
        }
        return Ok(());
    }

    // A-3 (#613; ADR-0012 items 316 and 326): a session running against the
    // catalog would go on committing to the file this replaces, and what it
    // records would be in neither the new catalog nor the kept copy. So the
    // locks every session holds are taken here, without waiting, before
    // anything is asked or kept, and held until the new catalog is in place:
    // a probe alone would let a session start between it and the rename.
    let _session_locks = take_the_session_locks(live)?;

    let action = format!("import \"{import_path}\" over the live database");
    let facts = vec![
        format!(
            "this OVERWRITES the entire live database at {dest_display} with the contents of {import_path}"
        ),
        version_fact,
        kept_fact,
    ];

    if let Err(e) = crate::cli::consent::confirm(&action, &facts, assume_yes) {
        let reason = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "source": import_path, "consent": "refused", "reason": reason,
                }),
                e,
            ));
        }
        return Err(e);
    }

    // Keep what is replaced, synced, before anything is replaced.
    let live_wal = with_sidecar(live, "-wal");
    if live_exists {
        copy_file_synced(live, &kept)?;
        for suffix in ["-wal", "-journal"] {
            let sidecar = with_sidecar(live, suffix);
            if sidecar.exists() {
                copy_file_synced(&sidecar, &with_sidecar(&kept, suffix))?;
            }
        }
        sync_parent_dir(&kept)?;
    }
    after_keep()?;

    // The new catalog, whole and synced, beside the old one.
    let incoming = with_sidecar(live, &format!(".import-{}", std::process::id()));
    for path in [incoming.clone(), with_sidecar(&incoming, "-journal")] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    precreate_private_file(&incoming)?;
    let built = crate::db::with_read_only(source, |src_conn| {
        let mut dst_conn = rusqlite::Connection::open(&incoming)?;
        copy_database_in_one_step(src_conn, &mut dst_conn)?;
        drop(dst_conn);
        fs::File::open(&incoming)?.sync_all()?;
        Ok(())
    });
    if let Err(e) = built {
        let _ = fs::remove_file(&incoming);
        return Err(e);
    }

    // A `-wal`, `-shm` or hot `-journal` of the old catalog beside the new
    // file would be replayed (or rolled back) into it: they go first (the
    // `-wal` is in the kept copy).
    for sidecar in [
        live_wal,
        with_sidecar(live, "-shm"),
        with_sidecar(live, "-journal"),
    ] {
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    fs::rename(&incoming, live)?;
    sync_parent_dir(live)?;
    crate::config::secure_path(live, 0o600);

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "source": import_path, "status": "imported",
            "source_schema_version": checked.schema_version,
            "kept": live_exists.then_some(&kept_display),
        }));
    } else {
        for line in
            db_import_closing_lines(import_path, live_exists.then_some(kept_display.as_str()))
        {
            println!("{line}");
        }
    }
    Ok(())
}

/// Take every session lock of the catalog at `live` for `db import`
/// ([`crate::staging::lock::take_every_session_lock`]): the volumes are the
/// ones the live catalog names ([`volumes_the_live_catalog_names`]), and
/// none when it will not read (it may be missing or damaged, the states it
/// is replaced in; the lockfiles already there are taken either way). One
/// held refuses, naming it and its holder, before anything is asked, kept or
/// replaced.
fn take_the_session_locks(live: &Path) -> Result<crate::staging::lock::SessionLocks> {
    let volumes = volumes_the_live_catalog_names(live);
    match crate::staging::lock::take_every_session_lock(live, &volumes)? {
        Ok(locks) => Ok(locks),
        Err(held) => Err(TapectlError::Other(format!(
            "db import refused: {} ({}) is held{}. A tapectl command is running against this \
             catalog right now, and it would go on recording into the catalog this import \
             replaces: what it records would be in neither the new catalog nor the kept copy. \
             Nothing was changed. Run `db import` again once that command has finished; if it \
             was killed, the kernel has already let its lock go.",
            held.what,
            held.path.display(),
            held.holders
        ))),
    }
}

/// The `(id, label)` of every volume the live catalog at `live` names, read
/// as an IMMUTABLE file (`immutable=1`): no lock taken, and no `-wal` or
/// `-shm` made beside it, which a read-only open makes and then removes
/// ([`crate::db::with_read_only`]), and which a session opening the catalog
/// in that moment would be using. The main file alone is read: a volume
/// still only in a live `-wal` is missed, and is found by its lockfile. Any
/// failure (no file, not a database, a page torn by a writer) reads as none.
fn volumes_the_live_catalog_names(live: &Path) -> Vec<(i64, String)> {
    use rusqlite::OpenFlags;
    if !live.is_file() {
        return Vec::new();
    }
    let path = live.to_string_lossy();
    let escaped = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let read = || -> rusqlite::Result<Vec<(i64, String)>> {
        let conn = Connection::open_with_flags(
            format!("file:{escaped}?immutable=1"),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut stmt = conn.prepare("SELECT id, label FROM volumes ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    read().unwrap_or_default()
}

/// What `db import` says when it has put `import_path` in the catalog's
/// place, `kept` naming where the catalog it replaced is kept, and (ADR-0012
/// item 316) how a tape written after the backup comes back.
fn db_import_closing_lines(import_path: &str, kept: Option<&str>) -> Vec<String> {
    let mut lines = vec![format!("database imported from {import_path}")];
    if let Some(kept) = kept {
        lines.push(format!("the catalog it replaced is kept at {kept}"));
    }
    // ADR-0012 item 316: a tape written after the backup was made is this
    // catalog's own, and the catalog now does not hold it.
    lines.push(
        "a tape written after this backup was made is not in it: for each, `tapectl catalog \
         rebuild --from-volume --device <DEVICE> --key <KEY>` puts its volume back from the tape"
            .to_string(),
    );
    lines
}

/// SQLite's online backup of `src` into `dst` in ONE step (issue #377).
/// `step(-1)` copies every page under a single read transaction on `src`,
/// which in WAL mode never blocks a writer and cannot be restarted by one.
/// The 100-pages-per-step loop it replaces restarted the copy on every
/// commit another process made (about 220 steps today, 2,560 at 1 GB), so a
/// backup during a busy session could chase the catalog indefinitely.
/// rusqlite's `run_to_completion` refuses a non-positive page count, hence
/// the loop here; it retries only a busy or locked step.
fn copy_database_in_one_step(
    src: &rusqlite::Connection,
    dst: &mut rusqlite::Connection,
) -> Result<()> {
    use rusqlite::backup::{Backup, StepResult};
    let backup = Backup::new(src, dst)?;
    loop {
        match backup.step(-1).map_err(TapectlError::Database)? {
            StepResult::Done => return Ok(()),
            _ => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

/// DB fsck: integrity check with optional repair.
///
/// Issue #104 fixed three defects here, all worth not reintroducing:
///
/// 1. `PRAGMA integrity_check` returns **many** rows on a damaged database
///    — one per problem, up to SQLite's built-in cap of 100. The old code
///    read it with `query_row`, so a corrupt catalog reported exactly one
///    issue no matter how bad it was, and `fsck` looked *more* reassuring
///    the worse things got. Every row is collected now. The clean case is
///    not "empty" and not "contains ok": a healthy database returns
///    exactly one row whose text is `ok`, so that is the predicate.
/// 2. `--repair`'s DELETEs ran unwrapped, so a failure between them left
///    the catalog half-repaired. Both now share one transaction.
/// 3. A repair deletes records of what is on tape and logged nothing. It
///    now writes an `events` row — **inside** the transaction, so an event
///    can never outlive a rolled-back repair.
/// 4. Issue #177: reporting covered 2 of 35 declared FK edges via two
///    hand-rolled `writes`/`stage_slices` scans, and `--repair`'s DELETEs
///    ran under immediate FK enforcement, so any orphan with children of
///    its own (a `writes` row with `write_positions`, a `stage_slices` row
///    with `write_positions`/`verification_results`)
///    tripped the very constraint it was trying to close and rolled the
///    whole repair back. Reporting now runs `pragma_foreign_key_check`,
///    which is schema-derived and covers every edge without hand-keeping
///    a table list. Repair sets `PRAGMA defer_foreign_keys = ON` for the
///    transaction and loops (check → delete each distinct offending row →
///    check again) until the graph is closed, then commits — deferred
///    checks mean deletion order inside the loop does not matter, only
///    that nothing dangling is left by COMMIT. A **static leaf-first
///    table list was considered and rejected**: it is the same defect
///    (two scans vs. 35 edges) waiting for the next migration to add a
///    36th edge nobody remembers to add to the list.
///
/// `repaired` counts deleted **rows**, not categories (it is rendered as
/// "repaired=N", where a category count is close to meaningless).
///
/// `dry_run` (issue #247) only changes anything when `repair` is also true:
/// the violation report above is computed either way (it is itself the
/// "genuinely useful preview" issue #247 asks for), and a dry run simply
/// stops there instead of calling `repair_foreign_key_violations` — no
/// transaction is even opened, so there is nothing to roll back and no
/// `db_fsck_repair` audit event is written. `report.dry_run` records which
/// happened so `cli::db::run` can word "would repair" instead of
/// "repaired".
pub fn db_fsck(conn: &Connection, repair: bool, dry_run: bool) -> Result<FsckReport> {
    let mut report = FsckReport::default();

    // Run integrity check — collect every row, not just the first.
    let integrity: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    report.integrity_ok = integrity.len() == 1 && integrity[0] == "ok";
    if !report.integrity_ok {
        for line in &integrity {
            report.issues.push(format!("integrity_check: {line}"));
        }
    }

    // Foreign-key check — schema-derived, covers every declared edge (issue
    // #177). Run regardless of the integrity_check outcome above.
    report.issues.extend(foreign_key_check_issues(conn)?);

    // Issue #530 (ADR-0012 item 249): a repair deletes every row
    // `pragma_foreign_key_check` names, and on a catalog SQLite itself calls
    // damaged that check can name rows whose parent is there (a damaged
    // index), so the repair would delete records of tapes that are fine.
    // Refused, dry run included, with every finding in the refusal; nothing
    // is deleted. The way back is a backup, which `db import` takes over a
    // damaged catalog.
    if repair && !report.integrity_ok {
        let refusal = TapectlError::Other(format!(
            "db fsck --repair refuses: the catalog fails SQLite's integrity check, and a \
             repair that deletes rows by what a damaged catalog reports could delete the \
             records of tapes that are fine. Nothing was deleted. Put a backup back instead \
             (`tapectl db import <backup>`, which keeps this catalog beside it), then run \
             `tapectl db fsck` again. Findings: {}",
            report.issues.join("; ")
        ));
        return Err(TapectlError::with_json(
            serde_json::json!({
                "integrity_ok": false,
                "issues": report.issues,
                "repaired": 0,
                "refused": true,
            }),
            refusal,
        ));
    }

    if repair && dry_run {
        report.dry_run = true;
    } else if repair {
        match repair_foreign_key_violations(conn) {
            Ok((repaired, deleted)) => {
                report.repaired = repaired;
                report.deleted = deleted;
            }
            Err(e) => {
                // The pre-repair findings are already in `report.issues` —
                // attach them so a failed repair never surfaces a bare
                // "FOREIGN KEY constraint failed" with no context (issue
                // #177 Defect 3). After the fix above this path should be
                // unreachable for FK reasons; it stays as the belt.
                let issues_text = if report.issues.is_empty() {
                    "(none)".to_string()
                } else {
                    report.issues.join("; ")
                };
                return Err(TapectlError::Other(format!(
                    "db fsck --repair failed: {e}. pre-repair issues: {issues_text}"
                )));
            }
        }
    }

    Ok(report)
}

/// Read `pragma_foreign_key_check` and render one `issues` line per
/// (child table, parent table, constraint index) group — issue #177.
/// Grouping by constraint index (not just child+parent) keeps two
/// different columns on the same child that both reference the same
/// parent table (e.g. `volume_movements.from_location` and
/// `.to_location`, both -> `locations`) as separate findings, while a
/// single row with several dangling columns still contributes to
/// several groups without inflating the reported row COUNT within any
/// one group beyond that row's single appearance in it.
fn foreign_key_check_issues(conn: &Connection) -> Result<Vec<String>> {
    // `rowid` is NULL for a WITHOUT ROWID table (`file_versions`, migration
    // 030): such a row is counted, and named by its table's key columns
    // instead of a rowid it does not have.
    let rows: Vec<(String, Option<i64>, String, i64)> = {
        let mut stmt =
            conn.prepare("SELECT \"table\", rowid, parent, fkid FROM pragma_foreign_key_check")?;
        let mapped = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        mapped
    };

    let mut groups: std::collections::BTreeMap<(String, String, i64), (Vec<i64>, usize)> =
        std::collections::BTreeMap::new();
    for (table, rowid, parent, fkid) in rows {
        let group = groups.entry((table, parent, fkid)).or_default();
        match rowid {
            Some(id) => group.0.push(id),
            None => group.1 += 1,
        }
    }

    let mut issues = Vec::with_capacity(groups.len());
    for ((table, parent, fkid), (mut rowids, keyless)) in groups {
        rowids.sort_unstable();
        rowids.dedup();
        let count = rowids.len() + keyless;
        let (noun, verb) = if count == 1 {
            ("row", "references")
        } else {
            ("rows", "reference")
        };
        let named = if keyless > 0 {
            format!("by {}", fk_columns(conn, &table, fkid)?.join(", "))
        } else {
            let shown: Vec<String> = rowids.iter().take(5).map(i64::to_string).collect();
            let more = if rowids.len() > shown.len() {
                ", ..."
            } else {
                ""
            };
            format!("rowids {}{more}", shown.join(", "))
        };
        issues.push(format!(
            "foreign_key_check: {count} {noun} in {table} {verb} missing {parent} ({named})"
        ));
    }
    Ok(issues)
}

/// The child columns of foreign key `fkid` on `table`, in key order, and the
/// parent columns they point at (`None` where the key names the parent's
/// primary key implicitly).
fn fk_column_pairs(
    conn: &Connection,
    table: &str,
    fkid: i64,
) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT \"from\", \"to\" FROM pragma_foreign_key_list(?1) WHERE id = ?2 ORDER BY seq",
    )?;
    let pairs = stmt
        .query_map(params![table, fkid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(pairs)
}

fn fk_columns(conn: &Connection, table: &str, fkid: i64) -> Result<Vec<String>> {
    Ok(fk_column_pairs(conn, table, fkid)?
        .into_iter()
        .map(|(from, _)| from)
        .collect())
}

/// Delete the rows of WITHOUT ROWID `table` whose foreign key `fkid` names a
/// missing `parent` row: `pragma_foreign_key_check` gives such a row no
/// rowid to delete by, so the key itself selects them. Returns each deleted
/// row named by its primary key (issue #530), `(col1, col2)=(v1, v2)`.
fn delete_keyless_orphans(
    conn: &Connection,
    table: &str,
    parent: &str,
    fkid: i64,
) -> Result<Vec<String>> {
    let pairs = fk_column_pairs(conn, table, fkid)?;
    let matches = pairs
        .iter()
        .map(|(from, to)| format!("p.\"{}\" = c.\"{from}\"", to.as_deref().unwrap_or("rowid")))
        .collect::<Vec<_>>()
        .join(" AND ");
    let not_null = pairs
        .iter()
        .map(|(from, _)| format!("c.\"{from}\" IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let key: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")?
        .query_map([table], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let returning = key
        .iter()
        .map(|c| format!("quote(\"{c}\")"))
        .collect::<Vec<_>>()
        .join(" || ', ' || ");
    let mut stmt = conn.prepare(&format!(
        "DELETE FROM \"{table}\" AS c WHERE {not_null}
           AND NOT EXISTS (SELECT 1 FROM \"{parent}\" p WHERE {matches})
         RETURNING {returning}"
    ))?;
    let values: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(values
        .into_iter()
        .map(|v| format!("({})=({v})", key.join(", ")))
        .collect())
}

/// Delete every row `pragma_foreign_key_check` names, children first in
/// effect (not by a hand-kept order — see `db_fsck`'s issue #177 note),
/// inside one transaction with `PRAGMA defer_foreign_keys = ON` so
/// deleting a row that is still referenced does not itself trip
/// immediate FK enforcement mid-transaction. Loops: check -> delete each
/// distinct (table, rowid) it named -> check again -> until empty, then
/// commits. A row named for three dangling columns is one row, deleted
/// once. Returns the total distinct rows deleted and each one named
/// (`<table> rowid <n>`, or `<table> (<key>)=(<values>)` for a WITHOUT ROWID
/// table); on any failure the transaction is dropped (rolled back) and the
/// error is returned to the caller, who attaches the pre-repair findings.
///
/// Issue #530: the `db_fsck_repair` event names every row deleted, not
/// per-table counts, so what a repair removed can be identified afterwards
/// (and found in a backup taken before it).
fn repair_foreign_key_violations(conn: &Connection) -> Result<(usize, Vec<String>)> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;

    let mut deleted: Vec<String> = Vec::new();
    loop {
        // A WITHOUT ROWID table's violations come back with a NULL rowid
        // and are deleted by their foreign key instead (migration 030).
        let violations: Vec<(String, Option<i64>, String, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT \"table\", rowid, parent, fkid FROM pragma_foreign_key_check",
            )?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<std::result::Result<_, _>>()?;
            mapped
        };
        if violations.is_empty() {
            break;
        }
        let mut keyless_done = std::collections::BTreeSet::new();
        for (table, rowid, parent, fkid) in violations {
            match rowid {
                Some(rowid) => {
                    let n = tx.execute(
                        &format!("DELETE FROM \"{table}\" WHERE rowid = ?1"),
                        params![rowid],
                    )?;
                    if n > 0 {
                        deleted.push(format!("{table} rowid {rowid}"));
                    }
                }
                None if keyless_done.insert((table.clone(), fkid)) => {
                    for key in delete_keyless_orphans(&tx, &table, &parent, fkid)? {
                        deleted.push(format!("{table} {key}"));
                    }
                }
                None => {}
            }
        }
    }

    let repaired = deleted.len();
    if repaired > 0 {
        events::log_event(
            &tx,
            "system",
            0,
            None,
            "db_fsck_repair",
            None,
            None,
            None,
            Some(&format!("deleted {repaired}: {}", deleted.join("; "))),
            None,
        )?;
    }
    tx.commit()?;
    Ok((repaired, deleted))
}

#[derive(Debug, Default)]
pub struct FsckReport {
    pub integrity_ok: bool,
    pub issues: Vec<String>,
    /// Number of rows deleted by `--repair` (0 when `--repair` was not
    /// passed, and always 0 when `dry_run` is true — see below).
    pub repaired: usize,
    /// Each row `--repair` deleted, named (`<table> rowid <n>`, or the key
    /// of a WITHOUT ROWID table's row), as the `db_fsck_repair` event
    /// records them (issue #530). Empty without `--repair`.
    pub deleted: Vec<String>,
    /// Issue #247: `--repair --dry-run` stopped at the violation report
    /// (`issues`, above) rather than calling `repair_foreign_key_violations`
    /// — `repaired` stays 0 the way it does for a plain `fsck` with no
    /// `--repair` at all, so this is the one field that tells `cli::db::run`
    /// which of those two zero-repair cases it is looking at.
    pub dry_run: bool,
}

/// Recursively copy `src` into `dst`, creating `dst` and every directory
/// under it 0700 as it goes (issue #41 addendum on #40: `db backup`'s
/// `<dest>.keys/` directory used to be created with no mode of its own,
/// even though the `.key` files inside stay 0600 via `fs::copy` preserving
/// source permissions). `secure_path` is best-effort — an operator-chosen
/// backup destination can be a non-Unix filesystem (FAT/exFAT USB stick),
/// and a chmod failing there must not sink an otherwise-good backup.
///
/// Returns the summed size of the files copied (issue #310).
fn copy_dir_all(src: &Path, dst: &Path) -> Result<u64> {
    fs::create_dir_all(dst)?;
    crate::config::secure_path(dst, 0o700);
    let mut bytes = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let dest = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            bytes += copy_dir_all(&entry.path(), &dest)?;
        } else {
            bytes += fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(bytes)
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
    json_output: bool,
    dry_run: bool,
) -> Result<()> {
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
    let taken: Option<i64> = conn
        .query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            params![label],
            |row| row.get(0),
        )
        .optional()?;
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
    prewrite_hash: bool,
    full_confirm: bool,
    json_output: bool,
    dry_run: bool,
    assume_yes: bool,
) -> Result<()> {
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
        volume,
        device,
        512 * 1024,
        false,
        false,
        prewrite_hash,
        full_confirm,
        assume_yes,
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
mod tests {
    //! Issue #32/H6: `unit_check_integrity` was the last H9-class
    //! whole-file-in-RAM site (`fs::read` the entire on-disk file before
    //! hashing it). It now streams through
    //! `staging::validate::hash_source_file` instead — the same function
    //! `stage_create`'s own baseline is established with, so the two call
    //! sites can never disagree about a file's sha256. These tests prove
    //! the streamed hash is byte-for-byte identical to the old buffered
    //! `fs::read` + `Sha256::digest` path it replaces (the same equivalence
    //! trap issue #84 hit), then exercise the function end-to-end.
    use super::*;
    use tempfile::TempDir;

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

    /// The exact pre-#32 buffered hashing `unit_check_integrity` used to do
    /// inline: whole-file `fs::read`, `Sha256::digest`, byte-iteration hex
    /// (not `{:x}`) — reproduced verbatim so the comparison is against the
    /// literal old behavior, not a paraphrase of it.
    fn direct_old_style_hash(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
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
            false,
            false, // --full-confirm
            false,
            false,
            true,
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
                false,
                false, // --full-confirm
                false,
                false,
                assume_yes,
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

    fn setup_conn_with_unit(current_path: &str) -> (Connection, i64) {
        // Full ordered migration chain (issue #44) — was a hand-applied
        // 001-only snapshot.
        let conn = crate::db::open_memory().unwrap();

        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, ?2, 'mtime_size', 1, 'active')",
            params![tid, current_path],
        )
        .unwrap();
        let uid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', ?2)",
            params![uid, current_path],
        )
        .unwrap();
        let sid = conn.last_insert_rowid();
        (conn, sid)
    }

    fn insert_file(conn: &Connection, snapshot_id: i64, path: &str, size: i64, sha256: &str) {
        crate::db::files::fixture::insert(conn, snapshot_id, path, size, "regular", Some(sha256));
    }

    #[test]
    fn streamed_hash_source_file_matches_the_old_buffered_check_integrity_path() {
        // Multi-chunk content (larger than one streaming buffer) proves
        // this isn't a one-read toy case — varied content per line, not
        // one repeated byte, so the hash reflects the whole input.
        let tmp = TempDir::new().unwrap();
        let mut content = Vec::new();
        for i in 0..6000u32 {
            content.extend_from_slice(format!("check-integrity line {i}\n").as_bytes());
        }
        let path = tmp.path().join("big.bin");
        std::fs::write(&path, &content).unwrap();

        let expected = direct_old_style_hash(&content);
        let (streamed, streamed_len) =
            crate::staging::validate::hash_source_file(&path, "big.bin").unwrap();

        assert_eq!(streamed_len, content.len() as i64);
        assert_eq!(
            streamed, expected,
            "streamed check-integrity hash must equal the old fs::read+Sha256::digest hash"
        );
    }

    #[test]
    fn check_integrity_runs_end_to_end_against_a_real_directory() {
        // Regression coverage for the fix itself: the function must still
        // run correctly now that its hashing goes through
        // `hash_source_file` instead of `fs::read` + `Sha256` inline.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();

        let (conn, sid) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        let hash = direct_old_style_hash(b"hello");
        insert_file(&conn, sid, "f.txt", 5, &hash);

        unit_check_integrity(&conn, "unit1", true).expect("check-integrity must succeed");
    }

    #[test]
    fn check_integrity_still_detects_bitrot_after_the_streaming_swap() {
        // Same-size, different-content must still classify BITROT after
        // the streaming refactor — a regression guard so the fix for issue
        // #32/H6's H9 remainder can't silently defang the existing BITROT
        // detection this command already had.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"HELLO").unwrap(); // same size as "hello"

        let (conn, sid) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        let stale_hash = direct_old_style_hash(b"hello"); // recorded for different bytes
        insert_file(&conn, sid, "f.txt", 5, &stale_hash);

        // unit_check_integrity only prints/returns Ok even when BITROT is
        // found (it's a diagnostic report, not a gate) — so confirm the
        // streamed hash itself actually diverges from the recorded one,
        // proving the classification this call depends on still fires.
        let (actual, _) =
            crate::staging::validate::hash_source_file(&tmp.path().join("f.txt"), "f.txt").unwrap();
        assert_ne!(actual, stale_hash);
        unit_check_integrity(&conn, "unit1", true).expect("check-integrity must still succeed");
        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!((report.ok, report.bitrot), (0, 1));
    }

    /// ADR-0012, 2026-10-07 item 24 (#378): the unit's own dotfile is
    /// rewritten by `unit tag`/`unit rename` and is not content, so its
    /// recorded size and sha256 drifting from the disk copy is neither
    /// SIZE_MISMATCH nor BITROT, and its absence is not MISSING.
    #[test]
    fn check_integrity_leaves_the_unit_dotfile_out() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        std::fs::write(
            tmp.path().join(".tapectl-unit.toml"),
            b"[unit]\nname = \"x\"\n",
        )
        .unwrap();

        let (conn, sid) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file(&conn, sid, "f.txt", 5, &direct_old_style_hash(b"hello"));
        insert_file(
            &conn,
            sid,
            ".tapectl-unit.toml",
            7,
            &direct_old_style_hash(b"[unit]\n"),
        );
        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (
                report.ok,
                report.bitrot,
                report.size_mismatch,
                report.missing
            ),
            (1, 0, 0, 0),
            "{:?}",
            report.details
        );

        std::fs::remove_file(tmp.path().join(".tapectl-unit.toml")).unwrap();
        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!((report.ok, report.missing), (1, 0), "{:?}", report.details);
    }

    /// Insert version `version` of `unit1` with `status`.
    fn insert_version(conn: &Connection, version: i64, status: &str) -> i64 {
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES ((SELECT id FROM units WHERE name = 'unit1'), ?1, 'full', ?2, '/src')",
            params![version, status],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// Issue #375: from a unit's second live version on, check-integrity
    /// compared the source against EVERY live version's checksums, so a file
    /// changed since v1 read as BITROT, a file deleted since v1 read as
    /// MISSING, and every path was hashed once per version. It must check
    /// only the newest version that carries checksums.
    #[test]
    fn check_integrity_checks_only_the_newest_version_with_checksums() {
        let tmp = TempDir::new().unwrap();
        // The source as it is now: `same` unchanged since v1, `edited`
        // rewritten (same size, so a v1 comparison would say BITROT),
        // `grown` rewritten longer (SIZE_MISMATCH against v1), `gone`
        // deleted (MISSING against v1).
        std::fs::write(tmp.path().join("same"), b"same").unwrap();
        std::fs::write(tmp.path().join("edited"), b"EDIT").unwrap();
        std::fs::write(tmp.path().join("grown"), b"grown longer").unwrap();

        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file(&conn, v1, "same", 4, &direct_old_style_hash(b"same"));
        insert_file(&conn, v1, "edited", 4, &direct_old_style_hash(b"edit"));
        insert_file(&conn, v1, "grown", 5, &direct_old_style_hash(b"grown"));
        insert_file(&conn, v1, "gone", 4, &direct_old_style_hash(b"gone"));

        let v2 = insert_version(&conn, 2, "current");
        insert_file(&conn, v2, "same", 4, &direct_old_style_hash(b"same"));
        insert_file(&conn, v2, "edited", 4, &direct_old_style_hash(b"EDIT"));
        insert_file(
            &conn,
            v2,
            "grown",
            12,
            &direct_old_style_hash(b"grown longer"),
        );

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(report.version, 2, "the baseline is the newest version");
        assert_eq!(report.newer_without_checksums, None);
        assert_eq!(
            (report.bitrot, report.missing, report.size_mismatch),
            (0, 0, 0),
            "nothing changed since v2: {:?}",
            report.details
        );
        assert_eq!(report.ok, 3);
        assert_eq!(
            report.paths_checked(),
            3,
            "each of v2's three paths is checked exactly once"
        );
        assert!(render_integrity(&report).contains("against v2's checksums"));
        assert_eq!(integrity_json(&report)["version"], 2);
    }

    /// Issue #375: a version snapshotted but not yet staged has no
    /// checksums. It must not hide the staged one, and the report says
    /// which version it checked and why.
    #[test]
    fn check_integrity_with_an_unstaged_newer_version_checks_the_staged_one_and_says_so() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file(&conn, v1, "f.txt", 5, &direct_old_style_hash(b"hello"));

        // v2: created by `snapshot create`, never staged — no sha256.
        let v2 = insert_version(&conn, 2, "created");
        crate::db::files::fixture::insert(&conn, v2, "f.txt", 5, "regular", None);

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(report.version, 1);
        assert_eq!(report.newer_without_checksums, Some(2));
        assert_eq!((report.ok, report.paths_checked()), (1, 1));
        let text = render_integrity(&report);
        assert!(text.contains("against v1's checksums"), "{text}");
        assert!(
            text.contains("v2 is newer but not staged yet"),
            "the report must say why v2 was not the baseline: {text}"
        );
        assert_eq!(
            integrity_json(&report)["newer_version_without_checksums"],
            2
        );
    }

    /// Issue #375 follow-up: a newer version that records no files at all
    /// (only directories — the unit was empty when snapshotted) has no
    /// checksums because it has nothing to hash, not because it was never
    /// staged. Here it IS staged. The report must not claim "not staged
    /// yet"; it names the version as recording no files.
    #[test]
    fn check_integrity_does_not_call_a_newer_version_with_no_files_unstaged() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file(&conn, v1, "f.txt", 5, &direct_old_style_hash(b"hello"));
        let v2 = insert_version(&conn, 2, "staged");
        crate::db::files::fixture::insert(&conn, v2, "sub", 0, "dir", None);

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(report.version, 1);
        assert_eq!(report.newer_without_checksums, None);
        assert_eq!(report.newer_without_files, Some(2));
        let text = render_integrity(&report);
        assert!(!text.contains("not staged yet"), "{text}");
        assert!(
            text.contains("v2 is newer but records no files"),
            "says why v2 is not the baseline: {text}"
        );
        let json = integrity_json(&report);
        assert_eq!(
            json["newer_version_without_checksums"],
            serde_json::Value::Null
        );
        assert_eq!(json["newer_version_without_files"], 2);
    }

    /// One regular file of `snapshot_id` with its sha256 and a recorded
    /// mtime (whole seconds, as the walk records it), or none.
    fn insert_file_with_mtime(
        conn: &Connection,
        snapshot_id: i64,
        path: &str,
        size: i64,
        sha256: &str,
        mtime_secs: Option<i64>,
    ) {
        crate::db::files::fixture::insert_entry(
            conn,
            snapshot_id,
            crate::db::files::FileEntry {
                path: path.to_string(),
                kind: crate::db::files::FileKind::from_name("regular").unwrap(),
                size_bytes: size,
                mtime_ns: mtime_secs.and_then(crate::db::files::mtime_ns_from_secs),
                sha256: Some(crate::db::files::sha256_from_hex(sha256).unwrap()),
                link_target: None,
            },
        );
    }

    /// The file's mtime in whole seconds, as the walk reads it.
    fn mtime_secs(path: &Path) -> i64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().mtime()
    }

    /// Set the file's mtime to `secs` whole seconds, as `touch -d` would.
    fn set_mtime_secs(path: &Path, secs: i64) {
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// ADR-0012 item 224: a size change whose file's mtime moved since the
    /// snapshot is an edit, CHANGED like a same-size edit, and exits
    /// `changed_exit_code()` (0) with the note naming `snapshot create`.
    #[test]
    fn check_integrity_calls_a_size_change_with_a_moved_mtime_changed() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("f.txt");
        std::fs::write(&f, b"edited, and longer").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        // Snapshotted an hour before the edit, at five bytes.
        insert_file_with_mtime(
            &conn,
            v1,
            "f.txt",
            5,
            &direct_old_style_hash(b"hello"),
            Some(mtime_secs(&f) - 3600),
        );

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (report.changed, report.size_mismatch, report.bitrot),
            (1, 0, 0),
            "{:?}",
            report.details
        );
        assert_eq!(report.details[0].status, "CHANGED");
        assert_eq!(report.exit_code(), changed_exit_code());
        assert_eq!(report.exit_code(), crate::error::EXIT_SUCCESS);
        assert_eq!(
            unit_check_integrity(&conn, "unit1", true).unwrap(),
            crate::error::EXIT_SUCCESS
        );
        let text = render_integrity(&report);
        assert!(text.contains("f.txt — CHANGED"), "{text}");
        assert!(!text.contains("SIZE_MISMATCH"), "{text}");
        assert!(
            text.contains("`tapectl snapshot create unit1` archives it"),
            "{text}"
        );
        let json = integrity_json(&report);
        assert_eq!(
            (json["changed"].clone(), json["size_mismatch"].clone()),
            (1.into(), 0.into())
        );
        assert_eq!(json["details"][0]["status"], "CHANGED");
    }

    /// ...and a size change at the recorded mtime stays SIZE_MISMATCH,
    /// exit 1, with no note pointing at `snapshot create`.
    #[test]
    fn check_integrity_calls_a_size_change_at_the_recorded_mtime_size_mismatch() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("f.txt");
        std::fs::write(&f, b"hello").unwrap();
        let then = mtime_secs(&f) - 3600;
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file_with_mtime(
            &conn,
            v1,
            "f.txt",
            5,
            &direct_old_style_hash(b"hello"),
            Some(then),
        );
        std::fs::write(&f, b"hello, longer").unwrap();
        set_mtime_secs(&f, then);

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (report.changed, report.size_mismatch, report.bitrot),
            (0, 1, 0),
            "{:?}",
            report.details
        );
        assert_eq!(report.details[0].status, "SIZE_MISMATCH");
        assert_eq!(report.details[0].sizes, Some((5, 13)));
        assert_eq!(report.exit_code(), crate::error::EXIT_WARNING);
        let text = render_integrity(&report);
        assert!(text.contains("f.txt — SIZE_MISMATCH"), "{text}");
        assert!(!text.contains("snapshot create"), "{text}");
        let json = integrity_json(&report);
        assert_eq!(json["size_mismatch"], 1);
        assert_eq!(
            (
                json["details"][0]["expected"].clone(),
                json["details"][0]["actual"].clone()
            ),
            (5.into(), 13.into())
        );
    }

    /// A unit with one of each: the edited file reads CHANGED, the one that
    /// changed size at its recorded mtime SIZE_MISMATCH, and the damage
    /// decides the exit, 1.
    #[test]
    fn check_integrity_with_a_size_edit_and_a_size_mismatch_exits_1() {
        let tmp = TempDir::new().unwrap();
        let edited = tmp.path().join("edited");
        let damaged = tmp.path().join("damaged");
        std::fs::write(&edited, b"edited, and longer").unwrap();
        std::fs::write(&damaged, b"damaged").unwrap();
        let then = mtime_secs(&damaged) - 3600;
        set_mtime_secs(&damaged, then);
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file_with_mtime(
            &conn,
            v1,
            "edited",
            5,
            &direct_old_style_hash(b"hello"),
            Some(mtime_secs(&edited) - 3600),
        );
        insert_file_with_mtime(
            &conn,
            v1,
            "damaged",
            3,
            &direct_old_style_hash(b"dam"),
            Some(then),
        );

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (report.changed, report.size_mismatch, report.bitrot),
            (1, 1, 0),
            "{:?}",
            report.details
        );
        assert_eq!(report.exit_code(), crate::error::EXIT_WARNING);
        assert_eq!(
            unit_check_integrity(&conn, "unit1", true).unwrap(),
            crate::error::EXIT_WARNING
        );
        let text = render_integrity(&report);
        assert!(text.contains("edited — CHANGED"), "{text}");
        assert!(text.contains("damaged — SIZE_MISMATCH"), "{text}");
    }

    /// ADR-0012 item 208: a hash mismatch whose file's mtime moved since the
    /// snapshot is an edit, CHANGED, never BITROT; the report says how to
    /// archive it, and the exit is `changed_exit_code()`'s.
    #[test]
    fn check_integrity_calls_a_hash_mismatch_with_a_moved_mtime_changed() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("f.txt");
        std::fs::write(&f, b"EDIT").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        // Snapshotted an hour before the edit.
        insert_file_with_mtime(
            &conn,
            v1,
            "f.txt",
            4,
            &direct_old_style_hash(b"edit"),
            Some(mtime_secs(&f) - 3600),
        );

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (report.ok, report.changed, report.bitrot),
            (0, 1, 0),
            "{:?}",
            report.details
        );
        assert_eq!(report.details[0].status, "CHANGED");
        assert_eq!(report.exit_code(), changed_exit_code());
        let text = render_integrity(&report);
        assert!(text.contains("CHANGED:       1"), "{text}");
        assert!(text.contains("f.txt — CHANGED"), "{text}");
        assert!(
            text.contains(
                "1 file changed since the snapshot (v1): `tapectl snapshot create unit1` \
                 archives it"
            ),
            "{text}"
        );
        let json = integrity_json(&report);
        assert_eq!(
            (json["changed"].clone(), json["bitrot"].clone()),
            (1.into(), 0.into())
        );
        assert_eq!(json["details"][0]["status"], "CHANGED");
    }

    /// ...and the same mismatch at the recorded mtime is damage: BITROT,
    /// exit 1, and no note pointing at `snapshot create`.
    #[test]
    fn check_integrity_calls_a_hash_mismatch_at_the_recorded_mtime_bitrot() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("f.txt");
        std::fs::write(&f, b"HELLO").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file_with_mtime(
            &conn,
            v1,
            "f.txt",
            5,
            &direct_old_style_hash(b"hello"),
            Some(mtime_secs(&f)),
        );

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (report.changed, report.bitrot),
            (0, 1),
            "{:?}",
            report.details
        );
        assert_eq!(report.details[0].status, "BITROT");
        assert!(!report.details[0].no_mtime);
        assert_eq!(report.exit_code(), crate::error::EXIT_WARNING);
        let text = render_integrity(&report);
        assert!(text.contains("f.txt — BITROT\n"), "{text}");
        assert!(!text.contains("snapshot create"), "{text}");
        assert!(!text.contains("CHANGED"), "{text}");
        assert_eq!(
            integrity_json(&report)["details"][0].get("mtime_recorded"),
            None
        );
    }

    /// With no mtime recorded the report cannot tell an edit from damage:
    /// it says so, and counts the file with BITROT (exit 1).
    #[test]
    fn check_integrity_without_a_recorded_mtime_says_it_cannot_tell() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"HELLO").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file_with_mtime(
            &conn,
            v1,
            "f.txt",
            5,
            &direct_old_style_hash(b"hello"),
            None,
        );

        let report = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (report.changed, report.bitrot),
            (0, 1),
            "{:?}",
            report.details
        );
        assert!(report.details[0].no_mtime);
        assert_eq!(report.exit_code(), crate::error::EXIT_WARNING);
        let text = render_integrity(&report);
        assert!(
            text.contains("f.txt — CHANGED or BITROT (no mtime recorded)"),
            "{text}"
        );
        assert!(
            text.contains("BITROT:        1 (1 CHANGED or BITROT: no mtime recorded)"),
            "{text}"
        );
        let json = integrity_json(&report);
        assert_eq!(json["bitrot"], 1);
        assert_eq!(json["details"][0]["status"], "BITROT");
        assert_eq!(json["details"][0]["mtime_recorded"], false);
    }

    /// ADR-0012 item 220: `check-integrity` exited 0 whatever it found. A
    /// missing file and a size mismatch exit 1; a clean check exits 0.
    #[test]
    fn check_integrity_exits_1_on_a_missing_file_or_a_size_mismatch() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("f.txt");
        std::fs::write(&f, b"hello").unwrap();
        let (conn, v1) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        insert_file_with_mtime(
            &conn,
            v1,
            "f.txt",
            5,
            &direct_old_style_hash(b"hello"),
            Some(mtime_secs(&f)),
        );
        let clean = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (clean.ok, clean.exit_code()),
            (1, 0),
            "positive control: {:?}",
            clean.details
        );
        assert_eq!(unit_check_integrity(&conn, "unit1", true).unwrap(), 0);

        // At the recorded mtime (ADR-0012 item 224): a grown file whose
        // mtime moved would be an edit, CHANGED.
        let then = mtime_secs(&f);
        std::fs::write(&f, b"hello, longer").unwrap();
        set_mtime_secs(&f, then);
        let grown = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(grown.size_mismatch, 1);
        assert_eq!(grown.exit_code(), crate::error::EXIT_WARNING);
        assert_eq!(
            unit_check_integrity(&conn, "unit1", true).unwrap(),
            crate::error::EXIT_WARNING
        );

        std::fs::remove_file(&f).unwrap();
        let gone = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(gone.missing, 1);
        assert_eq!(gone.exit_code(), crate::error::EXIT_WARNING);
    }

    /// ADR-0012 item 297 (#569): the catalog holds a path in the escaped form,
    /// `unit check-integrity` finds the file by its bytes, and what it prints,
    /// plain and `--json`, is the escaped form.
    #[test]
    fn check_integrity_finds_names_that_are_not_utf8_and_shows_them_escaped() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let latin = tmp.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt"));
        let slash = tmp.path().join("back\\slash.txt");
        std::fs::write(&latin, b"hello").unwrap();
        std::fs::write(&slash, b"hello").unwrap();
        let (conn, sid) = setup_conn_with_unit(tmp.path().to_str().unwrap());
        let hash = direct_old_style_hash(b"hello");
        insert_file(&conn, sid, "caf\\xe9.txt", 5, &hash);
        insert_file(&conn, sid, "back\\\\slash.txt", 5, &hash);
        let clean = check_integrity(&conn, "unit1").unwrap();
        assert_eq!(
            (clean.ok, clean.missing),
            (2, 0),
            "both names are found by their bytes: {:?}",
            clean.details
        );
        std::fs::remove_file(&latin).unwrap();
        let gone = check_integrity(&conn, "unit1").unwrap();
        assert_eq!((gone.ok, gone.missing), (1, 1));
        let plain = render_integrity(&gone);
        assert!(plain.contains("caf\\xe9.txt \u{2014} MISSING"), "{plain}");
        let json = integrity_json(&gone);
        assert_eq!(json["details"][0]["path"], "caf\\xe9.txt", "{json}");
        // Nothing in the JSON is a byte outside UTF-8.
        assert!(serde_json::to_string(&json).is_ok());
    }

    /// ADR-0012 item 223 (Q40): the exit of a check whose only finding is
    /// CHANGED is ONE decision, `changed_exit_code()`, ruled 0 (with the
    /// note). Damage beside a CHANGED file still exits 1.
    #[test]
    fn changed_exit_code_is_item_223s_ruling() {
        assert_eq!(changed_exit_code(), crate::error::EXIT_SUCCESS);
        let changed_only = IntegrityReport {
            changed: 2,
            ok: 1,
            ..IntegrityReport::default()
        };
        assert_eq!(changed_only.exit_code(), changed_exit_code());
        let changed_and_rot = IntegrityReport {
            changed: 2,
            bitrot: 1,
            ..IntegrityReport::default()
        };
        assert_eq!(changed_and_rot.exit_code(), crate::error::EXIT_WARNING);
    }

    /// Issue #36/H10: `unit_mark_tape_only`'s dirty guard. Full migrations
    /// (not just 001, unlike `setup_conn_with_unit` above) because these
    /// tests exercise the real `fingerprint::classify` via a real
    /// `snapshot_create`, not a hand-inserted `files` row.
    fn setup_unit_for_tape_only(current_path: &str) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, ?2, 'mtime_size', 1, 'active')",
            params![tid, current_path],
        )
        .unwrap();
        conn
    }

    /// Tape-only copy/location thresholds relaxed to 0: 0 completed writes
    /// < 0 required is false, so the pre-existing copy/location checks
    /// trivially pass and the ONLY thing that can refuse in these tests is
    /// the new dirty guard — isolating exactly what's under test without
    /// also having to fabricate volumes/writes/locations fixtures.
    fn config_with_zero_tape_only_thresholds() -> Config {
        let mut config = Config::default();
        config.defaults.min_copies = 0;
        config.defaults.min_locations = 0;
        config
    }

    fn unit_status(conn: &Connection) -> String {
        conn.query_row("SELECT status FROM units WHERE name = 'unit1'", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    /// The unit is written first (#606 C-1, the CTO's ruling of 2026-11-24:
    /// a unit with no copy on any tape is refused at Tier 3, so a dirty
    /// unit's Tier-2 fact is asked about only once a tape holds it).
    #[test]
    fn mark_tape_only_refuses_a_dirty_unit_without_force() {
        let h = written_unit("unit1");
        let conn = &h.conn;
        std::fs::write(
            h.source("unit1").join("f.txt"),
            b"hello, world! now a different size",
        )
        .unwrap();

        let config = config_one_copy_meets(&h);
        let err = unit_mark_tape_only(conn, &config, "unit1", false, false)
            .expect_err("a dirty unit must refuse mark-tape-only without --force");
        let msg = err.to_string();
        assert!(msg.contains("dirty"), "error must mention dirty: {msg}");
        assert!(
            msg.contains("f.txt"),
            "error must name the specific changed file: {msg}"
        );
        assert!(
            msg.contains("--force"),
            "error must mention the override: {msg}"
        );
        assert_eq!(
            unit_status(conn),
            "active",
            "a refused mark-tape-only must not have changed unit status"
        );
    }

    /// Written first, as above (#606 C-1).
    #[test]
    fn mark_tape_only_succeeds_on_a_dirty_unit_with_force() {
        let h = written_unit("unit1");
        std::fs::write(
            h.source("unit1").join("f.txt"),
            b"hello, world! now a different size",
        )
        .unwrap();

        let config = config_one_copy_meets(&h);
        unit_mark_tape_only(&h.conn, &config, "unit1", true, false)
            .expect("--force must override the dirty guard, same as the copy/location checks");
        assert_eq!(unit_status(&h.conn), "tape_only");
    }

    /// #529: the source equals its newest snapshot, which was never staged
    /// (`stage create` failed or never ran), while v1 is on tape: the Tier-2
    /// "dirty" fact was omitted, so a unit meeting its floor went tape-only
    /// without a word. Now the fact is shown and the gate asks.
    ///
    /// v1 is written by the real write (#606 C-1: a unit with no copy on any
    /// tape is refused at Tier 3, before any Tier-2 fact).
    #[test]
    fn mark_tape_only_shows_a_fact_for_a_newest_snapshot_never_staged() {
        let h = written_unit("unit1");
        let conn = &h.conn;
        std::fs::write(
            h.source("unit1").join("f.txt"),
            b"hello, world! now a different size",
        )
        .unwrap();
        crate::staging::snapshot_create(conn, "unit1", &h.config).unwrap();

        let config = config_one_copy_meets(&h);
        let err = unit_mark_tape_only(conn, &config, "unit1", false, false)
            .expect_err("an unstaged newest snapshot must ask before tape-only");
        let msg = err.to_string();
        assert!(msg.contains("unit is unstaged"), "{msg}");
        assert_eq!(unit_status(conn), "active");
        unit_mark_tape_only(conn, &config, "unit1", true, false).expect("--force confirms it");
        assert_eq!(unit_status(conn), "tape_only");
    }

    #[test]
    fn mark_tape_only_does_not_block_a_clean_unit() {
        // Regression guard for the guard itself: proves it doesn't
        // false-positive on a unit nothing has changed for. A snapshot nothing
        // wrote is not clean (#529: it is `unstaged`), and a newest version
        // with no copy is a fact (#606 R-1): the unit is clean when its
        // newest version is on tape, written by the real write.
        let h = written_unit("unit1");
        // No mutation after the write — stays clean.
        let config = config_one_copy_meets(&h);
        unit_mark_tape_only(&h.conn, &config, "unit1", false, false)
            .expect("a clean unit must not be blocked by the new dirty guard");
        assert_eq!(status_of_unit(&h.conn, "unit1"), "tape_only");
    }

    /// The unit `name` of one file, staged by the real `stage create` and
    /// written by the real `volume write` to `MTO-0001` (invariant 8): v1
    /// `current`, one copy, no location.
    fn written_unit(name: &str) -> crate::volume::restore::fixture::Home {
        use crate::volume::restore::fixture::{Home, Item, TENANT};
        let mut h = Home::new("64K", None, 1);
        h.unit(TENANT, name, &[Item::file("f.txt", b"hello".to_vec())]);
        h.stage(name);
        h.volume("MTO-0001");
        h.write("MTO-0001");
        h
    }

    /// A policy that one copy anywhere meets as a tape-only unit: one copy,
    /// no multiplier, no location floor. What is left to refuse is what a
    /// test is about.
    fn config_one_copy_meets(h: &crate::volume::restore::fixture::Home) -> Config {
        let mut config = h.config.clone();
        config.defaults.min_copies = 1;
        config.defaults.min_locations = 0;
        config.compaction.tape_only_safety_multiplier = 1;
        config
    }

    fn status_of_unit(conn: &Connection, name: &str) -> String {
        conn.query_row(
            "SELECT status FROM units WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// #606 R-6: the status change and its audit row are one transaction,
    /// as the file's other state changes are. Before, the `UPDATE` was its
    /// own autocommit statement: an event insert that failed (a busy
    /// database, exit 75, which invites a retry) left the unit `tape_only`
    /// with no row, and the retry logged `tape_only` -> `tape_only`.
    #[test]
    fn mark_tape_only_leaves_the_status_when_its_event_cannot_be_written() {
        let h = written_unit("mto-atomic");
        let config = config_one_copy_meets(&h);
        h.conn
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_the_event BEFORE INSERT ON main.events
                 WHEN NEW.action = 'mark_tape_only'
                 BEGIN SELECT RAISE(ABORT, 'the event cannot be written'); END;",
            )
            .unwrap();
        let err = unit_mark_tape_only(&h.conn, &config, "mto-atomic", false, false)
            .expect_err("the event's insert fails");
        assert!(err.to_string().contains("cannot be written"), "{err}");
        assert_eq!(status_of_unit(&h.conn, "mto-atomic"), "active");
        // The positive control: without the trigger the same call marks it.
        h.conn
            .execute_batch("DROP TRIGGER temp.refuse_the_event")
            .unwrap();
        unit_mark_tape_only(&h.conn, &config, "mto-atomic", false, false)
            .expect("one copy meets this policy");
        assert_eq!(status_of_unit(&h.conn, "mto-atomic"), "tape_only");
    }

    #[test]
    fn mark_tape_only_refuses_a_never_archived_unit_even_with_zero_min_copies() {
        // The copy-count check catches a never-archived unit only
        // INCIDENTALLY: zero completed writes fails `copy_count <
        // min_copies` at the default of 2. But defaults.min_copies is
        // operator-configurable, and at 0 that comparison passes vacuously
        // (0 < 0 is false) — which is exactly what
        // `config_with_zero_tape_only_thresholds` sets up. Without an
        // explicit `New` guard, a unit that was never archived would be
        // marked tape_only, telling the operator it is safe to delete the
        // ONLY copy of that data.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"never archived").unwrap();
        let conn = setup_unit_for_tape_only(tmp.path().to_str().unwrap());
        // Deliberately NO snapshot_create — the unit has never been archived.

        let config = config_with_zero_tape_only_thresholds();
        let err = unit_mark_tape_only(&conn, &config, "unit1", false, false)
            .expect_err("a never-archived unit must refuse mark-tape-only");
        let msg = err.to_string();
        assert!(
            msg.contains("never been archived"),
            "error must say the unit was never archived: {msg}"
        );
        assert_eq!(
            unit_status(&conn),
            "active",
            "a refused mark-tape-only must not have changed unit status"
        );
    }

    #[test]
    fn mark_tape_only_refuses_a_never_archived_unit_even_with_force() {
        // ADR-0008 Tier 3: zero coverage is ABSOLUTE — no flag defeats it.
        //
        // This guard originally shipped (issue #36) INSIDE the `if !force`
        // block, with an error message advertising "(use --force to
        // override)". ADR-0008 was ratified afterwards and reclassified
        // zero coverage as absolute, which made that placement a live
        // violation: `--force` really did greenlight marking a unit
        // tape-only when no tape held it. This test pins the corrected
        // behavior so the guard can never drift back inside `if !force`.
        //
        // Compare `AlreadySealed` (src/volume/session.rs), the other Tier-3
        // case: `check_tape_contact` takes no `force` parameter at all, so
        // it is structurally impossible to defeat. That is the stronger
        // pattern; this check achieves the same outcome by running before
        // `force` is ever consulted.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"never archived").unwrap();
        let conn = setup_unit_for_tape_only(tmp.path().to_str().unwrap());
        // Deliberately NO snapshot_create.

        let config = config_with_zero_tape_only_thresholds();
        let err = unit_mark_tape_only(&conn, &config, "unit1", true, false)
            .expect_err("--force must NOT defeat the Tier-3 never-archived guard");
        let msg = err.to_string();
        assert!(
            msg.contains("never been archived"),
            "error must say the unit was never archived: {msg}"
        );
        assert!(
            msg.contains("cannot be overridden"),
            "error must state the guard is absolute, not overridable: {msg}"
        );
        assert!(
            msg.contains("snapshot create"),
            "error must name the real escape hatch instead of --force: {msg}"
        );
        assert_eq!(
            unit_status(&conn),
            "active",
            "a refused mark-tape-only must not have changed unit status"
        );
    }

    /// #618's pin, owed before R3 moves `unit mark-tape-only`: what its
    /// Tier-3 refusals are under `--json` today. A plain error with no JSON
    /// payload of its own, so the one document on stdout is `main`'s
    /// `{error, exit_code}` and nothing else, and the exit is 2.
    fn assert_mark_tape_only_tier3_under_json_is_plain(err: TapectlError, unit: &str, says: &str) {
        let TapectlError::Other(text) = err else {
            panic!("a plain error, not one with a JSON payload: {err:?}");
        };
        assert!(text.contains(says), "{text}");
        assert!(text.contains("cannot be overridden"), "{text}");
        for argv in [
            &["tapectl", "--json", "unit", "mark-tape-only", unit][..],
            &[
                "tapectl",
                "--json",
                "unit",
                "mark-tape-only",
                unit,
                "--force",
            ][..],
        ] {
            let err = TapectlError::Other(text.clone());
            let (code, payload, document) = as_main_reports_it(argv, err);
            assert_eq!(code, crate::error::EXIT_ERROR, "{argv:?}");
            assert_eq!(code, 2, "{argv:?}");
            assert_eq!(payload, None, "no payload of its own: {argv:?}");
            assert_eq!(json_keys(&document), ["error", "exit_code"], "{argv:?}");
            assert_eq!(document["error"], text.as_str());
            assert_eq!(document["exit_code"], 2);
        }
    }

    #[test]
    fn mark_tape_only_never_archived_refusal_under_json_is_pinned() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"never archived").unwrap();
        let conn = setup_unit_for_tape_only(tmp.path().to_str().unwrap());
        let config = config_with_zero_tape_only_thresholds();
        for force in [false, true] {
            let err = unit_mark_tape_only(&conn, &config, "unit1", force, true)
                .expect_err("a never-archived unit is refused under --json too");
            assert_mark_tape_only_tier3_under_json_is_plain(err, "unit1", "never been archived");
        }
        assert_eq!(unit_status(&conn), "active");
    }

    /// Issue #462: the Tier-3 never-archived refusal is decided from the
    /// CATALOG (the unit has no snapshot at all), not from the source
    /// directory. `fingerprint::classify` returns `Ok(None)` for a unit whose
    /// directory is not there (vanished, or on an unmounted filesystem) and
    /// for one with no `current_path`, so the old guard — which read
    /// `PendingReason::New` off that scan — was skipped for exactly the unit
    /// whose data is least likely to exist anywhere else. Both kinds are
    /// refused with `--force` too (`force` is the caller's OR of `--force`
    /// and `--yes`), under the same Tier-3 text, and a zero `min_copies`
    /// cannot buy past it.
    mod issue462_never_archived_without_a_source_directory {
        use super::*;

        fn assert_refused_at_tier3(conn: &Connection, force: bool) {
            let err = unit_mark_tape_only(
                conn,
                &config_with_zero_tape_only_thresholds(),
                "unit1",
                force,
                false,
            )
            .expect_err("a never-archived unit must be refused whatever its directory");
            let msg = err.to_string();
            assert!(msg.contains("never been archived"), "{msg}");
            assert!(msg.contains("cannot be overridden"), "{msg}");
            assert!(msg.contains("ADR-0008 Tier 3"), "{msg}");
            // The remedy is a write (#606 C-1): the chain ends in one.
            assert!(
                msg.contains("snapshot create") && msg.contains("volume write"),
                "{msg}"
            );
            assert_eq!(
                unit_status(conn),
                "active",
                "a refused mark-tape-only must not have changed unit status"
            );
        }

        #[test]
        fn a_vanished_source_directory_does_not_skip_the_refusal() {
            let tmp = TempDir::new().unwrap();
            let gone = tmp.path().join("unmounted-disk");
            assert!(!gone.exists());
            let conn = setup_unit_for_tape_only(gone.to_str().unwrap());
            assert_refused_at_tier3(&conn, false);
            assert_refused_at_tier3(&conn, true);
        }

        #[test]
        fn a_unit_with_no_current_path_does_not_skip_the_refusal() {
            let conn = setup_unit_for_tape_only("/placeholder");
            conn.execute("UPDATE units SET current_path = NULL", [])
                .unwrap();
            assert_refused_at_tier3(&conn, false);
            assert_refused_at_tier3(&conn, true);
        }

        /// A unit that a tape holds, short of its floor, is degraded and not
        /// incoherent — Tier 2, confirmable, even with its directory gone.
        /// The positive control for the guard above: it must not fire on a
        /// unit with a copy. (Before the CTO's ruling of 2026-11-24, #606
        /// C-1, a snapshot with no copy on any tape was enough to stay Tier
        /// 2; it is now refused, so the unit here is written first.)
        #[test]
        fn an_archived_unit_whose_directory_is_gone_stays_tier_two() {
            let h = written_unit("unit1");
            std::fs::remove_dir_all(h.source("unit1")).unwrap();

            // Default policy wants 2 copies, times the tape-only 2x, and the
            // unit has one: a Tier-2 fact, which `--yes` confirms.
            let err = unit_mark_tape_only(&h.conn, &Config::default(), "unit1", false, false)
                .expect_err("one copy against a floor of 4 is a Tier-2 fact");
            assert!(
                err.to_string().contains("insufficient copies: 1 < 4")
                    && !err.to_string().contains("ADR-0008 Tier 3"),
                "a unit with a copy is not Tier 3: {err}"
            );
            assert_eq!(unit_status(&h.conn), "active");
            unit_mark_tape_only(&h.conn, &Config::default(), "unit1", true, false)
                .expect("Tier 2 is what --yes confirms");
            assert_eq!(unit_status(&h.conn), "tape_only");
        }
    }

    /// Issue #348: `unit mark-tape-only` read `[defaults]` directly instead
    /// of the unit's resolved policy, checked `required_locations` by count
    /// only (not at all, in fact — only the defaults' count floor), and
    /// refused with "(use --force to override)" instead of going through
    /// the ADR-0008 Tier-2 consent gate.
    ///
    /// Fixture: `coverage::tests::setup_unit_with_deposit` — unit `photos`,
    /// one sealed tape at `home` plus a warehouse deposit at `glacier`: 2
    /// copies in 2 locations, which the DEFAULTS (2/2) accept. The unit has
    /// no `current_path`, so the dirty guard cannot fire, and it has a
    /// snapshot, so the never-archived guard (issue #462: decided from the
    /// catalog, not the directory) does not either; only the policy under
    /// test can refuse.
    mod issue348_resolved_policy_and_consent {
        use super::*;

        fn photos_in_archive_set(columns: &str, values: &str) -> Connection {
            let (conn, unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            conn.execute(
                &format!("INSERT INTO archive_sets (name, {columns}) VALUES ('strict', {values})"),
                [],
            )
            .unwrap();
            let set_id = conn.last_insert_rowid();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1 WHERE id = ?2",
                params![set_id, unit_id],
            )
            .unwrap();
            conn
        }

        fn photos_status(conn: &Connection) -> String {
            conn.query_row("SELECT status FROM units WHERE name = 'photos'", [], |r| {
                r.get(0)
            })
            .unwrap()
        }

        /// The archive set asks for 3 copies; the default is 2 and the unit
        /// has 2. The resolved policy decides. (Multiplier 1: the floor here
        /// is the policy's own; `tape_only_floors` multiplies it.)
        #[test]
        fn gates_on_the_archive_sets_min_copies_not_the_default() {
            let conn = photos_in_archive_set("min_copies", "3");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 1;

            let err = unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect_err("2 copies against an archive set's min_copies of 3 must not pass");
            let msg = err.to_string();
            assert!(
                msg.contains("insufficient copies: 2 < 3 required"),
                "the refusal must name the resolved shortfall: {msg}"
            );
            assert!(
                msg.contains("mark unit \"photos\" tape-only refused: non-interactive session"),
                "a Tier-2 shortfall goes through the consent gate, which refuses \
                 without a terminal: {msg}"
            );
            assert!(
                msg.contains("\n(`--force` or `--yes` confirms this in advance)"),
                "the refusal names both flags that reach this handler: {msg}"
            );
            assert_eq!(photos_status(&conn), "active");

            unit_mark_tape_only(&conn, &config, "photos", true, false)
                .expect("Tier 2: --force confirms, as ADR-0008 says");
            assert_eq!(photos_status(&conn), "tape_only");
        }

        /// Two locations hold copies, but not the two the policy names —
        /// the same predicate `audit`'s `location_presence` uses.
        #[test]
        fn gates_on_the_named_required_locations() {
            let conn = photos_in_archive_set("required_locations", "'[\"home\",\"offsite\"]'");
            let config = Config::default();

            let err = unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect_err("home + glacier does not satisfy [home, offsite]");
            let msg = err.to_string();
            assert!(
                msg.contains(
                    "insufficient locations: no copy at required location offsite \
                     (policy requires home, offsite)"
                ),
                "{msg}"
            );
            assert_eq!(photos_status(&conn), "active");
        }

        /// #493 (ADR-0012 items 149 and 156): the gate judges the unit's
        /// resolved `copies_at` map, as `audit` does. The archive set requires
        /// `[home, offsite]` and nothing is at `offsite`; a dotfile map
        /// (frozen in the catalog: the unit has no path) of `home = 2` is short
        /// at `home` by its own count (no tape-only note at 1x), and one of
        /// `glacier = 1, home = 1` is met by the tape at `home` and the deposit
        /// at `glacier`, so the unit is marked with no prompt.
        #[test]
        fn gates_on_the_resolved_copies_at_map() {
            let conn = photos_in_archive_set("required_locations", "'[\"home\",\"offsite\"]'");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 1;
            let refused = |conn: &Connection| {
                unit_mark_tape_only(conn, &config, "photos", false, false)
                    .expect_err("a location short of its target is a Tier-2 fact")
                    .to_string()
            };
            let msg = refused(&conn);
            assert!(
                msg.contains(
                    "insufficient locations: no copy at required location offsite \
                     (policy requires home, offsite)"
                ),
                "the positive control, the set's names: {msg}"
            );

            conn.execute(
                "UPDATE units SET copies_at_frozen = '{\"home\":2}' WHERE name = 'photos'",
                [],
            )
            .unwrap();
            let msg = refused(&conn);
            assert!(
                msg.contains(
                    "insufficient locations: has 1 copy at required location home, needs 2 \
                     (policy requires 2 at home)"
                ),
                "{msg}"
            );
            assert!(
                !msg.contains("offsite"),
                "the map replaced the set's names: {msg}"
            );
            assert_eq!(photos_status(&conn), "active");

            conn.execute(
                "UPDATE units SET copies_at_frozen = '{\"glacier\":1,\"home\":1}' \
                 WHERE name = 'photos'",
                [],
            )
            .unwrap();
            unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect("the map is met: nothing to confirm");
            assert_eq!(photos_status(&conn), "tape_only");
        }

        /// Positive control for the one above: the names met, nothing to
        /// confirm, no prompt — a compliant unit must never reach the gate
        /// (a non-interactive run would otherwise refuse it). The multiplier
        /// is set to 1 so one copy at each name meets the policy;
        /// `named_locations_take_the_tape_only_multiplier` below is the 2x
        /// case (ADR-0012 2026-10-07 item 34).
        #[test]
        fn a_unit_meeting_its_named_locations_is_marked_without_a_prompt() {
            let conn = photos_in_archive_set("required_locations", "'[\"home\",\"glacier\"]'");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 1;
            unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect("every named location holds a copy");
            assert_eq!(photos_status(&conn), "tape_only");
        }

        /// ADR-0012 2026-10-07 items 15 and 34: the unit is about to be
        /// tape-only, so each named location must hold
        /// `tape_only_safety_multiplier` copies — the predicate `audit` and
        /// `snapshot mark-reclaimable` use. `home` holds one tape: met for
        /// an active unit, short at 2x, so it is a Tier-2 fact. A second
        /// tape at `home` meets it with no prompt. The count floors are
        /// set to 1 (2 at 2x, which the unit's copies and places meet) so
        /// the per-name fact is the only one; `tape_only_floors` is theirs.
        #[test]
        fn named_locations_take_the_tape_only_multiplier() {
            let conn = photos_in_archive_set("required_locations", "'[\"home\"]'");
            let mut config = Config::default();
            config.defaults.min_copies = 1;
            config.defaults.min_locations = 1;
            let err = unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect_err("one copy at home does not meet [home] at 2x");
            let msg = err.to_string();
            assert!(
                msg.contains(
                    "insufficient locations: has 1 copy at required location home, needs 2 \
                     (tape-only 2x) (policy requires home)"
                ),
                "{msg}"
            );
            assert_eq!(photos_status(&conn), "active");

            conn.execute_batch(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, location_id)
                     SELECT 'L6-0004', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', id
                     FROM locations WHERE name = 'home';
                 INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT ss.id, ss.snapshot_id, v.id, 'completed'
                     FROM stage_sets ss, volumes v WHERE v.label = 'L6-0004';",
            )
            .unwrap();
            unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect("two copies at home meet [home] at 2x");
            assert_eq!(photos_status(&conn), "tape_only");
        }
    }

    /// ADR-0012 2026-10-12 items 43 and 46 (#423 part 2): `unit
    /// mark-tape-only`'s floors are the ones the unit will be held to once it
    /// IS tape-only — the resolved `min_copies` times
    /// `tape_only_safety_multiplier` (through `policy::coverage::copy_floor`)
    /// and the multiplier's copies at each named required location — but the
    /// `[defaults] min_locations` count of distinct places AS SET, never
    /// multiplied. A shortfall is a Tier-2 fact (item 47): nothing changes
    /// without consent, and `--force`/`--yes` gives it.
    mod tape_only_floors {
        use super::*;
        use crate::policy::coverage::tests::{add_tape_copy_at, setup_unit_with_deposit};

        fn photos_status(conn: &Connection) -> String {
            conn.query_row("SELECT status FROM units WHERE name = 'photos'", [], |r| {
                r.get(0)
            })
            .unwrap()
        }

        /// `photos` holds 2 copies in 2 places (a tape at `home`, its
        /// deposit at `glacier`): it meets the default floors of 2 and 2,
        /// and at 3x (not 2, so a literal cannot pass) is short of 6 copies
        /// — but not of places, which stay at 2 (item 46). The copy fact
        /// names the multiplier; nothing changes without consent, and
        /// `--force` confirms it.
        #[test]
        fn the_copy_floor_takes_the_multiplier_and_the_place_floor_does_not() {
            let (conn, _unit_id, _vol) = setup_unit_with_deposit("active");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            assert_eq!(config.defaults.min_copies, 2);
            assert_eq!(config.defaults.min_locations, 2);

            let msg = unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect_err("2 copies is short of tape-only's 6")
                .to_string();
            assert!(
                msg.contains(
                    "insufficient copies: 2 < 6 required by unit \"photos\"'s policy \
                     (tape-only 3x)"
                ),
                "{msg}"
            );
            assert!(
                !msg.contains("insufficient locations"),
                "2 places meets min_locations 2, which the multiplier does not raise: {msg}"
            );
            assert_eq!(photos_status(&conn), "active");

            unit_mark_tape_only(&conn, &config, "photos", true, false)
                .expect("Tier 2: --force confirms the multiplied shortfall");
            assert_eq!(photos_status(&conn), "tape_only");
        }

        /// The archive set's own `min_copies` is what is multiplied, not the
        /// default's: 1 copy asked, 2 held, short at 3x (3).
        #[test]
        fn the_resolved_min_copies_is_what_is_multiplied() {
            let (conn, unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            conn.execute(
                "INSERT INTO archive_sets (name, min_copies) VALUES ('light', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1 WHERE id = ?2",
                params![conn.last_insert_rowid(), unit_id],
            )
            .unwrap();
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            config.defaults.min_locations = 0;

            let msg = unit_mark_tape_only(&conn, &config, "photos", false, false)
                .expect_err("2 copies against 1 x 3")
                .to_string();
            assert!(msg.contains("insufficient copies: 2 < 3 required"), "{msg}");
            assert!(!msg.contains("insufficient locations"), "{msg}");
            assert_eq!(photos_status(&conn), "active");
        }

        /// Item 46 at the DEFAULTS (2, 2, 2x): 4 copies in 2 places — the
        /// fixture's 2 plus two more tapes at `home` — meets a tape-only
        /// unit's floors, so it is marked with no consent asked (`force`
        /// false: a compliant unit never reaches the gate).
        #[test]
        fn four_copies_in_two_places_is_marked_without_consent_at_the_defaults() {
            let (conn, _unit_id, _vol) = setup_unit_with_deposit("active");
            add_tape_copy_at(&conn, "L6-0004", "home");
            add_tape_copy_at(&conn, "L6-0005", "home");
            unit_mark_tape_only(&conn, &Config::default(), "photos", false, false)
                .expect("4 copies in 2 places meets 2 x 2 copies and 2 places");
            assert_eq!(photos_status(&conn), "tape_only");
        }

        /// 3 copies in 2 places is short of the 4 copies, and of nothing
        /// else.
        #[test]
        fn three_copies_in_two_places_is_short_of_copies_only() {
            let (conn, _unit_id, _vol) = setup_unit_with_deposit("active");
            add_tape_copy_at(&conn, "L6-0004", "home");
            let msg = unit_mark_tape_only(&conn, &Config::default(), "photos", false, false)
                .expect_err("3 copies is short of 2 x 2")
                .to_string();
            assert!(
                msg.contains(
                    "insufficient copies: 3 < 4 required by unit \"photos\"'s policy \
                     (tape-only 2x)"
                ),
                "{msg}"
            );
            assert!(!msg.contains("insufficient locations"), "{msg}");
            assert_eq!(photos_status(&conn), "active");
        }

        /// 4 copies in ONE place meets the copy floor but is short of
        /// `min_locations` 2 — unmultiplied, so the fact says 2, not 4, and
        /// carries no tape-only note.
        #[test]
        fn four_copies_in_one_place_is_short_of_the_unmultiplied_place_floor() {
            let (conn, _unit_id, _vol) = setup_unit_with_deposit("active");
            conn.execute(
                "UPDATE volume_deposits
                 SET location_id = (SELECT id FROM locations WHERE name = 'home')",
                [],
            )
            .unwrap();
            add_tape_copy_at(&conn, "L6-0004", "home");
            add_tape_copy_at(&conn, "L6-0005", "home");
            let msg = unit_mark_tape_only(&conn, &Config::default(), "photos", false, false)
                .expect_err("one place is short of min_locations 2")
                .to_string();
            let line = msg
                .lines()
                .find(|l| l.contains("insufficient locations"))
                .unwrap_or_else(|| panic!("no location fact: {msg}"));
            assert!(
                line.contains("insufficient locations: 1 < 2 required ([defaults] location floor)"),
                "{line}"
            );
            assert!(
                !line.contains("tape-only"),
                "the place floor is not multiplied: {line}"
            );
            assert!(!msg.contains("insufficient copies"), "{msg}");
            assert_eq!(photos_status(&conn), "active");
        }

        /// A named required location still needs the multiplier's copies,
        /// at the defaults: `required_locations = ["glacier"]` with 4 copies
        /// in 2 places, only the deposit at `glacier`. One copy there is
        /// short of 2, though the copy and place floors are met.
        #[test]
        fn a_named_location_still_needs_the_multipliers_copies_at_the_defaults() {
            let (conn, unit_id, _vol) = setup_unit_with_deposit("active");
            add_tape_copy_at(&conn, "L6-0004", "home");
            add_tape_copy_at(&conn, "L6-0005", "home");
            conn.execute(
                "INSERT INTO archive_sets (name, required_locations)
                 VALUES ('cold', '[\"glacier\"]')",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE units SET archive_set_id = ?1 WHERE id = ?2",
                params![conn.last_insert_rowid(), unit_id],
            )
            .unwrap();
            let msg = unit_mark_tape_only(&conn, &Config::default(), "photos", false, false)
                .expect_err("one copy at glacier is short of 2")
                .to_string();
            assert!(
                msg.contains(
                    "insufficient locations: has 1 copy at required location glacier, needs 2 \
                     (tape-only 2x) (policy requires glacier)"
                ),
                "{msg}"
            );
            assert!(!msg.contains("insufficient copies"), "{msg}");
            assert!(!msg.contains("location floor"), "{msg}");
            assert_eq!(photos_status(&conn), "active");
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
                false,
                false,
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
                    false,
                    false,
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
                false,
                false,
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
                false,
                false,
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
                false,
                false,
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
                false,
                false,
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
                false,
                false,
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
                false,
                false,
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
                &conn, &config, "L6-DEF", "LTO-6", None, None, None, false, false,
            )
            .unwrap();
            assert_eq!(capacity_bytes_of(&conn, "L6-DEF"), 2_500_000_000_000);
        }

        #[test]
        fn omitted_capacity_records_lto7_table_figure() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            volume_import(
                &conn, &config, "L7-DEF", "LTO-7", None, None, None, false, false,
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
                    &conn, &config, &label, spelling, None, None, None, false, false,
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

    mod volume_retire_consent {
        use super::*;

        /// tenant + unit + snapshot + stage_set + a volume `label` with a
        /// completed write of that stage_set to it. When `with_other_copy`,
        /// the same stage_set is also completed-written to a second volume,
        /// so the unit keeps one copy after `label` is retired (not at
        /// risk). Returns (conn, retiring_volume_id).
        /// `pub(super)` since ADR-0011: `cartridge_retire`'s tests reuse
        /// this exact shape, and a second copy of it would be a second
        /// coverage fixture that could drift from this one.
        pub(super) fn setup_volume_with_one_unit(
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
            volume_retire(&conn, &Config::default(), "L6-DRYRUN", false, true, false)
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
            volume_retire(&conn, &Config::default(), "L6-FORCED", true, false, false)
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
            volume_retire(&conn, &Config::default(), "L6-SAFE", false, false, false)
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

        #[test]
        fn refusal_json_carries_the_volume_and_the_reason() {
            // Change 3's explicit requirement: a JSON consumer must be
            // able to see WHY retirement was refused, not just observe a
            // non-zero exit. Tests the exact function the refusal branch
            // calls, so production and test share one code path -- no
            // stdout capture needed to prove the object's shape.
            let impacts = vec![RetireImpact {
                unit_name: "unitA".to_string(),
                unit_status: "active".to_string(),
                other_copies: 0,
                evidence: vec![],
                at_stake: vec![],
            }];
            let at_risk = vec!["unitA".to_string()];
            let reason = "retire volume \"L6-0001\" refused: non-interactive session with no \
                           confirmation given — refusing rather than assuming consent \
                           (re-run with --yes to proceed)";
            let json = retire_refusal_json("L6-0001", &impacts, &at_risk, reason);

            assert_eq!(json["volume"], "L6-0001");
            assert_eq!(json["consent"], "refused");
            assert_eq!(json["reason"], reason);
            assert_eq!(json["at_risk_units"][0], "unitA");
            assert_eq!(json["affected_units"][0]["unit"], "unitA");
            assert_eq!(json["affected_units"][0]["remaining_copies"], 0);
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
            let err = volume_retire(&conn, &Config::default(), "L6-STAGED", false, false, false)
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
            let err = volume_retire(&conn, &Config::default(), "L6-CLEANED", false, false, false)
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

            let err = volume_retire(&conn, &Config::default(), "L6-MIXED", false, false, false)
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
            let err = volume_retire(&conn, &Config::default(), "L6-LAST", false, false, false)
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

            let err = volume_retire(&c.conn, &Config::default(), "SPAN-1", true, false, false)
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
            let err = volume_retire(&conn, &Config::default(), "L6-LAST-YES", true, false, false)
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
                true,
                false,
                false,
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

            let err = volume_retire(&conn, &Config::default(), "L6-V2", true, false, false)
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
            volume_retire(&conn, &Config::default(), label, true, false, false).unwrap_or_else(
                |e| panic!("a {status} volume removes nothing and must not hit the floor: {e}"),
            );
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
            let msg = volume_retire(&conn, &Config::default(), "L6-GIVEUP", true, false, false)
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
                false,
                false,
            )
            .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
            volume_retire(&conn, &Config::default(), "L6-GIVEUP", true, false, false)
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

            let msg = volume_retire(&conn, &Config::default(), "L6-OLDER", true, false, false)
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
                false,
                false,
            )
            .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
            volume_retire(&conn, &Config::default(), "L6-OLDER", true, false, false)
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
            volume_retire(&conn, &Config::default(), "L6-RELEASED", true, false, false)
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
            let msg = volume_retire(&conn, &Config::default(), "L6-TEXT", true, false, false)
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
            let err = volume_retire(&conn, &Config::default(), "L6-THIN", false, false, false)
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
            volume_retire(&conn, &Config::default(), "L6-THIN-YES", true, false, false)
                .expect("--yes waives Tier 2, which is the whole distinction");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// No gate at all when every version stays at or above policy —
        /// ordinary retirement must not become a ceremony (ADR-0008's own
        /// warning).
        #[test]
        fn no_gate_at_all_when_every_version_stays_at_or_above_policy() {
            let (conn, vol_id) = setup_sealed("L6-FAT", 2);
            volume_retire(&conn, &Config::default(), "L6-FAT", false, false, false)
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
            let msg = volume_retire(&conn, &config, "L6-TO", false, false, false)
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

            volume_retire(&conn, &Config::default(), "L6-ANCIENT", false, false, false)
                .expect("ADR-0004: evidence age is shown, never a gate");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }

        /// `--dry-run` must say what the real run would do — a dry run that
        /// stayed silent about an absolute refusal would be worse than none.
        #[test]
        fn dry_run_names_the_versions_the_floor_would_refuse_on() {
            let (conn, vol_id) = setup_sealed("L6-DRY3", 0);
            volume_retire(&conn, &Config::default(), "L6-DRY3", false, true, false)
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

            let err = volume_retire(&conn, &Config::default(), "L6-WHERE", false, false, false)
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

            let msg = volume_retire(&conn, &config, "L6-WHERE-TO", false, false, false)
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

            let err = volume_retire(&conn, &Config::default(), "L6-OFF", false, false, false)
                .expect_err("a required name left empty must prompt, and a script must refuse");
            assert!(err.to_string().contains("offsite"), "{err}");
            assert_eq!(volume_status(&conn, vol_id), "sealed");
            // Tier 2 is what `--yes` waives.
            volume_retire(&conn, &Config::default(), "L6-OFF", true, false, false)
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
            volume_retire(&conn, &Config::default(), "L6-GARAGE", false, false, false)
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
            volume_retire(&conn, &config, "L6-FLOOR", false, false, false)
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

    /// Issue #89 / ADR-0004: copy-count derivations must re-qualify
    /// eligibility at USE time (is the volume currently sealed?), not
    /// trust `writes.status = 'completed'` forever — that only proves the
    /// volume was sealed AT WRITE TIME (`src/volume/session.rs` sets both
    /// in the same transaction, at confirm). `volumes.status` keeps
    /// moving afterwards; the `writes` row does not.
    ///
    /// Each test here builds a unit with one completed write to a
    /// permanently-`sealed` volume and a second completed write to a
    /// volume whose status is the dimension under test, then proves:
    ///   - the gate (`unit_mark_tape_only` / `snapshot_mark_reclaimable`)
    ///     sees 1 copy, not 2, and refuses at `min_copies = 2`;
    ///   - two SEALED volumes still count as 2 (the guard must not
    ///     false-positive on the happy path);
    ///   - `report copies` and `audit` see the SAME count the gate does —
    ///     the equality this whole change exists to establish.
    mod adr0004_copy_eligibility {
        use super::*;

        /// tenant + unit (deliberately no `current_path`: `fingerprint::
        /// classify` returns `Ok(None)` for a unit with no path, so
        /// `unit_mark_tape_only`'s dirty guard never fires here, and the
        /// snapshot below means the never-archived guard (a catalog fact,
        /// issue #462) does not either — only the copy/location-count gate
        /// under test can refuse) + one
        /// 'current' snapshot + one 'staged' stage_set completed-written
        /// to two volumes: `{name}-SEALED` (always `sealed`) and
        /// `{name}-OTHER` (status = `second_volume_status`, the dimension
        /// under test). Returns (conn, unit_id).
        fn setup_unit_with_two_volumes(
            name: &str,
            second_volume_status: &str,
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

        /// `defaults.min_copies` at its default (2);
        /// `defaults.min_locations` zeroed to isolate the copy-count
        /// gate from the location-count gate — neither volume above sets
        /// `location_id`, so without this override `location_count` would
        /// also read 0 and every refusal below would be "insufficient
        /// locations" instead of "insufficient copies", masking which
        /// check actually fired (same isolation technique as the
        /// pre-existing `config_with_zero_tape_only_thresholds`, which
        /// zeroes both because it is isolating a THIRD guard, the dirty
        /// check). The tape-only multiplier is set to 1 for the same
        /// reason: these tests are about which volumes COUNT, and at the
        /// default 2x every copy floor would double (ADR-0012 2026-10-12 item
        /// 43, which `tape_only_floors` below tests on its own).
        fn config_isolating_copy_count() -> Config {
            let mut config = Config::default();
            config.defaults.min_locations = 0;
            config.compaction.tape_only_safety_multiplier = 1;
            config
        }

        fn mark_tape_only_refuses_for_status(status: &str) {
            let name = format!("mto-{status}");
            let (conn, _unit_id) = setup_unit_with_two_volumes(&name, status);
            let config = config_isolating_copy_count();
            let err = unit_mark_tape_only(&conn, &config, &name, false, false).expect_err(
                &format!("a {status} second volume must not count toward min_copies"),
            );
            let msg = err.to_string();
            assert!(
                msg.contains("insufficient copies: 1 < 2"),
                "status {status}: {msg}"
            );
        }

        #[test]
        fn mark_tape_only_refuses_when_second_volume_is_quarantined() {
            mark_tape_only_refuses_for_status("quarantined");
        }

        #[test]
        fn mark_tape_only_refuses_when_second_volume_is_retired() {
            mark_tape_only_refuses_for_status("retired");
        }

        #[test]
        fn mark_tape_only_refuses_when_second_volume_is_erased() {
            mark_tape_only_refuses_for_status("erased");
        }

        #[test]
        fn mark_tape_only_counts_two_sealed_volumes_as_two() {
            let (conn, _unit_id) = setup_unit_with_two_volumes("mto-both-sealed", "sealed");
            let config = config_isolating_copy_count();
            unit_mark_tape_only(&conn, &config, "mto-both-sealed", false, false).expect(
                "two sealed volumes must satisfy min_copies=2 -- the guard must not false-positive",
            );
        }

        /// Issue #73 / ADR-0006: `unit mark-tape-only`'s copy AND location
        /// gates must count a recorded warehouse deposit. The fixture has
        /// exactly one sealed tape at `home` plus a deposit at `glacier`,
        /// so the tape half alone is 1 copy / 1 location and BOTH default
        /// thresholds (2/2) fail; with the deposit counted both are met.
        /// The tape-only multiplier is 1 here so the thresholds are the
        /// defaults' own (item 43's multiplied floors are `tape_only_floors`'s).
        #[test]
        fn mark_tape_only_counts_a_warehouse_deposit_toward_copies_and_locations() {
            let (conn, _unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 1;
            assert_eq!(config.defaults.min_copies, 2);
            assert_eq!(config.defaults.min_locations, 2);
            unit_mark_tape_only(&conn, &config, "photos", false, false).expect(
                "one sealed tape at home plus a warehouse deposit at glacier is 2 copies in 2 locations",
            );
        }

        #[test]
        fn mark_tape_only_with_zero_eligible_copies_is_tier3() {
            // The CTO's ruling of 2026-11-24 (#606 C-1) changes the ADR-0008
            // interaction this test pinned (issue #89): a unit whose every
            // copy has become ineligible has no copy on any tape, by the
            // ruling's own definition of a copy (a version's slices on a
            // volume that is not erased, retired or quarantined), and is
            // refused at Tier 3, `--force` included. It used to be Tier 2,
            // confirmable, on the coordinator's earlier decision that a
            // quarantined-only unit is degraded, not incoherent.
            let name = "mto-zero-eligible";
            let (conn, _unit_id) = setup_unit_with_two_volumes(name, "quarantined");
            // Issue #242: quarantine is a condition now, not a status move.
            conn.execute(
                &format!(
                    "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = '{name}-SEALED'"
                ),
                [],
            )
            .unwrap();

            let config = config_isolating_copy_count();
            for force in [false, true] {
                let msg = unit_mark_tape_only(&conn, &config, name, force, false)
                    .expect_err("zero eligible copies is no copy on any tape")
                    .to_string();
                assert!(
                    msg.contains("has no copy on any tape")
                        && msg.contains("retired, erased or quarantined")
                        && msg.contains("cannot be overridden"),
                    "force {force}: {msg}"
                );
            }
        }

        /// #618's pin: the no-copy-on-any-tape refusal under `--json` is the
        /// never-archived one's shape, a plain error and exit 2
        /// (`assert_mark_tape_only_tier3_under_json_is_plain`).
        #[test]
        fn mark_tape_only_no_tape_copy_refusal_under_json_is_pinned() {
            let name = "mto-json-tier3";
            let (conn, _unit_id) = setup_unit_with_two_volumes(name, "quarantined");
            conn.execute(
                &format!(
                    "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = '{name}-SEALED'"
                ),
                [],
            )
            .unwrap();
            let config = config_isolating_copy_count();
            for force in [false, true] {
                let err = unit_mark_tape_only(&conn, &config, name, force, true)
                    .expect_err("no copy on any tape is refused under --json too");
                super::assert_mark_tape_only_tier3_under_json_is_plain(
                    err,
                    name,
                    "has no copy on any tape",
                );
            }
            let status: String = conn
                .query_row("SELECT status FROM units WHERE name = ?1", [name], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(status, "active");
        }

        /// ADR-0012 item 315 (DP-1, #613): Tier 3 holds whenever no version
        /// STILL IN SERVICE has a copy on a tape that counts. A unit whose
        /// only tape copies are of a released version (`reclaimable` or
        /// `purged`) is refused at Tier 3, `--force` included, as every other
        /// floor treats a released version as given up. On the unfixed code
        /// it passed Tier 3 and `--force` marked it tape-only.
        #[test]
        fn mark_tape_only_with_copies_only_of_a_released_version_is_tier3() {
            for released in ["reclaimable", "purged"] {
                let name = format!("mto-{released}");
                let (conn, unit_id) = setup_unit_with_two_volumes(&name, "sealed");
                conn.execute(
                    "UPDATE snapshots SET status = ?1 WHERE unit_id = ?2",
                    params![released, unit_id],
                )
                .unwrap();
                let config = config_isolating_copy_count();
                for force in [false, true] {
                    let msg = unit_mark_tape_only(&conn, &config, &name, force, false)
                        .expect_err("a released version's copies are not a copy for Tier 3")
                        .to_string();
                    assert!(
                        msg.contains("has no copy on any tape")
                            && msg.contains("versions given up (reclaimable or purged)")
                            && msg.contains(&format!("v1, is {released}"))
                            && msg.contains("tapectl snapshot create")
                            && msg.contains("cannot be overridden"),
                        "{released}, force {force}: {msg}"
                    );
                    let status: String = conn
                        .query_row("SELECT status FROM units WHERE id = ?1", [unit_id], |r| {
                            r.get(0)
                        })
                        .unwrap();
                    assert_eq!(status, "active", "{released}, force {force}");
                    // The remedy is a recipe the CLI accepts as printed.
                    let lines = crate::cli::operations::remedy_commands::named_commands(&msg, &[]);
                    assert!(
                        lines
                            .iter()
                            .any(|l| l.starts_with("tapectl snapshot create"))
                            && lines.iter().any(|l| l.starts_with("tapectl stage create"))
                            && lines.iter().any(|l| l.starts_with("tapectl volume write")),
                        "{lines:?}"
                    );
                    for line in &lines {
                        crate::cli::operations::remedy_commands::assert_parses(line);
                    }
                }
            }
        }

        /// The control for item 315: a released v1 on tape beside an
        /// in-service v2 with a copy passes Tier 3 (and, both copies being
        /// v2's, the copy count too).
        #[test]
        fn mark_tape_only_with_an_in_service_copy_beside_a_released_one_passes_tier3() {
            let name = "mto-released-and-current";
            let (conn, unit_id) = setup_unit_with_two_volumes(name, "sealed");
            conn.execute(
                "UPDATE snapshots SET status = 'reclaimable' WHERE unit_id = ?1",
                [unit_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 2, 'full', 'current', '/src')",
                [unit_id],
            )
            .unwrap();
            let v2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'staged', 524288)",
                [v2],
            )
            .unwrap();
            let set2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT ?1, ?2, id, 'completed' FROM volumes",
                params![set2, v2],
            )
            .unwrap();
            unit_mark_tape_only(&conn, &config_isolating_copy_count(), name, false, false)
                .expect("v2 is in service with two copies");
        }

        /// Item 315 must not refuse MORE than item 310 on a sound catalog:
        /// two current versions, v1 with copies and v2 with none, is Tier 2
        /// (v2's fact, which `--force` answers), never Tier 3. A MIN over
        /// the current versions (`CoverageQuery::current_unit`) would read 0
        /// here and refuse.
        #[test]
        fn mark_tape_only_with_one_current_version_on_tape_is_not_tier3() {
            let name = "mto-v2-unwritten";
            let (conn, unit_id) = setup_unit_with_two_volumes(name, "sealed");
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 2, 'full', 'current', '/src')",
                [unit_id],
            )
            .unwrap();
            let config = config_isolating_copy_count();
            let msg = unit_mark_tape_only(&conn, &config, name, false, false)
                .expect_err("v2 has no copy: a Tier-2 fact")
                .to_string();
            assert!(!msg.contains("has no copy on any tape"), "{msg}");
            unit_mark_tape_only(&conn, &config, name, true, false)
                .expect("--force answers Tier 2: v1 is in service and on tape");
        }

        /// tenant + unit + TWO snapshots: v1 ('current', the one to be
        /// marked reclaimable -- a newer version never demotes its
        /// predecessor, issue #362) and v2 ('current', the superseding
        /// snapshot whose coverage `snapshot_mark_reclaimable` actually
        /// measures) + v2's 'staged' stage_set completed-written to two
        /// volumes, same SEALED / `second_volume_status` shape as
        /// `setup_unit_with_two_volumes`. Returns (conn, unit_id).
        fn setup_reclaimable_fixture(name: &str, second_volume_status: &str) -> (Connection, i64) {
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

            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 2, 'full', 'current', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap2_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snap2_id],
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
                params![stage_set_id, snap2_id, vol1_id],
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
                params![stage_set_id, snap2_id, vol2_id],
            )
            .unwrap();

            (conn, unit_id)
        }

        /// A version no current version supersedes is the unit's only current
        /// version: marking it reclaimable is not a coverage shortfall the
        /// #348 consent gate may accept. `--yes` (and so a terminal's "y",
        /// which the same gate would take) must not pass it; only an
        /// explicit `--force` does, as before #348 (review of 2026-09-29).
        #[test]
        fn mark_reclaimable_without_a_superseder_is_force_only_not_yes() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('uuid-only', 'only-version', ?1, 'mtime_size', 1, 'active')",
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
            let config = Config::default();

            let err =
                snapshot_mark_reclaimable(&conn, &config, "only-version", 1, false, true, false)
                    .expect_err("--yes must not release the only current version");
            assert!(
                err.to_string().contains("only an explicit --force"),
                "{err}"
            );
            let status: String = conn
                .query_row(
                    "SELECT status FROM snapshots WHERE unit_id = ?1 AND version = 1",
                    params![unit_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "current", "a refused mark must change nothing");

            snapshot_mark_reclaimable(&conn, &config, "only-version", 1, true, false, false)
                .expect("an explicit --force still overrides it");
            let status: String = conn
                .query_row(
                    "SELECT status FROM snapshots WHERE unit_id = ?1 AND version = 1",
                    params![unit_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "reclaimable");
        }

        fn mark_reclaimable_refuses_for_status(status: &str) {
            let name = format!("rec-{status}");
            // `Config::default()`'s `resolved.required_locations` stays
            // empty (no archive_set bound to this unit), so the location
            // precondition is skipped entirely and only the copy-count
            // precondition under test can refuse.
            let config = Config::default();
            let (conn, _unit_id) = setup_reclaimable_fixture(&name, status);
            let err = snapshot_mark_reclaimable(&conn, &config, &name, 1, false, false, false).expect_err(
                &format!(
                    "a {status} second volume must not count toward the superseding snapshot's coverage"
                ),
            );
            let msg = err.to_string();
            assert!(
                msg.contains("has 1 copies, needs 2"),
                "status {status}: {msg}"
            );
        }

        #[test]
        fn mark_reclaimable_refuses_when_second_volume_is_quarantined() {
            mark_reclaimable_refuses_for_status("quarantined");
        }

        #[test]
        fn mark_reclaimable_refuses_when_second_volume_is_retired() {
            mark_reclaimable_refuses_for_status("retired");
        }

        #[test]
        fn mark_reclaimable_refuses_when_second_volume_is_erased() {
            mark_reclaimable_refuses_for_status("erased");
        }

        #[test]
        fn mark_reclaimable_counts_two_sealed_volumes_as_two() {
            let (conn, _unit_id) = setup_reclaimable_fixture("rec-both-sealed", "sealed");
            let config = Config::default();
            snapshot_mark_reclaimable(&conn, &config, "rec-both-sealed", 1, false, false, false)
                .expect("two sealed volumes on the superseding snapshot must satisfy min_copies=2");
        }

        /// Issue #348: a failed precondition is ADR-0008 Tier 2, asked
        /// through `cli::consent::confirm`, and `--force` is the advance
        /// consent — the one path through the gate a non-interactive run
        /// has besides `--yes`. Superseding v2 has 1 copy against
        /// `min_copies` 2 (its other volume is retired): refused without
        /// `--force` (`mark_reclaimable_refuses_when_second_volume_is_retired`),
        /// marked with it.
        #[test]
        fn mark_reclaimable_with_force_proceeds_past_a_failed_precondition() {
            let name = "rec-forced";
            let (conn, unit_id) = setup_reclaimable_fixture(name, "retired");
            let config = Config::default();
            snapshot_mark_reclaimable(&conn, &config, name, 1, true, false, false)
                .expect("--force confirms a Tier-2 shortfall in advance");
            let status: String = conn
                .query_row(
                    "SELECT status FROM snapshots WHERE unit_id = ?1 AND version = 1",
                    params![unit_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "reclaimable");
        }

        /// Issue #348: `--force` waives a shortfall it has been told about,
        /// not a policy nobody can read. The preconditions are assessed
        /// under `--force` too (before #348 `--force` skipped them
        /// entirely), so a policy that cannot be resolved refuses, naming
        /// the layer that broke — as `unit mark-tape-only`, which also
        /// resolves before its gate, does. Deliberate: this gate greenlights
        /// deleting a version's data.
        #[test]
        fn mark_reclaimable_with_force_still_refuses_a_policy_it_cannot_resolve() {
            let name = "rec-unresolvable";
            let (conn, unit_id) = setup_reclaimable_fixture(name, "retired");
            let mut config = Config::default();
            config.defaults.slice_size = "not-a-size".to_string();
            let err = snapshot_mark_reclaimable(&conn, &config, name, 1, true, false, false)
                .expect_err("an unresolvable policy is not waived by --force");
            assert!(
                matches!(err, TapectlError::PolicyUnresolvable { .. }),
                "refused on the policy, not the shortfall: {err}"
            );
            let status: String = conn
                .query_row(
                    "SELECT status FROM snapshots WHERE unit_id = ?1 AND version = 1",
                    params![unit_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "current", "nothing was marked");
        }

        /// Issue #348: the consent gate's non-interactive refusal says
        /// "re-run with --yes to proceed", which is true only if the global
        /// `--yes` reaches the handler — so this goes through
        /// `cli::snapshot::run`, the dispatch `main` calls with `cli.yes`,
        /// not the handler. (`cfg(test)` makes stdin a non-terminal.)
        #[test]
        fn mark_reclaimable_through_dispatch_takes_the_global_yes() {
            use crate::cli::snapshot::{run, SnapshotCommands};
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().to_path_buf());
            let config = Config::default();
            let mark = |name: &str| SnapshotCommands::MarkReclaimable {
                name: name.to_string(),
                version: 1,
                force: false,
            };

            let (conn, _) = setup_reclaimable_fixture("rec-no-yes", "retired");
            let err = run(
                &conn,
                &paths,
                &config,
                &mark("rec-no-yes"),
                false,
                false,
                false,
            )
            .expect_err("neither --force nor --yes: a non-interactive run refuses");
            let msg = err.to_string();
            assert!(
                msg.contains("refused: non-interactive session")
                    && msg.contains("re-run with --yes")
                    && msg.contains("has 1 copies, needs 2")
                    && msg.contains("(`--force` or `--yes` confirms this in advance)"),
                "the refusal names the shortfall and both ways to confirm: {msg}"
            );

            let (conn, unit_id) = setup_reclaimable_fixture("rec-yes", "retired");
            run(&conn, &paths, &config, &mark("rec-yes"), false, false, true)
                .expect("the global --yes confirms the shortfall in advance");
            let status: String = conn
                .query_row(
                    "SELECT status FROM snapshots WHERE unit_id = ?1 AND version = 1",
                    params![unit_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "reclaimable");
        }

        /// The property this whole change exists to establish: the gate
        /// (`unit_mark_tape_only`), `report copies`
        /// (`cli::report::copies_rows`), and `audit`
        /// (`cli::audit::copy_count_for_unit`) must never disagree about
        /// how many copies a unit has. Same fixture, three surfaces, one
        /// number.
        #[test]
        fn gate_report_and_audit_agree_on_the_copy_count() {
            let (conn, unit_id) = setup_unit_with_two_volumes("parity-unit", "quarantined");

            let config = config_isolating_copy_count();
            let err = unit_mark_tape_only(&conn, &config, "parity-unit", false, false)
                .expect_err("gate must refuse with only 1 eligible copy");
            assert!(
                err.to_string().contains("insufficient copies: 1 < 2"),
                "{err}"
            );

            let rows = crate::cli::report::copies_rows(&conn, Some("parity-unit")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].1, 1,
                "report copies must agree with the gate: 1, not 2"
            );

            let audit_copies = crate::cli::audit::copy_count_for_unit(&conn, unit_id).unwrap();
            assert_eq!(audit_copies, 1, "audit must agree with the gate: 1, not 2");
        }
    }

    /// Issue #153 / ADR-0012: which of a unit's current versions is
    /// thinnest, surfaced by `unit mark-tape-only` alongside the
    /// unit-wide minimum `copy_count` computes.
    mod thinnest_version_display {
        use super::*;

        /// tenant + unit + TWO `'current'` snapshots with DIFFERING copy
        /// counts: v1 on two sealed volumes (2 copies), v2 on one (1
        /// copy) -- the thinnest. Returns `(conn, unit_id)`.
        fn setup_unit_with_two_current_versions_of_differing_thinness(
            name: &str,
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

            // v1: two sealed volumes -- 2 copies.
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', 'current', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap1 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snap1],
            )
            .unwrap();
            let ss1 = conn.last_insert_rowid();
            for label in [format!("{name}-A"), format!("{name}-B")] {
                conn.execute(
                    &format!(
                        "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                              capacity_bytes, status)
                         VALUES ('{label}', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')"
                    ),
                    [],
                )
                .unwrap();
                let vid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss1, snap1, vid],
                )
                .unwrap();
            }

            // v2: one sealed volume -- 1 copy, the thinnest.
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
            let ss2 = conn.last_insert_rowid();
            conn.execute(
                &format!(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES ('{name}-C', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')"
                ),
                [],
            )
            .unwrap();
            let vid2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss2, snap2, vid2],
            )
            .unwrap();

            (conn, unit_id)
        }

        #[test]
        fn thinnest_current_version_picks_the_version_with_fewer_copies() {
            let (conn, unit_id) =
                setup_unit_with_two_current_versions_of_differing_thinness("mv-thin");
            let thinnest = thinnest_current_version(&conn, unit_id).unwrap().unwrap();
            assert_eq!(thinnest.version, 2, "v2 has only 1 copy, v1 has 2");
            assert_eq!(thinnest.copies, 1);
            assert_eq!(thinnest.total_current_versions, 2);
            assert_eq!(
                thinnest.describe(),
                "version 2 of 2 current versions has the fewest copies: 1",
                "must name the VERSION, not just the count -- the #91 lesson: \
                 this line is read with zero surrounding context"
            );
        }

        #[test]
        fn thinnest_current_version_is_none_without_a_current_snapshot() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('uuid-mv-empty', 'mv-empty', ?1, 'mtime_size', 1, 'active')",
                params![tid],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            assert!(thinnest_current_version(&conn, unit_id).unwrap().is_none());
        }

        /// The CLI command must not choke computing this display: same
        /// fixture, driven through `unit_mark_tape_only` end to end.
        #[test]
        fn mark_tape_only_succeeds_and_computes_a_thinnest_version_for_a_multi_version_unit() {
            let (conn, unit_id) =
                setup_unit_with_two_current_versions_of_differing_thinness("mv-thin-cli");
            let mut config = Config::default();
            // Isolate the display from the Tier-2 gate: this fixture's
            // unit-wide copy_count is MIN(2, 1) = 1 under the #153 fix,
            // which would otherwise refuse below the default threshold of
            // 2 -- zero out the thresholds so the command reaches the
            // evidence display unconditionally.
            config.defaults.min_copies = 0;
            config.defaults.min_locations = 0;
            unit_mark_tape_only(&conn, &config, "mv-thin-cli", false, false)
                .expect("command must succeed and compute the thinnest-version display");
            let thinnest = thinnest_current_version(&conn, unit_id).unwrap().unwrap();
            assert_eq!(thinnest.version, 2);
            assert_eq!(thinnest.copies, 1);
        }
    }

    /// Issue #90 (re-scoped): `report reclaimable` and `snapshot
    /// mark-reclaimable` must never disagree about what is releasable.
    /// They share `policy::reclaimable::assess`; these tests are the
    /// property that sharing exists to guarantee.
    mod supersedable_agreement {
        use super::*;
        use crate::policy::reclaimable::{assess, tests::setup, ReclaimVerdict};

        #[test]
        fn a_blocked_verdict_means_mark_reclaimable_refuses() {
            let (conn, unit) = setup("agree-blocked", 2, "quarantined", "active");
            let config = Config::default();
            let verdict = assess(&conn, &config, &unit, 1).unwrap();
            let reason = match verdict {
                ReclaimVerdict::Blocked { reason, .. } => reason,
                other => panic!("expected Blocked, got {other:?}"),
            };

            let err =
                snapshot_mark_reclaimable(&conn, &config, "agree-blocked", 1, false, false, false)
                    .expect_err("assess said Blocked, so the gate must refuse");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("\n{reason}\n")),
                "the report's reason text IS the fact the gate refuses with: {msg}"
            );
            assert!(
                msg.contains("refused: non-interactive session"),
                "a failed precondition goes through the consent gate (issue #348): {msg}"
            );
        }

        #[test]
        fn a_releasable_verdict_means_mark_reclaimable_succeeds() {
            let (conn, unit) = setup("agree-ok", 2, "sealed", "active");
            let config = Config::default();
            assert!(
                matches!(
                    assess(&conn, &config, &unit, 1).unwrap(),
                    ReclaimVerdict::Releasable { .. }
                ),
                "fixture must be releasable"
            );
            snapshot_mark_reclaimable(&conn, &config, "agree-ok", 1, false, false, false)
                .expect("assess said Releasable, so the gate must accept");
        }

        /// Issue #425 (ADR-0012 2026-10-12 items 46 and 47): a tape-only
        /// unit whose superseding version holds 4 copies in ONE place meets
        /// the copy floor (2 x 2) and is short of `min_locations` 2, which
        /// only `unit mark-tape-only` used to read. The gate refuses with
        /// `assess`'s reason — the same one `report reclaimable` prints —
        /// and it stays a Tier-2 consent gate: `--force` proceeds.
        #[test]
        fn four_copies_in_one_place_refuses_a_tape_only_release_until_consent() {
            use crate::policy::reclaimable::tests::add_copy_of_top;
            let name = "agree-one-place";
            let (conn, unit) = setup(name, 2, "sealed", "tape_only");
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
            add_copy_of_top(&conn, name, "agree-one-place-HOME3", "home");
            add_copy_of_top(&conn, name, "agree-one-place-HOME4", "home");
            let config = Config::default();
            let reason = match assess(&conn, &config, &unit, 1).unwrap() {
                ReclaimVerdict::Blocked { reason, .. } => reason,
                other => panic!("expected Blocked on the place floor, got {other:?}"),
            };
            assert_eq!(
                reason,
                "superseding v2 has copies in 1 location, needs 2 ([defaults] min_locations)"
            );

            let err = snapshot_mark_reclaimable(&conn, &config, name, 1, false, false, false)
                .expect_err("one place is short of min_locations 2");
            let msg = err.to_string();
            assert!(msg.contains(&format!("\n{reason}\n")), "{msg}");
            assert!(msg.contains("refused: non-interactive session"), "{msg}");
            let status = |conn: &Connection| -> String {
                conn.query_row("SELECT status FROM snapshots WHERE version = 1", [], |r| {
                    r.get(0)
                })
                .unwrap()
            };
            assert_eq!(status(&conn), "current");

            snapshot_mark_reclaimable(&conn, &config, name, 1, true, false, false)
                .expect("Tier 2: --force confirms the shortfall in advance");
            assert_eq!(status(&conn), "reclaimable");
        }
    }

    /// What `main` makes of `err` for the command line `argv` (#618's pins,
    /// owed before R3 moves the command): the exit code its error contract
    /// gives, the JSON payload the error carries (`None` for a plain
    /// error), and the one document `--json` prints on stdout (ADR-0012
    /// item 212), built the way `main` builds it.
    fn as_main_reports_it(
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
    fn json_keys(value: &serde_json::Value) -> Vec<String> {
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
    mod floor_read_again {
        use super::*;

        /// A catalog on a file: `L6-A` (sealed) and `OTHER-VOL` (sealed)
        /// each hold `unitA` v1's only stage set; `L6-A` is mounted on
        /// cartridge `BC-RET` (`in_use`). Returns (conn, db file, L6-A's id,
        /// OTHER-VOL's id, the cartridge's id, the TempDir guard).
        fn world() -> (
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
                    volume_retire(&other, &Config::default(), "OTHER-VOL", true, false, false)
                        .expect("the other retirement passes its own floor: L6-A still counts");
                }));
            });
        }

        fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        fn events_on(conn: &Connection, entity_type: &str, id: i64) -> i64 {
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
            let run = volume_retire(&conn, &Config::default(), "L6-A", true, false, false);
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
                true,
                false,
                false,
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
            let run = cartridge_mark_erased(&conn, "BC-RET", true, false, false, false);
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
                true,
                false,
                true,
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
            let run = cartridge_mark_erased(&conn, "BC-RET", true, false, false, true);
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
            volume_retire(&conn, &Config::default(), "L6-A", true, false, false).unwrap();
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
                true,
                false,
                false,
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");

            let (conn, _db, a, _, cart, _tmp) = world();
            cartridge_mark_erased(&conn, "BC-RET", true, false, false, false).unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "erased");
            assert_eq!(status_of(&conn, "cartridges", cart), "available");

            let (conn, _db, a, _, cart, _tmp) = world();
            crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
        }
    }

    /// A-4 (#613): a change and its audit row are one transaction. With
    /// the audit row refused (a trigger in the test catalog), the change is
    /// rolled back; without the trigger, the same call commits both.
    mod audit_row_with_its_change {
        use super::*;

        pub(in crate::cli::operations) fn refuse_audit_rows(conn: &Connection) {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_the_audit_row BEFORE INSERT ON main.events
                 BEGIN SELECT RAISE(ABORT, 'the audit row cannot be written'); END;",
            )
            .unwrap();
        }

        pub(in crate::cli::operations) fn allow_audit_rows(conn: &Connection) {
            conn.execute_batch("DROP TRIGGER temp.refuse_the_audit_row")
                .unwrap();
        }

        fn snapshot_status(conn: &Connection) -> String {
            conn.query_row("SELECT status FROM snapshots", [], |r| r.get(0))
                .unwrap()
        }

        #[test]
        fn mark_reclaimable_is_rolled_back_when_its_audit_row_fails() {
            let (conn, _) =
                super::volume_retire_consent::setup_volume_with_one_unit("L6-REC", true);
            let mark = |conn: &Connection| {
                snapshot_mark_reclaimable(conn, &Config::default(), "unitA", 1, true, false, false)
            };
            refuse_audit_rows(&conn);
            let err = mark(&conn).expect_err("the audit row is refused");
            assert!(err.to_string().contains("cannot be written"), "{err}");
            assert_eq!(
                snapshot_status(&conn),
                "current",
                "the change is rolled back"
            );
            allow_audit_rows(&conn);
            mark(&conn).expect("the control: both are written");
            assert_eq!(snapshot_status(&conn), "reclaimable");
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
            volume_retire(&conn, &Config::default(), "L6-CART", false, false, false).unwrap();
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
            volume_retire(&conn, &Config::default(), "L6-CART", false, false, false).unwrap();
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
            volume_retire(&conn, &Config::default(), "L6-CART", false, false, false).unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "in_use");
        }

        /// A volume that is already retired/erased is NOT live, so it does
        /// not hold the cartridge hostage — `coverage::in_service` is the
        /// predicate, not "is there any row".
        #[test]
        fn an_already_retired_neighbour_does_not_hold_the_cartridge() {
            let (conn, cart_id, _) = setup();
            add_volume_on(&conn, cart_id, "L6-DEAD", "retired");
            volume_retire(&conn, &Config::default(), "L6-CART", false, false, false).unwrap();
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
            volume_retire(&conn, &Config::default(), "L6-CART", false, false, false).unwrap();
            assert_eq!(cartridge_status(&conn, cart_id), "retired_permanent");
        }

        /// A volume bound to nothing (pre-ADR-0010, or a drive with no
        /// readable medium serial) retires exactly as before.
        #[test]
        fn an_unbound_volume_retires_with_no_cartridge_to_free() {
            let (conn, vol_id) =
                super::volume_retire_consent::setup_volume_with_one_unit("L6-LOOSE", true);
            volume_retire(&conn, &Config::default(), "L6-LOOSE", false, false, false).unwrap();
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
            volume_retire(&conn, &Config::default(), "L6-CART", false, true, false).unwrap();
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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
                false,
                false,
                false,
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
                false,
                false,
                false,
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
                false,
                false,
                false,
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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
                false,
                false,
                false,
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
                false,
                true,
                false,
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
                false,
                true,
                false,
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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
                true,
                false,
                false,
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

            cartridge_unretire(&conn, "BC-RET", false, false).unwrap();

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
            cartridge_unretire(&conn, "BC-RET", false, false).unwrap();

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
            let err = cartridge_unretire(&conn, "BC-RET", false, false).unwrap_err();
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

            cartridge_unretire(&conn, "BC-RET", false, false).expect(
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

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup_retired();
            cartridge_unretire(&conn, "BC-RET", true, false).expect("dry-run must succeed");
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

            cartridge_unretire(&conn, "BC-RET", true, false).expect("dry-run must succeed");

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
            let err = cartridge_unretire(&conn, "NOPE", false, false).unwrap_err();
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
                true,
                false,
                false,
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");

            cartridge_unretire(&conn, "BC-RET", false, false).unwrap();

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

            cartridge_unretire(&conn, "BC-RET", false, false).expect(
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

            cartridge_unretire(&conn, "BC-RET", false, false)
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

            cartridge_unretire(&conn, "BC-RET", false, false).unwrap();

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

            cartridge_unretire(&conn, "BC-RET", false, false).unwrap();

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
            cartridge_mark_erased(&conn, "BC001", false, false, false, false)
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
            cartridge_mark_erased(&conn, "BC001", true, false, false, false)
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
            cartridge_mark_erased(&conn, "BC001", true, false, false, false)
                .expect("--force must override the pending_erase precondition");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
        }

        #[test]
        fn global_yes_also_overrides_a_cartridge_not_in_pending_erase() {
            // Proves the OR: the global --yes suffices on its own, not
            // only the command-local --force.
            let (conn, cart_id, _vol_id) = setup_cartridge("in_use", false);
            cartridge_mark_erased(&conn, "BC001", false, true, false, false)
                .expect("the global --yes must also override, not just --force");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup_cartridge("in_use", true);
            cartridge_mark_erased(&conn, "BC001", false, false, true, false)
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
        /// capture needed to prove the wording (the `retire_refusal_json`
        /// pattern above).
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
            let err = cartridge_mark_erased(&conn, "BC001", false, false, false, false)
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
            let err = cartridge_mark_erased(&conn, "BC001", false, false, false, false)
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
            let err = cartridge_mark_erased(&conn, "BC001", true, true, false, false)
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
            let err = cartridge_mark_erased(&conn, "BC-RET", true, false, false, false)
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
            let err = cartridge_mark_erased(&conn, "BC-RET", false, true, false, false)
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
            volume_retire(&conn, &Config::default(), "L6-CART", true, false, false)
                .expect("retiring the volume with a copy elsewhere must succeed");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "pending_erase",
                "retiring the cartridge's only live volume must free it via \
                 `free_cartridge_if_last_live`"
            );

            cartridge_mark_erased(&conn, "BC-RET", false, false, false, false).expect(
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
            cartridge_mark_erased(&conn, "BC-RET", true, false, false, false)
                .expect("a real other copy must let the floor pass through (issue #289)");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
            assert_eq!(volume_status(&conn, vol_id), "erased");
        }
    }

    /// Issue #38/H12: `db_import`'s always-on ADR-0008 Tier-2 consent
    /// gate. Only the `assume_yes: true` path is exercised at this level
    /// (safe -- short-circuits before stdin); the refusal path itself is
    /// proven, with dependency-injected stdin, in `cli::consent`'s tests.
    mod db_import_consent {
        use super::*;

        /// A fresh tapectl home (real files, not `:memory:` -- `db_import`
        /// opens the destination and source by path) with one tenant row
        /// named `marker_name`, so a test can tell before/after content
        /// apart with a single SELECT.
        fn temp_home_with_marker_tenant(
            marker_name: &str,
        ) -> (tempfile::TempDir, crate::config::TapectlPaths) {
            let tmp = TempDir::new().unwrap();
            let paths = crate::config::TapectlPaths::new(tmp.path().to_path_buf());
            paths.ensure_dirs().unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![marker_name],
            )
            .unwrap();
            drop(conn);
            (tmp, paths)
        }

        fn marker_tenant_name(paths: &crate::config::TapectlPaths) -> String {
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.query_row("SELECT name FROM tenants LIMIT 1", [], |r| r.get(0))
                .unwrap()
        }

        #[test]
        fn dry_run_does_not_touch_the_destination_database() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let (_src_tmp, src_paths) = temp_home_with_marker_tenant("source-marker");

            db_import(
                &dest_paths,
                src_paths.db_file.to_str().unwrap(),
                false,
                true,
                false,
            )
            .expect("dry-run must succeed");

            assert_eq!(
                marker_tenant_name(&dest_paths),
                "dest-original",
                "dry-run must not touch the destination database"
            );
        }

        #[test]
        fn assume_yes_overwrites_the_destination_with_the_source() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let (_src_tmp, src_paths) = temp_home_with_marker_tenant("source-marker");

            db_import(
                &dest_paths,
                src_paths.db_file.to_str().unwrap(),
                true,
                false,
                false,
            )
            .expect("assume_yes must let the import proceed");

            assert_eq!(
                marker_tenant_name(&dest_paths),
                "source-marker",
                "the destination must now hold the source's content"
            );
        }

        /// Issue #530: the copy of what `db import` replaces is made and
        /// synced BEFORE the replacement. Stopped between the two, as a
        /// killed process stops there, the live catalog is as it was and
        /// the kept copy is whole; nothing half-built is left beside them.
        #[test]
        fn stopped_between_the_kept_copy_and_the_replacement_loses_nothing() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let (_src_tmp, src_paths) = temp_home_with_marker_tenant("source-marker");

            let err = db_import_stepping(
                &dest_paths,
                src_paths.db_file.to_str().unwrap(),
                true,
                false,
                false,
                &mut || Err(TapectlError::Other("killed here".to_string())),
            )
            .expect_err("the import was stopped");
            assert!(err.to_string().contains("killed here"), "{err}");

            let names: Vec<String> = fs::read_dir(&dest_paths.home)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            let kept: Vec<&String> = names
                .iter()
                .filter(|n| n.starts_with("tapectl-replaced-") && n.ends_with(".db"))
                .collect();
            assert_eq!(kept.len(), 1, "{names:?}");
            assert!(
                !names.iter().any(|n| n.contains(".import-")),
                "nothing half-built: {names:?}"
            );
            let kept_conn = rusqlite::Connection::open_with_flags(
                dest_paths.home.join(kept[0]),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let kept_name: String = kept_conn
                .query_row("SELECT name FROM tenants LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(kept_name, "dest-original", "the kept copy is whole");
            assert_eq!(
                marker_tenant_name(&dest_paths),
                "dest-original",
                "the live catalog is as it was"
            );
        }

        #[test]
        fn missing_source_errors_before_touching_anything() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let err = db_import(
                &dest_paths,
                "/nonexistent/path/to/nowhere.db",
                true,
                false,
                false,
            )
            .expect_err("a missing import source must error");
            assert!(err.to_string().contains("not found"), "{err}");
            assert_eq!(
                marker_tenant_name(&dest_paths),
                "dest-original",
                "a rejected import must not touch the destination"
            );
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
            volume_retire(conn, &Config::default(), LABEL, true, false, false).expect("retired");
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
            let err = volume_unretire(conn, LABEL, false, false)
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
                volume_unretire(&conn, LABEL, true, false).expect("a dry run");
                assert_eq!(rows(&conn, v, c), retired);
                assert_eq!(events(&conn).len(), n);

                volume_unretire(&conn, LABEL, false, false).expect("returned to service");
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
            cartridge_mark_erased(&conn, BARCODE, true, false, false, false).unwrap();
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
                true,
                false,
                false,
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
                true,
                false,
                false,
            )
            .unwrap();
            refused(&conn, "cartridge unretire");
        }

        #[test]
        fn an_unknown_label_is_volume_not_found() {
            let conn = crate::db::open_memory().unwrap();
            let err = volume_unretire(&conn, "NOPE", false, false).unwrap_err();
            assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err}");
        }
    }

    /// A-3 (#613; ADR-0012 items 316 and 326): `db import` takes and holds
    /// the locks a session holds (the staging admission lock, every drive
    /// lock, the session lock of every volume and the staging lock of every
    /// stage set) across the replace, and refuses, changing nothing, while
    /// any of them is held. A held lock here is a second open file
    /// description's `flock`, which conflicts with the import's even inside
    /// one process, as a second process's would.
    mod db_import_locks {
        use super::*;
        use crate::staging::lock;
        use nix::fcntl::{Flock, FlockArg};

        const LABEL: &str = "L6-LIVE";

        /// A home whose catalog names one volume, `LABEL`, and one tenant
        /// `marker`; returns its volume id too.
        fn home(marker: &str) -> (TempDir, TapectlPaths, i64) {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().to_path_buf());
            paths.ensure_dirs().unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![marker],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
                params![LABEL],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();
            drop(conn);
            (tmp, paths, volume_id)
        }

        fn marker(paths: &TapectlPaths) -> String {
            let conn = rusqlite::Connection::open_with_flags(
                &paths.db_file,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            conn.query_row("SELECT name FROM tenants LIMIT 1", [], |r| r.get(0))
                .unwrap()
        }

        fn kept_copies(paths: &TapectlPaths) -> Vec<String> {
            fs::read_dir(&paths.home)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("tapectl-replaced-") || n.contains(".import-"))
                .collect()
        }

        /// An exclusive `flock` on `path` (created) through a file
        /// description of its own: a session's hold, as another process has it.
        fn hold(path: &Path) -> Flock<fs::File> {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
                .unwrap();
            Flock::lock(f, FlockArg::LockExclusiveNonblock).unwrap()
        }

        /// Whether `path`'s lock can be taken now (and is let go at once).
        fn free(path: &Path) -> bool {
            let f = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
                .unwrap();
            Flock::lock(f, FlockArg::LockExclusiveNonblock).is_ok()
        }

        fn import(dest: &TapectlPaths, src: &TapectlPaths) -> Result<()> {
            db_import(dest, src.db_file.to_str().unwrap(), true, false, false)
        }

        /// The refusal: names the lock and this process as its holder, says
        /// nothing changed; the live catalog is as it was and no kept copy
        /// was made.
        fn assert_refused(err: TapectlError, dest: &TapectlPaths, names: &str) {
            let text = err.to_string();
            assert!(text.contains("db import refused"), "{text}");
            assert!(text.contains(names), "names the lock: {text}");
            assert!(
                text.contains(&format!("pid {}", std::process::id())),
                "names the holder: {text}"
            );
            assert!(text.contains("Nothing was changed"), "{text}");
            assert_eq!(marker(dest), "dest-original", "the catalog is unchanged");
            assert!(kept_copies(dest).is_empty(), "{:?}", kept_copies(dest));
        }

        /// A `volume write` holds its volume's session lock for the whole
        /// session: the import is refused.
        #[test]
        fn a_held_volume_lock_refuses_and_changes_nothing() {
            let (_d, dest, volume_id) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let holder = crate::db::open(&dest.db_file).unwrap();
            let held = lock::acquire_volume(&holder, volume_id, LABEL).unwrap();
            let err = import(&dest, &src).expect_err("a live session refuses the import");
            assert_refused(err, &dest, LABEL);
            drop(held);
            drop(holder);
            import(&dest, &src).expect("the lock let go, the import runs");
            assert_eq!(marker(&dest), "source-marker");
        }

        /// A `stage create` passes the admission lock: held, the import is
        /// refused.
        #[test]
        fn a_held_admission_lock_refuses_and_changes_nothing() {
            let (_d, dest, _) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let held = hold(&lock::admission_lock_path(&dest.db_file));
            let err = import(&dest, &src).expect_err("a stage being admitted refuses it");
            assert_refused(err, &dest, "admission");
            drop(held);
            import(&dest, &src).expect("the lock let go, the import runs");
        }

        /// Every tape session holds its drive's lock: held, the import is
        /// refused.
        #[test]
        fn a_held_drive_lock_refuses_and_changes_nothing() {
            let (_d, dest, _) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let held = hold(&lock::drive_lock_path(&dest.db_file, "/dev/nst7"));
            let err = import(&dest, &src).expect_err("a tape session refuses it");
            assert_refused(err, &dest, "drive-nst7.lock");
            drop(held);
            import(&dest, &src).expect("the lock let go, the import runs");
        }

        /// A `stage create` holds its stage set's lock while it stages.
        #[test]
        fn a_held_stage_lock_refuses_and_changes_nothing() {
            let (_d, dest, _) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let held = lock::acquire(&dest.db_file, 41).unwrap();
            let err = import(&dest, &src).expect_err("a stage in progress refuses it");
            assert_refused(err, &dest, "stage set 41");
            drop(held);
            import(&dest, &src).expect("the lock let go, the import runs");
        }

        /// The control: every kind of lockfile is there and none is held;
        /// the import runs.
        #[test]
        fn lockfiles_nobody_holds_do_not_refuse() {
            let (_d, dest, volume_id) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            drop(hold(&lock::admission_lock_path(&dest.db_file)));
            drop(hold(&lock::drive_lock_path(&dest.db_file, "/dev/nst7")));
            drop(hold(&lock::volume_lock_path(&dest.db_file, volume_id)));
            drop(lock::acquire(&dest.db_file, 41).unwrap());
            import(&dest, &src).expect("no live session, no refusal");
            assert_eq!(marker(&dest), "source-marker");
            assert_eq!(kept_copies(&dest).len(), 1);
        }

        /// The locks are held across the replace: at the seam between the
        /// kept copy and the rename, a second take of each fails; once the
        /// import is done, each is free again.
        #[test]
        fn the_locks_are_held_across_the_replace() {
            let (_d, dest, volume_id) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let drive = lock::drive_lock_path(&dest.db_file, "/dev/nst7");
            drop(hold(&drive));
            drop(lock::acquire(&dest.db_file, 41).unwrap());
            let paths = [
                lock::admission_lock_path(&dest.db_file),
                drive,
                lock::volume_lock_path(&dest.db_file, volume_id),
                lock::lock_path(&dest.db_file, 41),
            ];
            let mut seen = Vec::new();
            db_import_stepping(
                &dest,
                src.db_file.to_str().unwrap(),
                true,
                false,
                false,
                &mut || {
                    seen = paths.iter().map(|p| free(p)).collect();
                    Ok(())
                },
            )
            .expect("imported");
            assert_eq!(seen, [false; 4], "held at the seam: {paths:?}");
            assert_eq!(marker(&dest), "source-marker");
            for p in &paths {
                assert!(free(p), "let go after the import: {}", p.display());
            }
        }

        /// The live catalog is read as an immutable file: the volumes it
        /// names are found, under a path with `%`, `?` and `#` too, and no
        /// `-wal` or `-shm` is made (and removed) beside a catalog a session
        /// may be opening in that moment.
        #[test]
        fn the_live_catalog_is_read_without_a_sidecar() {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("odd %3f?#home"));
            paths.ensure_dirs().unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![LABEL],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            drop(conn);
            let listing = || {
                let mut names: Vec<String> = fs::read_dir(&paths.home)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                names
            };
            let before = listing();
            assert_eq!(
                volumes_the_live_catalog_names(&paths.db_file),
                vec![(id, LABEL.to_string())]
            );
            assert_eq!(listing(), before, "nothing made beside the catalog");
            assert!(
                volumes_the_live_catalog_names(&paths.home.join("none.db")).is_empty(),
                "no catalog names no volume"
            );
        }

        /// Item 316: `db import`'s closing lines name `catalog rebuild
        /// --from-volume`, for the tapes written after the imported backup.
        #[test]
        fn the_closing_lines_name_catalog_rebuild_for_later_tapes() {
            let lines = db_import_closing_lines("old.db", Some("/h/tapectl-replaced-x.db"));
            let text = lines.join("\n");
            assert!(text.contains("database imported from old.db"), "{text}");
            assert!(text.contains("/h/tapectl-replaced-x.db"), "{text}");
            assert!(
                text.contains("tapectl catalog rebuild --from-volume --device"),
                "{text}"
            );
            assert!(text.contains("written after"), "{text}");
            let lines = db_import_closing_lines("old.db", None);
            assert!(
                lines.join("\n").contains("catalog rebuild --from-volume"),
                "{lines:?}"
            );
        }
    }

    /// Issue #40: `db backup` used to copy the entire private-key
    /// directory to `<dest>.keys` unconditionally — no flag, no warning,
    /// no way to get a keys-free backup. `--include-keys` makes that
    /// opt-in (default off). Paired with issue #41's directory-mode fix:
    /// the `.keys` destination directory itself must be 0700 (the `.key`
    /// files inside were already 0600 even before this fix, since
    /// `fs::copy` preserves `crypto::keys::save_secret_key`'s mode).
    mod db_backup_keys {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn mode_of(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        /// A fresh tapectl home with one real generated tenant keypair, so
        /// there's actual key material under `keys_dir` to (not) copy, and
        /// a real sqlite `tapectl.db` for `db_backup`'s `Connection::open`
        /// to read from.
        fn temp_home_with_a_key() -> (TempDir, TapectlPaths) {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
            paths.ensure_dirs().unwrap();
            crate::crypto::keys::generate_and_save(&paths.keys_dir, "alice", "primary").unwrap();
            drop(crate::db::open(&paths.db_file).unwrap());
            (tmp, paths)
        }

        #[test]
        fn without_include_keys_copies_the_db_but_no_keys() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let report = db_backup(&paths, dest.to_str().unwrap(), false, false, false)
                .unwrap()
                .expect("a real backup reports what it copied");

            assert!(dest.exists(), "the database copy itself must still happen");
            assert_eq!(
                report.keys_dir, None,
                "no keys directory to report without --include-keys"
            );
            // #310: the size of what was copied is the file it wrote.
            assert_eq!(report.db_bytes, fs::metadata(&dest).unwrap().len());
            assert!(report.db_bytes > 0);
            assert_eq!(report.keys_bytes, 0);
            let keys_backup = dest.with_extension("keys");
            assert!(
                !keys_backup.exists(),
                "without --include-keys, no .keys directory should be created at all"
            );
        }

        #[test]
        fn with_include_keys_copies_keys_dir_0700_and_key_files_stay_0600() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let report = db_backup(&paths, dest.to_str().unwrap(), true, false, false)
                .unwrap()
                .expect("a real backup reports what it copied");

            let keys_backup = dest.with_extension("keys");
            assert!(keys_backup.is_dir(), ".keys directory should be created");
            assert_eq!(
                report.keys_dir.as_deref(),
                Some(keys_backup.as_path()),
                "db_backup must report the directory it copied the keys to (issue #350)"
            );
            // #310: the keys' size is the sum of the files copied.
            let on_disk: u64 = fs::read_dir(&keys_backup)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum();
            assert!(on_disk > 0);
            assert_eq!(report.keys_bytes, on_disk);
            assert_eq!(report.db_bytes, fs::metadata(&dest).unwrap().len());
            assert_eq!(
                mode_of(&keys_backup),
                0o700,
                ".keys directory should be 0700"
            );

            let mut found_key_file = false;
            for entry in fs::read_dir(&keys_backup).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name().to_string_lossy().ends_with(".age.key") {
                    found_key_file = true;
                    assert_eq!(
                        mode_of(&entry.path()),
                        0o600,
                        "{:?} should be 0600",
                        entry.file_name()
                    );
                }
            }
            assert!(
                found_key_file,
                "fixture should have produced at least one .age.key file to check"
            );
        }

        /// OQ20 (ADR-0012 item 210): a backup never overwrites a file. Until
        /// 1.9.0 an existing destination was written over (and tightened to
        /// 0600, issue #459 item 4); it is refused now, by name, and left
        /// exactly as it was, dry run included.
        #[test]
        fn an_existing_backup_file_is_refused_and_left_as_it_was() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");
            fs::write(&dest, b"an older backup").unwrap();
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();

            for dry_run in [true, false] {
                let err = db_backup(&paths, dest.to_str().unwrap(), false, dry_run, false)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains(&format!("{} exists: name another file", dest.display())),
                    "dry_run={dry_run}: {err}"
                );
            }
            assert_eq!(fs::read(&dest).unwrap(), b"an older backup");
            assert_eq!(mode_of(&dest), 0o644, "not touched at all");

            // A dangling symlink is a file there too.
            let link = dest_tmp.path().join("link.db");
            std::os::unix::fs::symlink(dest_tmp.path().join("nowhere"), &link).unwrap();
            let err = db_backup(&paths, link.to_str().unwrap(), false, false, false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("exists: name another file"), "{err}");
            assert!(!dest_tmp.path().join("nowhere").exists());
        }

        /// A copy that fails removes the file it created, so running the
        /// same command again is not refused as "exists" by the leftover.
        #[test]
        fn a_failed_copy_leaves_no_file_behind() {
            let (_tmp, paths) = temp_home_with_a_key();
            fs::write(&paths.db_file, b"not a database at all, and long enough").unwrap();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let err = db_backup(&paths, dest.to_str().unwrap(), false, false, false)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("exists"), "the copy itself failed: {err}");
            assert!(!dest.exists(), "the failed copy's file was removed");
        }

        /// ...and with `--include-keys`, neither is the keys directory
        /// beside it.
        #[test]
        fn an_existing_keys_directory_is_refused_with_include_keys() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");
            fs::create_dir(dest_tmp.path().join("backup.keys")).unwrap();

            let err = db_backup(&paths, dest.to_str().unwrap(), true, false, false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("backup.keys exists"), "{err}");
            assert!(!dest.exists(), "nothing was written");
            // Without the flag the keys directory is not the backup's.
            db_backup(&paths, dest.to_str().unwrap(), false, false, false)
                .unwrap()
                .expect("a real backup");
            assert!(dest.exists());
        }

        /// OQ20: a directory gets `tapectl-YYYYmmddTHHMMSSZ.db`, the
        /// scheduled backup's name; a file path is itself.
        #[test]
        fn a_directory_gets_the_scheduled_backups_dated_name() {
            use chrono::TimeZone;
            let dir = TempDir::new().unwrap();
            let at = chrono::Utc
                .with_ymd_and_hms(2026, 11, 4, 10, 30, 5)
                .unwrap();
            assert_eq!(
                backup_file(dir.path(), at),
                dir.path().join("tapectl-20261104T103005Z.db")
            );
            let file = dir.path().join("mine.db");
            assert_eq!(backup_file(&file, at), file);

            let (_tmp, paths) = temp_home_with_a_key();
            let report = db_backup(&paths, dir.path().to_str().unwrap(), true, false, false)
                .unwrap()
                .expect("a real backup");
            let name = report
                .file
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            assert_eq!(report.file.parent(), Some(dir.path()));
            assert!(
                name.len() == "tapectl-YYYYmmddTHHMMSSZ.db".len()
                    && name.starts_with("tapectl-")
                    && name.ends_with("Z.db"),
                "{name}"
            );
            assert!(report.file.is_file());
            assert_eq!(mode_of(&report.file), 0o600);
            assert_eq!(
                report.keys_dir.as_deref(),
                Some(report.file.with_extension("keys").as_path())
            );
        }

        /// Issue #459 item 4: `db backup X` wrote X at the process umask
        /// (0644 under the usual 022), the whole catalog readable by every
        /// local user. The file is created 0600, with the private-key
        /// directory beside it 0700 (it already was: `copy_dir_all`).
        #[test]
        fn a_new_backup_file_is_0600_and_so_is_its_key_directory_0700() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("fresh.db");
            assert!(!dest.exists());

            db_backup(&paths, dest.to_str().unwrap(), true, false, false)
                .unwrap()
                .expect("a real backup");

            assert_eq!(mode_of(&dest), 0o600);
            assert_eq!(mode_of(&dest.with_extension("keys")), 0o700);
            let siblings: Vec<String> = fs::read_dir(dest_tmp.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                !siblings.iter().any(|n| n.ends_with("-journal")),
                "no journal sidecar is left behind: {siblings:?}"
            );
        }

        /// A dry run copies nothing, so it has no size to report.
        #[test]
        fn a_dry_run_reports_no_copy() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");
            let report = db_backup(&paths, dest.to_str().unwrap(), true, true, false).unwrap();
            assert!(report.is_none());
            assert!(!dest.exists());
        }

        #[test]
        fn with_include_keys_but_no_keys_dir_present_does_not_error() {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
            paths.ensure_dirs().unwrap();
            drop(crate::db::open(&paths.db_file).unwrap());
            // keys_dir legitimately doesn't exist — e.g. an operator tenant
            // with keys generated some other way, or a very fresh home.
            fs::remove_dir_all(&paths.keys_dir).unwrap();

            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let report = db_backup(&paths, dest.to_str().unwrap(), true, false, false)
                .expect("a missing keys_dir must not turn --include-keys into an error")
                .expect("a real backup reports what it copied");

            assert!(dest.exists());
            assert_eq!(
                report.keys_dir, None,
                "nothing was copied, so no directory to name"
            );
            assert_eq!(report.keys_bytes, 0);
            assert!(!dest.with_extension("keys").exists());
        }
    }

    // ── issue #55: snapshot delete — transactional cascade + no orphaned files ──

    /// Fixture: unit + snapshot v1 with a `staged` stage_set whose slice
    /// rows point at real files on disk, plus a `files` row, so a
    /// delete has something to cascade through.
    fn setup_deletable_snapshot(dir: &Path) -> (Connection, i64, Vec<std::path::PathBuf>) {
        // Full ordered migration chain (issue #44) — was a hand-applied
        // 001-only snapshot.
        let conn = crate::db::open_memory().unwrap();

        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();

        let (snap_id, slice_files) = add_unit_snapshot(&conn, tid, "unit1", dir);
        (conn, snap_id, slice_files)
    }

    /// Registers one unit + snapshot + staged stage_set (two slices) +
    /// a `files` row under an existing connection/tenant. Factored out of
    /// `setup_deletable_snapshot` (issue #176) so a multi-unit fixture —
    /// two units sharing one connection and one write session — can be
    /// built without two separate in-memory databases.
    fn add_unit_snapshot(
        conn: &Connection,
        tenant_id: i64,
        unit_name: &str,
        dir: &Path,
    ) -> (i64, Vec<std::path::PathBuf>) {
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
            params![format!("u-{unit_name}"), unit_name, tenant_id],
        )
        .unwrap();
        let uid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'created', '/src')",
            params![uid],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, slice_size, compression, encrypted, status)
             VALUES (?1, 1024, 'none', 1, 'staged')",
            params![snap_id],
        )
        .unwrap();
        let ss_id = conn.last_insert_rowid();

        let mut slice_files = Vec::new();
        for n in 1..=2i64 {
            let f = dir.join(format!("{unit_name}-slice{n}.tar.age"));
            fs::write(&f, b"ciphertext").unwrap();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           encrypted_bytes, sha256_plain, sha256_encrypted,
                                           staging_path)
                 VALUES (?1, ?2, 10, 10, 'aa', 'bb', ?3)",
                params![ss_id, n, f.to_string_lossy().to_string()],
            )
            .unwrap();
            slice_files.push(f);
        }

        insert_file(
            conn,
            snap_id,
            &format!("/src/{unit_name}.txt"),
            3,
            &"cc".repeat(32),
        );

        (snap_id, slice_files)
    }

    /// Registers a `volumes` row and returns its id — the minimal shape
    /// `insert_write` needs to attach a `writes` row (issue #176).
    fn insert_volume(conn: &Connection, label: &str) -> i64 {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES (?1, 'lto', 'drive0', 1000000, 'active')",
            params![label],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// Adds one `writes` row (at `status`, optionally with a `session_dir`)
    /// plus one `write_positions` row for `snap_id`'s first stage slice —
    /// the exact shape issue #176's pre-fix cascade could not delete:
    /// `write_positions` references `stage_slices` and `writes`, and
    /// `writes` references `stage_sets`/`snapshots`/`volumes`, none of
    /// which the old six-statement cascade touched. Returns
    /// `(write_id, write_position_id)`.
    fn insert_write(
        conn: &Connection,
        snap_id: i64,
        volume_id: i64,
        status: &str,
        session_dir: Option<&str>,
    ) -> (i64, i64) {
        let stage_set_id: i64 = conn
            .query_row(
                "SELECT id FROM stage_sets WHERE snapshot_id = ?1",
                params![snap_id],
                |row| row.get(0),
            )
            .unwrap();
        let slice_id: i64 = conn
            .query_row(
                "SELECT id FROM stage_slices WHERE stage_set_id = ?1
                 ORDER BY slice_number LIMIT 1",
                params![stage_set_id],
                |row| row.get(0),
            )
            .unwrap();

        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, session_dir)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![stage_set_id, snap_id, volume_id, status, session_dir],
        )
        .unwrap();
        let write_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position)
             VALUES (?1, ?2, '1')",
            params![write_id, slice_id],
        )
        .unwrap();
        let wp_id = conn.last_insert_rowid();

        (write_id, wp_id)
    }

    /// The encrypted `.age` files must not be orphaned. `stage_slices` rows
    /// are the ONLY handle `staging::clean_staging` has on them (it finds
    /// files exclusively by joining that table), so deleting the rows
    /// without unlinking the files strands them forever with no cleanup
    /// path able to see them. Reachable via `--force`, the only way to
    /// delete a snapshot that still has `staged` sets.
    #[test]
    fn delete_removes_the_staged_slice_files_it_drops_the_rows_for() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, _snap_id, slice_files) = setup_deletable_snapshot(tmp.path());

        for f in &slice_files {
            assert!(f.exists(), "fixture slice should exist before delete");
        }

        snapshot_delete(&conn, "unit1", 1, true, false).unwrap();

        for f in &slice_files {
            assert!(
                !f.exists(),
                "staged slice file {} must be removed — its stage_slices row is gone, \
                 so nothing could ever find it again (issue #55)",
                f.display()
            );
        }
    }

    /// A-5 (#613), a sibling of #540: a write that reaches the tape between
    /// what `snapshot delete` checked (no write on tape, no session holding
    /// the slices) and its delete never has its snapshot deleted under it:
    /// either the write waits for the delete, or the delete sees the write
    /// and refuses. On the parent the checks ran outside the delete's
    /// transaction, and the cascade deleted a snapshot with a completed
    /// write, the write's own row with it.
    #[test]
    fn a_write_completed_in_the_delete_window_never_loses_its_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = crate::db::open(&db_file).unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        let (snap_id, _files) = add_unit_snapshot(&conn, tid, "unit1", tmp.path());
        let volume_id = insert_volume(&conn, "VOL-SEALS");

        let other = Connection::open(&db_file).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let landed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = landed.clone();
        BEFORE_THE_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                // Busy is the write waiting for the delete: that is fine.
                let wrote = other.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT id, snapshot_id, ?2, 'completed' FROM stage_sets
                      WHERE snapshot_id = ?1",
                    params![snap_id, volume_id],
                );
                seen.set(matches!(wrote, Ok(1)));
            }));
        });
        let run = snapshot_delete(&conn, "unit1", 1, true, false);
        BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());

        let snapshot_there: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM snapshots WHERE id = ?1)",
                params![snap_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !landed.get() || (snapshot_there && run.is_err()),
            "a completed write landed on v1 and the delete took it (delete: {run:?})"
        );
    }

    /// #478: a `range` write holds a run of the version's slices on its
    /// tape, maybe the only copy of them while its span is in progress, so
    /// `snapshot delete` refuses it as it refuses a completed write, and
    /// `--dry-run` refuses the same way. Positive control: the same snapshot
    /// with the write `cut` (nothing of it on the tape) deletes.
    #[test]
    fn delete_is_refused_with_a_range_write_and_its_dry_run_agrees() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, snap_id, _slice_files) = setup_deletable_snapshot(tmp.path());
        let volume_id = insert_volume(&conn, "VOL-RANGE");
        let (write_id, _) = insert_write(&conn, snap_id, volume_id, "planned", None);
        conn.execute(
            "UPDATE writes SET status = 'range' WHERE id = ?1",
            params![write_id],
        )
        .unwrap();

        let err = snapshot_delete(&conn, "unit1", 1, true, false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("v1 has 1 range write:"), "{msg}");
        assert!(msg.contains("cannot delete"), "{msg}");

        let paths = crate::config::TapectlPaths::new(tmp.path().to_path_buf());
        let dry = crate::cli::snapshot::run(
            &conn,
            &paths,
            &crate::config::Config::default(),
            &crate::cli::snapshot::SnapshotCommands::Delete {
                name: "unit1".into(),
                version: 1,
                force: true,
            },
            false,
            true,
            false,
        )
        .unwrap_err();
        assert_eq!(
            dry.to_string(),
            msg,
            "the dry run refuses as the delete does"
        );

        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM snapshots WHERE id = ?1",
                params![snap_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1);

        conn.execute(
            "DELETE FROM write_positions WHERE write_id = ?1",
            params![write_id],
        )
        .unwrap();
        conn.execute("DELETE FROM writes WHERE id = ?1", params![write_id])
            .unwrap();
        snapshot_delete(&conn, "unit1", 1, true, false).unwrap();
    }

    /// The cascade must be all-or-nothing. Driven by a trigger that rejects
    /// the final `DELETE FROM snapshots`, i.e. a failure at the LAST
    /// statement — the case that, untransacted, left every dependent row
    /// deleted while the snapshot itself survived, referencing nothing.
    /// Extended by issue #176 to also carry a `writes`/`write_positions`
    /// row through the rollback, now that the cascade's new head deletes
    /// them too.
    #[test]
    fn a_failure_late_in_the_cascade_rolls_back_the_whole_delete() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, snap_id, slice_files) = setup_deletable_snapshot(tmp.path());
        let volume_id = insert_volume(&conn, "VOL-ROLLBACK");
        insert_write(&conn, snap_id, volume_id, "planned", None);

        conn.execute_batch(
            "CREATE TRIGGER reject_snapshot_delete
             BEFORE DELETE ON snapshots
             BEGIN SELECT RAISE(ABORT, 'reject for test'); END;",
        )
        .unwrap();

        let err = snapshot_delete(&conn, "unit1", 1, true, false).unwrap_err();
        assert!(
            err.to_string().contains("reject for test"),
            "expected the trigger's abort, got: {err}"
        );

        // Every dependent row must survive: without a transaction the
        // earlier DELETEs would have committed individually.
        for (table, sql) in [
            ("stage_slices", "SELECT COUNT(*) FROM stage_slices"),
            ("stage_sets", "SELECT COUNT(*) FROM stage_sets"),
            ("file_versions", "SELECT COUNT(*) FROM file_versions"),
            ("writes", "SELECT COUNT(*) FROM writes"),
            ("write_positions", "SELECT COUNT(*) FROM write_positions"),
        ] {
            let n: i64 = conn.query_row(sql, [], |row| row.get(0)).unwrap();
            assert!(
                n > 0,
                "{table} rows must be rolled back with the failed delete, found {n}"
            );
        }
        let snaps: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM snapshots WHERE id = ?1",
                params![snap_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(snaps, 1, "the snapshot itself must survive");

        // And the files must still be on disk — a rolled-back delete that
        // had already unlinked them would leave a live snapshot pointing at
        // nothing, which is worse than not deleting at all.
        for f in &slice_files {
            assert!(
                f.exists(),
                "slice file {} must survive a rolled-back delete",
                f.display()
            );
        }
    }

    /// Issue #176: `snapshot_delete`'s only write-related guard checked
    /// `status = 'completed'`; every other reachable `writes` status —
    /// `planned` (right after `volume write` plans, before a byte is
    /// written), `in_progress`, `failed`, `aborted` (a failed confirm) and
    /// `interrupted` (a crash mid-write, per `recover_orphaned_sessions`)
    /// — passed the guard straight into a cascade that never touched
    /// `writes`/`write_positions`, tripping their FKs on the very first
    /// `DELETE FROM stage_slices`.
    ///
    /// Negative control (pre-fix HEAD): `snapshot_delete` returns
    /// `Err("FOREIGN KEY constraint failed")` for every one of these five
    /// statuses.
    ///
    /// Issue #540 took `interrupted` out of the list: a write `volume
    /// resume` can still take up now refuses the delete
    /// (`delete_is_refused_while_a_write_is_interrupted_and_abort_is_the_way`).
    /// The other four, with no session running and no seal recorded, still
    /// delete.
    #[test]
    fn delete_succeeds_with_a_non_completed_write_row() {
        for status in ["planned", "in_progress", "failed", "aborted"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let (conn, snap_id, _slices) = setup_deletable_snapshot(tmp.path());
            let volume_id = insert_volume(&conn, &format!("VOL-{status}"));
            insert_write(&conn, snap_id, volume_id, status, None);

            snapshot_delete(&conn, "unit1", 1, true, false)
                .unwrap_or_else(|e| panic!("status '{status}' must not block delete: {e}"));

            let writes: i64 = conn
                .query_row("SELECT COUNT(*) FROM writes", [], |row| row.get(0))
                .unwrap();
            assert_eq!(writes, 0, "writes rows must be gone for status '{status}'");
            let wps: i64 = conn
                .query_row("SELECT COUNT(*) FROM write_positions", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                wps, 0,
                "write_positions rows must be gone for status '{status}'"
            );
            let fk_violations: i64 = conn
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                fk_violations, 0,
                "no dangling FK rows may remain for status '{status}'"
            );
        }
    }

    /// Issue #176: a failed confirm (`SealedPending::confirm` erroring)
    /// leaves `writes.status = 'aborted'` AND writes
    /// `verification_results` rows keyed to that write's
    /// `write_positions` — a third FK layer the audit's two-DELETE fix
    /// missed. `verification_sessions` is evidence about the *volume*
    /// (a later `volume verify` reuses it across many snapshots' writes),
    /// so it must survive; only its per-mismatch `verification_results`
    /// children belonging to THIS snapshot are deleted.
    #[test]
    fn delete_succeeds_after_a_failed_confirm() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, snap_id, _slices) = setup_deletable_snapshot(tmp.path());
        let volume_id = insert_volume(&conn, "VOL-FAIL");
        let (_write_id, wp_id) = insert_write(&conn, snap_id, volume_id, "aborted", None);
        let stage_slice_id: i64 = conn
            .query_row(
                "SELECT stage_slice_id FROM write_positions WHERE id = ?1",
                params![wp_id],
                |row| row.get(0),
            )
            .unwrap();

        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'failed')",
            params![volume_id],
        )
        .unwrap();
        let session_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO verification_results
             (session_id, write_position_id, stage_slice_id, result)
             VALUES (?1, ?2, ?3, 'failed_checksum')",
            params![session_id, wp_id, stage_slice_id],
        )
        .unwrap();

        snapshot_delete(&conn, "unit1", 1, true, false).unwrap();

        let vr: i64 = conn
            .query_row("SELECT COUNT(*) FROM verification_results", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            vr, 0,
            "verification_results rows belonging to the deleted snapshot must be gone"
        );

        let vs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM verification_sessions WHERE id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            vs, 1,
            "verification_sessions is evidence about the VOLUME, not this \
             snapshot -- it must survive"
        );

        let fk_violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(fk_violations, 0, "no dangling FK rows may remain");
    }

    /// Issue #176 step 3: a `writes.session_dir` still referenced by
    /// another snapshot's `writes` row — `collection run`'s normal
    /// multi-unit-per-session shape — must survive this delete, exactly as
    /// #55 already guarantees for `stage_slices.staging_path`. Only once
    /// the LAST referencing row is gone does the directory get removed.
    #[test]
    fn delete_leaves_a_sibling_snapshots_session_intact() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();

        let (snap1_id, _slices1) = add_unit_snapshot(&conn, tid, "unit1", tmp.path());
        let (snap2_id, slices2) = add_unit_snapshot(&conn, tid, "unit2", tmp.path());

        let session_dir = tmp.path().join("sessions").join("shared-session");
        fs::create_dir_all(&session_dir).unwrap();
        let session_dir_str = session_dir.to_string_lossy().to_string();

        // `aborted` rows, of a session that can never be re-confirmed (no
        // seal recorded): an `interrupted` one refuses the delete (#540).
        let volume_id = insert_volume(&conn, "VOL-SHARED");
        insert_write(
            &conn,
            snap1_id,
            volume_id,
            "aborted",
            Some(&session_dir_str),
        );
        insert_write(
            &conn,
            snap2_id,
            volume_id,
            "aborted",
            Some(&session_dir_str),
        );

        // Delete unit1's snapshot: unit2's sibling row and the shared
        // directory must both survive.
        snapshot_delete(&conn, "unit1", 1, true, false).unwrap();

        assert!(
            session_dir.exists(),
            "session dir still referenced by unit2's writes row must survive"
        );
        let snap2_writes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM writes WHERE snapshot_id = ?1",
                params![snap2_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            snap2_writes, 1,
            "sibling snapshot's writes row must survive"
        );
        let snap2_write_positions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions wp
                 JOIN writes w ON w.id = wp.write_id
                 WHERE w.snapshot_id = ?1",
                params![snap2_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            snap2_write_positions, 1,
            "sibling snapshot's write_positions row must survive"
        );
        for f in &slices2 {
            assert!(f.exists(), "sibling's staged slice files must survive");
        }

        // Delete unit2's snapshot too: nothing references the directory
        // any more, so it goes.
        snapshot_delete(&conn, "unit2", 1, true, false).unwrap();
        assert!(
            !session_dir.exists(),
            "session dir must be removed once no writes row references it"
        );
    }

    /// `snapshot delete --dry-run`'s verdict, for comparing with the delete's.
    fn delete_dry_run(conn: &Connection, dir: &Path) -> Result<()> {
        crate::cli::snapshot::run(
            conn,
            &crate::config::TapectlPaths::new(dir.to_path_buf()),
            &crate::config::Config::default(),
            &crate::cli::snapshot::SnapshotCommands::Delete {
                name: "unit1".into(),
                version: 1,
                force: true,
            },
            false,
            true,
            false,
        )
    }

    fn snapshot_rows(conn: &Connection, snap_id: i64) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM snapshots WHERE id = ?1",
            params![snap_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Issue #540: `snapshot delete --force` refuses while an `interrupted`
    /// write holds the version's staged slices (`volume resume` continues it
    /// from them), its dry run alike, and deletes nothing. The remedy it
    /// names works: after `volume abort`, the delete goes through. On the
    /// parent the delete went through and only warned.
    #[test]
    fn delete_is_refused_while_a_write_is_interrupted_and_abort_is_the_way() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, snap_id, slices) = setup_deletable_snapshot(tmp.path());
        let volume_id = insert_volume(&conn, "VOL-INT");
        conn.execute(
            "UPDATE volumes SET status = 'initialized' WHERE id = ?1",
            params![volume_id],
        )
        .unwrap();
        insert_write(&conn, snap_id, volume_id, "interrupted", None);

        let msg = snapshot_delete(&conn, "unit1", 1, true, false)
            .expect_err("a resumable write's slices must not be deleted")
            .to_string();
        assert!(
            msg.contains("interrupted write on volume \"VOL-INT\"")
                && msg.contains("cannot delete"),
            "{msg}"
        );
        crate::cli::operations::remedy_commands::assert_names_parsing_commands(
            &msg,
            &[],
            &[
                "tapectl volume resume VOL-INT",
                "tapectl volume abort VOL-INT",
            ],
        );
        let dry = delete_dry_run(&conn, tmp.path()).unwrap_err().to_string();
        assert_eq!(dry, msg, "the dry run refuses as the delete does");
        assert_eq!(snapshot_rows(&conn, snap_id), 1);
        assert!(slices.iter().all(|f| f.exists()));

        crate::volume::write::volume_abort(&conn, "VOL-INT", true).unwrap();
        snapshot_delete(&conn, "unit1", 1, true, false)
            .expect("once the write is given up, the delete goes through");
        assert_eq!(snapshot_rows(&conn, snap_id), 0);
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

        volume_retire(&conn, &Config::default(), "VOL-SEALED", true, false, false).unwrap();
        snapshot_delete(&conn, "unit1", 1, true, false)
            .expect("once that tape is given up, the delete goes through");
        assert_eq!(snapshot_rows(&conn, snap_id), 0);
    }

    /// Issue #540: a write session running now (its volume's lock held)
    /// keeps the snapshot it is writing, as it keeps `stage clean --force`
    /// off its slices (#376); released, the same delete goes through.
    #[test]
    fn delete_is_refused_while_a_session_is_writing_the_version() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = crate::db::open(&db_file).unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        let (snap_id, slices) = add_unit_snapshot(&conn, tid, "unit1", tmp.path());
        let volume_id = insert_volume(&conn, "VOL-LIVE");
        insert_write(&conn, snap_id, volume_id, "planned", None);
        let holder_conn = Connection::open(&db_file).unwrap();
        let holder =
            crate::staging::lock::acquire_volume(&holder_conn, volume_id, "VOL-LIVE").unwrap();

        let msg = snapshot_delete(&conn, "unit1", 1, true, false)
            .expect_err("a live session's slices must not be deleted")
            .to_string();
        assert!(
            msg.contains("volume \"VOL-LIVE\"")
                && msg.contains("right now")
                && msg.contains("cannot delete"),
            "{msg}"
        );
        let dry = delete_dry_run(&conn, tmp.path()).unwrap_err().to_string();
        assert_eq!(dry, msg);
        assert!(slices.iter().all(|f| f.exists()));

        drop(holder);
        snapshot_delete(&conn, "unit1", 1, true, false)
            .expect("with no session running, a planned row holds nothing");
        assert_eq!(snapshot_rows(&conn, snap_id), 0);
    }

    /// Issue #176 step 2: a `completed` row still refuses exactly as before
    /// the fix. (Since #540 a write session holding the staged slices
    /// refuses too: the tests above.)
    #[test]
    fn delete_still_refuses_a_completed_write() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (conn, snap_id, _slices) = setup_deletable_snapshot(tmp.path());
        let volume_id = insert_volume(&conn, "VOL-DONE");
        insert_write(&conn, snap_id, volume_id, "completed", None);

        let err = snapshot_delete(&conn, "unit1", 1, true, false).unwrap_err();
        assert!(
            err.to_string().contains("completed write"),
            "expected the existing completed-write refusal, got: {err}"
        );
        assert!(
            err.to_string().contains("cannot delete"),
            "expected the existing completed-write refusal, got: {err}"
        );
    }

    /// Issue #177: the pre-fix `db_fsck` hand-rolled exactly two orphan
    /// scans (`writes.volume_id`, `stage_slices.stage_set_id`) out of 35
    /// FK edges the schema declares, so a database with orphans anywhere
    /// else reported clean. This fixture orphans four OTHER edges the old
    /// scans never looked at.
    ///
    /// Negative control (pre-fix HEAD): `db_fsck(&conn, false).unwrap()`
    /// returns `issues.is_empty() == true` for this exact fixture.
    #[test]
    fn fsck_reports_orphans_on_edges_the_old_scans_ignored() {
        let conn = crate::db::open_memory().unwrap();

        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();

        // A valid cartridge and location so only the ONE targeted column
        // on each orphan row dangles -- never two edges confused as one.
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
             VALUES ('BC-ORPHAN', 'LTO-6', 2500000000000)",
            [],
        )
        .unwrap();
        let cart_id = conn.last_insert_rowid();

        conn.execute("INSERT INTO locations (name) VALUES ('loc-orphan')", [])
            .unwrap();
        let loc_id = conn.last_insert_rowid();

        // snapshots.unit_id -> units: dangling.
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, source_path)
             VALUES (99999, 1, '/nonexistent')",
            [],
        )
        .unwrap();

        // file_versions.snapshot_id -> snapshots: dangling, on a WITHOUT
        // ROWID table, whose violations `pragma_foreign_key_check` reports
        // with a NULL rowid (migration 030). (This edge was files ->
        // snapshots until 030, and manifest_entries -> manifests until 027
        // dropped both tables, issue #372.)
        conn.execute(
            "INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes)
             VALUES (99999, 99999, 1, 1)",
            [],
        )
        .unwrap();

        // cartridge_volumes.volume_id -> volumes: dangling.
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, 99999)",
            [cart_id],
        )
        .unwrap();

        // volume_deposits.volume_id -> volumes: dangling.
        conn.execute(
            "INSERT INTO volume_deposits (volume_id, location_id) VALUES (99999, ?1)",
            [loc_id],
        )
        .unwrap();

        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck(&conn, false, false).unwrap();
        assert!(report.integrity_ok);
        assert_eq!(report.repaired, 0, "a dry run must delete nothing");

        let has_edge = |child: &str, parent: &str| {
            report
                .issues
                .iter()
                .any(|i| i.contains(child) && i.contains(parent))
        };
        assert!(
            has_edge("snapshots", "units"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            has_edge("file_versions", "snapshots"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            has_edge("file_versions", "paths"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.contains("file_versions") && i.contains("(by snapshot_id)")),
            "a WITHOUT ROWID table's orphan is named by its key: {:?}",
            report.issues
        );

        // And `--repair` removes it, by its key.
        let repaired = db_fsck(&conn, true, false).unwrap();
        assert_eq!(repaired.repaired, 4, "the four orphans: {repaired:?}");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "the orphaned file_versions row is deleted");
        assert!(
            db_fsck(&conn, false, false).unwrap().issues.is_empty(),
            "clean after the repair"
        );
        assert!(
            has_edge("cartridge_volumes", "volumes"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            has_edge("volume_deposits", "volumes"),
            "issues: {:?}",
            report.issues
        );
    }

    /// Issue #177: `--repair`'s naive DELETEs failed with a bare
    /// `FOREIGN KEY constraint failed` whenever an orphan row had children
    /// of its own -- exactly the shape a real corrupt catalog has, and the
    /// only shape `--repair` exists to fix. This fixture builds a `writes`
    /// row orphaned on `volumes` with a `write_positions` child and a
    /// `verification_results` grandchild (via that child), plus a
    /// `stage_slices` row orphaned on `stage_sets` referenced by a second
    /// `write_positions` row.
    ///
    /// Negative control (pre-fix HEAD): `db_fsck(&conn, true)` returns
    /// `Err` whose text contains `FOREIGN KEY constraint failed`, and every
    /// orphan row is left in place.
    #[test]
    fn fsck_repair_deletes_children_before_parents() {
        let conn = crate::db::open_memory().unwrap();

        conn.execute(
            "INSERT INTO tenants (name, is_operator) VALUES ('t1', 0)",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id) VALUES ('u-1', 'unit1', ?1)",
            [tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, source_path) VALUES (?1, 1, '/src')",
            [unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, slice_size) VALUES (?1, 1048576)",
            [snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, 0, 1, 1, 'aa', 'bb')",
            [stage_set_id],
        )
        .unwrap();
        let slice_valid_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('vol1', 'lto', 'drive0', 1000000, 'sealed')",
            [],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'passed')",
            [volume_id],
        )
        .unwrap();
        let session_id = conn.last_insert_rowid();

        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();

        // An orphan stage_slices row -- its OWN stage_set_id dangles.
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (88888, 0, 1, 1, 'cc', 'dd')",
            [],
        )
        .unwrap();
        let slice_orphan_id = conn.last_insert_rowid();

        // An orphan writes row -- its OWN volume_id dangles.
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, 99999, 'completed')",
            params![stage_set_id, snap_id],
        )
        .unwrap();
        let write_orphan_id = conn.last_insert_rowid();

        // write_positions child of the orphan write, pointing at the VALID
        // slice -- it only dangles once its parent write is deleted.
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position)
             VALUES (?1, ?2, '1')",
            params![write_orphan_id, slice_valid_id],
        )
        .unwrap();
        let wp_child_id = conn.last_insert_rowid();

        // A second write_positions row referencing the orphan slice
        // directly -- it only dangles once the orphan slice is deleted.
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position)
             VALUES (?1, ?2, '2')",
            params![write_orphan_id, slice_orphan_id],
        )
        .unwrap();
        let wp_slice_ref_id = conn.last_insert_rowid();

        // verification_results grandchild of the orphan write, via
        // wp_child -- only dangles once wp_child is deleted.
        conn.execute(
            "INSERT INTO verification_results (session_id, write_position_id, stage_slice_id, result)
             VALUES (?1, ?2, ?3, 'passed')",
            params![session_id, wp_child_id, slice_valid_id],
        )
        .unwrap();
        let vr_id = conn.last_insert_rowid();

        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck(&conn, true, false).unwrap();
        assert!(report.integrity_ok);
        assert_eq!(
            report.repaired, 5,
            "must delete write_orphan, slice_orphan, both write_positions \
             rows, and the verification_results row -- report: {report:?}"
        );

        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            remaining, 0,
            "the FK graph must be fully closed after repair"
        );

        for (table, id) in [
            ("writes", write_orphan_id),
            ("stage_slices", slice_orphan_id),
            ("write_positions", wp_child_id),
            ("write_positions", wp_slice_ref_id),
            ("verification_results", vr_id),
        ] {
            let left: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE rowid = {id}"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(left, 0, "{table} rowid {id} should have been deleted");
        }

        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "a repair must leave exactly one audit event");
    }

    /// Issue #104: insert orphans into BOTH tables `db_fsck` repairs, then
    /// repair. Three properties at once: `repaired` is a row count (3, not
    /// the old category count of 2), both tables are actually emptied by
    /// the one transaction, and exactly one `events` row records it.
    ///
    /// This is the test that fails against pre-#104 code: it asserted
    /// `repaired == 2` there, and found no event at all.
    ///
    /// Issue #177 strengthens this test's `issues` expectation (2 -> 4):
    /// `pragma_foreign_key_check` reports one line per (child, parent,
    /// constraint) group, and these two `writes` rows dangle on THREE
    /// parents (volumes, stage_sets, snapshots) while the `stage_slices`
    /// row dangles on one (stage_sets) -- four groups, not the old two
    /// hand-kept categories. `repaired == 3` and the single-event
    /// assertion are unchanged.
    #[test]
    fn fsck_repair_is_transactional_row_counted_and_audited() {
        let conn = crate::db::open_memory().unwrap();

        // Two writes and one stage slice, all pointing at ids that do not
        // exist. Deliberately asymmetric so a category count (2) and a row
        // count (3) cannot be confused for each other.
        //
        // `db::open*` sets `PRAGMA foreign_keys = ON`, so orphans of this
        // shape cannot be *created* through tapectl today — they arrive
        // from an older database, a hand-edited one, or a partial restore,
        // which is exactly the population `fsck` exists to serve. The
        // pragma is dropped only to build the fixture, then restored so
        // the repair itself runs under production FK semantics.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for set_id in [9001, 9002] {
            conn.execute(
                "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
                 VALUES (9999, ?1, 9999, 'completed')",
                params![set_id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted,
                                       staging_path)
             VALUES (9999, 0, 1, 1, 'aa', 'bb', '/nonexistent/orphan.age')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        // Without --repair: reported, not touched.
        let dry = db_fsck(&conn, false, false).unwrap();
        assert!(dry.integrity_ok, "in-memory db must pass integrity_check");
        assert_eq!(dry.issues.len(), 4, "issues: {:?}", dry.issues);
        assert_eq!(dry.repaired, 0, "a dry run must delete nothing");

        let report = db_fsck(&conn, true, false).unwrap();
        assert!(report.integrity_ok);
        assert_eq!(
            report.repaired, 3,
            "`repaired` counts deleted rows (2 writes + 1 slice), not the \
             two categories they fall into"
        );

        for table in ["writes", "stage_slices"] {
            let left: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(left, 0, "{table} still holds orphans after repair");
        }

        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "a repair must leave exactly one audit event");

        // A repair that finds nothing must not log an event.
        let noop = db_fsck(&conn, true, false).unwrap();
        assert_eq!(noop.repaired, 0);
        let events_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events_after, 1, "a no-op repair must not log an event");
    }

    /// The clean-database predicate, pinned on its own. A healthy SQLite
    /// database returns exactly one `integrity_check` row reading `ok` —
    /// never zero rows — so `integrity_ok` must not be derived from
    /// emptiness. The genuinely-corrupt multi-row path is NOT covered here:
    /// it needs a real damaged file, which the ungated suite cannot
    /// synthesize portably.
    #[test]
    fn fsck_integrity_ok_on_a_clean_database() {
        let conn = crate::db::open_memory().unwrap();
        let report = db_fsck(&conn, false, false).unwrap();
        assert!(report.integrity_ok);
        assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
    }

    /// A catalog at `db_file` that opens but fails SQLite's integrity check,
    /// holding one orphan `units` row (its tenant is gone): two indexes are
    /// given each other's b-tree. Returned on a plain connection, as
    /// `db::open_for_repair` gives `db fsck --repair` one.
    fn damaged_catalog_with_an_orphan(db_file: &Path) -> (Connection, i64) {
        {
            let conn = crate::db::open(db_file).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-orphan', 'orphan-unit', 99999, 'mtime_size', 1, 'active')",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE zz_a (x); CREATE INDEX zz_ai ON zz_a (x);
                 INSERT INTO zz_a VALUES (1), (2), (3);
                 CREATE TABLE zz_b (y); CREATE INDEX zz_bi ON zz_b (y);
                 INSERT INTO zz_b VALUES ('p'), ('q');",
            )
            .unwrap();
            let root = |name: &str| -> i64 {
                conn.query_row(
                    "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .unwrap()
            };
            let (a, b) = (root("zz_ai"), root("zz_bi"));
            conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
            conn.execute(
                "UPDATE sqlite_master SET rootpage = ?1 WHERE name = 'zz_ai'",
                [b],
            )
            .unwrap();
            conn.execute(
                "UPDATE sqlite_master SET rootpage = ?1 WHERE name = 'zz_bi'",
                [a],
            )
            .unwrap();
            conn.execute_batch("PRAGMA writable_schema = OFF").unwrap();
        }
        let conn = Connection::open(db_file).unwrap();
        let orphan: i64 = conn
            .query_row("SELECT id FROM units WHERE name = 'orphan-unit'", [], |r| {
                r.get(0)
            })
            .unwrap();
        (conn, orphan)
    }

    /// Issue #530 (ADR-0012 item 249): `db fsck --repair` refuses on a
    /// catalog that fails SQLite's integrity check, its dry run too, and
    /// deletes nothing: the orphan it reports is still there, and no repair
    /// event is written. A plain `db fsck` still reports both findings. On
    /// the parent the repair ran and deleted the orphan.
    #[test]
    fn fsck_repair_refuses_on_a_failed_integrity_check() {
        let tmp = TempDir::new().unwrap();
        let (conn, orphan) = damaged_catalog_with_an_orphan(&tmp.path().join("tapectl.db"));

        let report = db_fsck(&conn, false, false).unwrap();
        assert!(
            !report.integrity_ok,
            "the fixture must fail the integrity check"
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.starts_with("foreign_key_check: 1 row in units")),
            "{:?}",
            report.issues
        );

        for dry_run in [false, true] {
            let err = db_fsck(&conn, true, dry_run).expect_err("a repair must be refused");
            let msg = err.to_string();
            assert!(
                msg.contains("db fsck --repair refuses")
                    && msg.contains("fails SQLite's integrity check")
                    && msg.contains("Nothing was deleted")
                    && msg.contains("foreign_key_check: 1 row in units"),
                "dry_run={dry_run}: {msg}"
            );
            crate::cli::operations::remedy_commands::assert_names_parsing_commands(
                &msg,
                &[("<backup>", "/b/t.db")],
                &["tapectl db import /b/t.db", "tapectl db fsck"],
            );
        }
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM units WHERE id = ?1",
                params![orphan],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "a refused repair deletes nothing");
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 0);
    }

    /// Issue #530: what a repair deleted can be identified afterwards. The
    /// report and the `db_fsck_repair` event name each row (the parent's
    /// event held per-table counts only), a WITHOUT ROWID table's by its
    /// key.
    #[test]
    fn fsck_repair_names_each_row_it_deleted() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for set_id in [9001, 9002] {
            conn.execute(
                "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
                 VALUES (9999, ?1, 9999, 'completed')",
                params![set_id],
            )
            .unwrap();
        }
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM writes ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck(&conn, true, false).unwrap();
        let mut deleted = report.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            ids.iter()
                .map(|id| format!("writes rowid {id}"))
                .collect::<Vec<_>>()
        );
        let detail: String = conn
            .query_row(
                "SELECT details FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for id in &ids {
            assert!(
                detail.contains(&format!("writes rowid {id}")),
                "the event names each deleted row: {detail}"
            );
        }
    }

    // ── #606 R-1 ──
    /// #606 R-1: v1 written and at the floor; the source edited, and v2
    /// snapshotted and staged but not written. The source equals v2, so the
    /// scan saw nothing dirty, and the copy count looks only at `current`
    /// versions, which v2 is not: the unit was marked tape-only with no
    /// fact and no question while the content on disk was on no tape. Now
    /// the newest version on no tape is a fact, asked about (Tier 2, as
    /// #529's `created` case is).
    mod r1_newest_version_on_no_tape {
        use super::*;

        #[test]
        fn a_staged_newest_version_is_a_fact_asked_about() {
            let h = written_unit("mto-r1");
            let config = config_one_copy_meets(&h);
            std::fs::write(
                h.source("mto-r1").join("f.txt"),
                b"edited since v1, and a different size",
            )
            .unwrap();
            h.stage("mto-r1");
            let status: String = h
                .conn
                .query_row("SELECT status FROM snapshots WHERE version = 2", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(status, "staged");

            let msg = unit_mark_tape_only(&h.conn, &config, "mto-r1", false, false)
                .expect_err("v2 is on no tape")
                .to_string();
            assert!(
                msg.contains("newest version v2 is staged and not yet written"),
                "{msg}"
            );
            assert!(msg.contains("(`--force` or `--yes`"), "Tier 2: {msg}");
            assert_eq!(status_of_unit(&h.conn, "mto-r1"), "active");
            unit_mark_tape_only(&h.conn, &config, "mto-r1", true, false)
                .expect("Tier 2: --force confirms it");
            assert_eq!(status_of_unit(&h.conn, "mto-r1"), "tape_only");
        }
    }
    // ── #606 C-1 ──
    /// The CTO's ruling of 2026-11-24 on #606 C-1: a unit with no copy on
    /// any tape is refused, and neither `--force` nor `--yes` passes it
    /// (ADR-0008 Tier 3). "A snapshot row exists" no longer clears the
    /// floor: a unit snapshotted and staged but never written was Tier 2,
    /// and `--force` marked it tape-only with no tape holding it. A copy is
    /// a version's slices on a volume that is not erased, retired or
    /// quarantined, counted by `policy::coverage` over every version.
    mod c1_no_copy_on_any_tape {
        use super::*;
        use crate::volume::restore::fixture::{Home, Item, TENANT};

        fn refused_at_tier3(msg: &str) {
            assert!(msg.contains("has no copy on any tape"), "{msg}");
            assert!(msg.contains("cannot be overridden"), "{msg}");
            assert!(msg.contains("ADR-0008 Tier 3"), "{msg}");
            assert!(!msg.contains("confirms this in advance"), "{msg}");
            assert!(!msg.contains("snapshot create"), "{msg}");
        }

        #[test]
        fn a_unit_staged_and_never_written_is_refused_whatever_the_flags() {
            let mut h = Home::new("64K", None, 1);
            h.unit(TENANT, "mto-c1", &[Item::file("f.txt", b"hello".to_vec())]);
            h.stage("mto-c1");
            // A floor of 0 copies: the refusal is not a floor's.
            let mut config = config_one_copy_meets(&h);
            config.defaults.min_copies = 0;
            for force in [false, true] {
                let msg = unit_mark_tape_only(&h.conn, &config, "mto-c1", force, false)
                    .expect_err("no tape holds it")
                    .to_string();
                refused_at_tier3(&msg);
                assert!(msg.contains("v1 is staged and not yet written"), "{msg}");
                crate::cli::operations::remedy_commands::assert_names_parsing_commands(
                    &msg,
                    &[("<LABEL>", "L6-0001")],
                    &["tapectl volume write L6-0001"],
                );
            }
            // The global --yes, as `unit mark-tape-only` takes it.
            let cmd = crate::cli::unit::UnitCommands::MarkTapeOnly {
                name: "mto-c1".into(),
                force: false,
            };
            let msg = crate::cli::unit::run(&h.conn, &h.paths, &config, &cmd, false, false, true)
                .expect_err("--yes does not pass it")
                .to_string();
            refused_at_tier3(&msg);
            assert_eq!(status_of_unit(&h.conn, "mto-c1"), "active");

            // The same unit after a write: allowed as before.
            h.volume("MTO-0001");
            h.write("MTO-0001");
            unit_mark_tape_only(&h.conn, &config, "mto-c1", false, false)
                .expect("one copy on tape meets this policy");
            assert_eq!(status_of_unit(&h.conn, "mto-c1"), "tape_only");
        }

        /// Snapshotted, never staged: the remedy is the staging, then the
        /// write.
        #[test]
        fn a_unit_snapshotted_and_never_staged_is_refused_naming_stage_then_write() {
            let mut h = Home::new("64K", None, 1);
            h.unit(TENANT, "mto-c1s", &[Item::file("f.txt", b"hello".to_vec())]);
            crate::staging::snapshot_create(&h.conn, "mto-c1s", &h.config).unwrap();
            let config = config_one_copy_meets(&h);
            let msg = unit_mark_tape_only(&h.conn, &config, "mto-c1s", true, false)
                .expect_err("no tape holds it")
                .to_string();
            refused_at_tier3(&msg);
            assert!(msg.contains("v1 was snapshotted and never staged"), "{msg}");
            crate::cli::operations::remedy_commands::assert_names_parsing_commands(
                &msg,
                &[("<LABEL>", "L6-0001")],
                &[
                    "tapectl stage create mto-c1s",
                    "tapectl volume write L6-0001",
                ],
            );
        }
    }

    /// #606 C-3: `cartridge retire` and `cartridge mark-erased` judge the
    /// last-copy floor per mounted volume. Two open mounts on one cartridge,
    /// whose volumes were each other's only other copy, would each pass. That
    /// cannot arise: one cartridge never has two open mounts. These tests
    /// are the proof, in two halves.
    mod one_open_mount_per_cartridge {
        use super::*;

        /// Every production `.rs` file under `src/`, cut at its first
        /// `#[cfg(test)]` module (the convention the other source scans hold
        /// to: production code all lies before it).
        fn production_sources() -> Vec<(String, String)> {
            fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
                for e in std::fs::read_dir(dir).unwrap().flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else if p.extension().is_some_and(|x| x == "rs") {
                        out.push(p);
                    }
                }
            }
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let mut files = Vec::new();
            walk(&root, &mut files);
            files
                .into_iter()
                .filter(|p| {
                    let name = p.file_name().unwrap().to_string_lossy();
                    // Whole files that are test modules.
                    !name.ends_with("_tests.rs")
                        && !["fixture.rs", "cost_budget.rs"].contains(&name.as_ref())
                })
                .map(|p| {
                    let text = std::fs::read_to_string(&p).unwrap();
                    // Cut at the first `#[cfg(test)]` on a module (`mod`,
                    // `pub(crate) mod`), and comment lines dropped: only
                    // statements count.
                    let cut = text
                        .match_indices("\n#[cfg(test)]\n")
                        .find(|(at, m)| {
                            let next = text[at + m.len()..].lines().next().unwrap_or("");
                            ["mod ", "pub(crate) mod ", "pub mod "]
                                .iter()
                                .any(|p| next.starts_with(p))
                        })
                        .map_or(text.len(), |(at, _)| at);
                    let production = text[..cut]
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    (
                        p.strip_prefix(&root).unwrap().display().to_string(),
                        production,
                    )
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
