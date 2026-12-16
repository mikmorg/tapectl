use clap::Subcommand;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::config::Config;
use crate::db::queries;
use crate::error::Result;

#[derive(Subcommand, Debug)]
pub enum ReportCommands {
    /// Units below their copy floor, judged by copies only
    ///
    /// A unit is listed when it has fewer copies than its copy floor (the
    /// larger of `min_copies` and its `copies_at` sum, raised by the tape-only
    /// multiplier for a tape-only unit), or when its policy will not resolve.
    /// The places its copies are in are counted and shown, not judged:
    /// `report needs` judges each location, and `audit` judges everything.
    #[command(after_long_help = EXIT_REPORT)]
    FireRisk,
    /// Each unit's copy target, copies and shortfall at every location
    ///
    /// A unit's targets are its resolved `copies_at` map (an archive set's
    /// `required_locations` counts as one copy at each name), raised by the
    /// tape-only multiplier for a tape-only unit, and its copy floor is the
    /// larger of `min_copies` and the map's sum. Lists the units that have a
    /// target or are short of their copy floor; `--all` lists every unit.
    ///
    /// With `--location`, only that location, and each unit's need there:
    /// group 1 when its target there is unmet, group 2 when it is short of
    /// its copy floor with no target there and no copy there yet.
    #[command(after_long_help = EXIT_REPORT_LOCATION)]
    Needs {
        /// Only this location, with each unit's need there
        #[arg(long)]
        location: Option<String>,
        /// Every unit, not only those with a target or a copy shortfall
        #[arg(long)]
        all: bool,
    },
    /// Each unit's copies and locations, and the tapes holding it
    ///
    /// The copies are its least-covered current version's; the tapes are
    /// every tape holding any current version of it (one marked `*` is not
    /// sealed and does not count). A tape holding only some of a version's
    /// slices says which, and a tape the escrow key cannot open is named.
    #[command(after_long_help = EXIT_REPORT_UNIT)]
    Copies {
        /// Only this unit
        #[arg(long)]
        unit: Option<String>,
    },
    /// Each tape-only unit's copies and locations
    #[command(after_long_help = EXIT_REPORT_UNIT)]
    TapeOnly {
        /// Only this unit
        #[arg(long)]
        unit: Option<String>,
    },
    /// Units that changed since their last snapshot, or were never archived
    #[command(after_long_help = EXIT_REPORT_UNIT)]
    Dirty {
        /// Only this unit
        #[arg(long)]
        unit: Option<String>,
    },
    /// Each volume's verifications, oldest evidence first
    ///
    /// Every verification session of every volume holding data, a volume
    /// never verified first, then the oldest readback; with the most recent
    /// failure's positions, and the sealed volumes no full readback has read.
    #[command(after_long_help = EXIT_REPORT_VOLUME)]
    VerifyStatus {
        /// Only this volume, whatever its status
        #[arg(long)]
        volume: Option<String>,
    },
    /// Drive error trends, TapeAlerts, feed ratios and drive cleanings
    ///
    /// The last 50 health readings, newest first, after every TapeAlert ever
    /// raised, each cartridge's corrected read errors per GiB verify over
    /// verify, the drives' cleanings, and each write's feed ratio.
    #[command(after_long_help = EXIT_REPORT_VOLUME)]
    Health {
        /// Only this volume's readings and feed ratios
        #[arg(long)]
        volume: Option<String>,
    },
    /// Every cartridge's health, worst first, and why
    #[command(after_long_help = EXIT_REPORT)]
    CartridgeHealth,
    /// What the volumes in service hold against their capacity
    #[command(after_long_help = EXIT_REPORT)]
    Capacity {
        /// One row per volume, initialized ones too
        #[arg(long)]
        per_volume: bool,
    },
    /// Each unit's current snapshot and when it was made, oldest first
    #[command(after_long_help = EXIT_REPORT_UNIT)]
    Age {
        /// Only this unit
        #[arg(long)]
        unit: Option<String>,
    },
    /// The catalog's events, newest first (the last 100)
    #[command(after_long_help = EXIT_REPORT)]
    Events {
        /// Only events about this kind of entity, e.g. volume, cartridge or unit
        #[arg(long)]
        entity: Option<String>,
        /// Only the last N days
        #[arg(long)]
        days: Option<i64>,
    },
    /// Volumes flagged for compaction
    ///
    /// With `--plan`, also groups the flagged volumes whose live data fits
    /// one destination tape, largest reclaim first, and says how to compact
    /// each group (`volume rewrite` for one volume, in place; `--with-staged`
    /// to carry the others onto its cartridge).
    #[command(after_long_help = EXIT_REPORT)]
    CompactionCandidates {
        /// Group the candidates by what fits one destination tape
        #[arg(long)]
        plan: bool,
        /// Plan for tapes of this generation (LTO-6, LTO-7) instead of the drive's
        ///
        /// Only with --plan.
        #[arg(long, requires = "plan")]
        generation: Option<String>,
    },
    /// Superseded snapshot versions that could be marked reclaimable
    #[command(after_long_help = EXIT_REPORT)]
    Reclaimable,
    /// Stage attempts that failed, and the hours each lost
    ///
    /// Every `stage create` that ended without staging its unit, from the
    /// facts the catalog keeps: when it started, the last moment it recorded
    /// (its phases, tar's report, its source check), and the hours between,
    /// with the total. A failed stage restarts its unit from the beginning
    /// (ADR-0012 item 91), so this is the time it cost.
    #[command(after_long_help = EXIT_REPORT)]
    FailedStages,
}

/// The exit status every report states (ADR-0012 item 212).
const EXIT_REPORT: &str = "Exit status: 0 = shown (an empty report included); 2 = an error.";
/// [`EXIT_REPORT`] for a report that takes `--unit`.
const EXIT_REPORT_UNIT: &str =
    "Exit status: 0 = shown (an empty report included); 2 = an error, a --unit that names no \
     unit included.";
/// [`EXIT_REPORT`] for a report that takes `--volume`.
const EXIT_REPORT_VOLUME: &str =
    "Exit status: 0 = shown (an empty report included); 2 = an error, a --volume that names no \
     volume included.";
/// [`EXIT_REPORT`] for `report needs`.
const EXIT_REPORT_LOCATION: &str =
    "Exit status: 0 = shown (an empty report included); 2 = an error, a --location that names \
     no location included.";

pub fn run(
    conn: &Connection,
    config: &Config,
    command: &ReportCommands,
    json_output: bool,
) -> Result<()> {
    match command {
        ReportCommands::FireRisk => report_fire_risk(conn, config, json_output),
        ReportCommands::Needs { location, all } => {
            report_needs(conn, config, location.as_deref(), *all, json_output)
        }
        ReportCommands::Copies { unit } => report_copies(conn, unit.as_deref(), json_output),
        ReportCommands::TapeOnly { unit } => report_tape_only(conn, unit.as_deref(), json_output),
        ReportCommands::Dirty { unit } => report_dirty(
            conn,
            unit.as_deref(),
            json_output,
            &config.defaults.global_excludes,
        ),
        ReportCommands::VerifyStatus { volume } => {
            report_verify_status(conn, volume.as_deref(), json_output)
        }
        ReportCommands::Health { volume } => {
            report_health(conn, config, volume.as_deref(), json_output)
        }
        ReportCommands::CartridgeHealth => report_cartridge_health(conn, config, json_output),
        ReportCommands::Capacity { per_volume } => report_capacity(conn, *per_volume, json_output),
        ReportCommands::Age { unit } => report_age(conn, unit.as_deref(), json_output),
        ReportCommands::Events { entity, days } => {
            report_events(conn, entity.as_deref(), *days, json_output)
        }
        ReportCommands::CompactionCandidates {
            plan: false,
            generation: _,
        } => report_compaction_candidates(conn, config, json_output),
        ReportCommands::CompactionCandidates {
            plan: true,
            generation,
        } => report_compaction_plan(conn, config, generation.as_deref(), json_output),
        ReportCommands::Reclaimable => report_reclaimable(conn, config, json_output),
        ReportCommands::FailedStages => report_failed_stages(conn, json_output),
    }
}

/// A `--unit` that names no unit is an error, never an empty report
/// (ADR-0012 items 212 and 220): `report copies --unit nope` used to print
/// nothing and exit 0, so a typo read as "no data". Checked by the report
/// commands themselves, not in their `*_rows` scans, which `audit` and the
/// gates share with their own unit handling.
fn require_known_unit(conn: &Connection, unit_filter: Option<&str>) -> Result<()> {
    if let Some(name) = unit_filter {
        if queries::get_unit_by_name(conn, name)?.is_none() {
            return Err(crate::error::TapectlError::UnitNotFound(name.to_string()));
        }
    }
    Ok(())
}

/// A `--volume` that names no volume is an error, never an empty report
/// (ADR-0012 item 212), as [`require_known_unit`] is for `--unit`:
/// `report verify-status --volume nope` said "no volumes found" and `report
/// health --volume nope` listed nothing, both exiting 0. `VolumeNotFound`
/// exits 2 and names the volumes it might have meant.
fn require_known_volume(conn: &Connection, volume_filter: Option<&str>) -> Result<()> {
    if let Some(label) = volume_filter {
        let known: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM volumes WHERE label = ?1)",
            [label],
            |r| r.get(0),
        )?;
        if !known {
            return Err(crate::error::TapectlError::VolumeNotFound(
                label.to_string(),
            ));
        }
    }
    Ok(())
}

/// Issue #90 (as re-scoped): superseded versions accumulate silently
/// because `snapshot mark-reclaimable` is a manual step nothing prompts.
/// This is the prompt.
///
/// Deliberately a sibling of `compaction-candidates` rather than an
/// extension of it: that report is per-VOLUME and its `live_bytes` must
/// not change (it agrees with `compact_read`/`compact_finish` today, and
/// making it "smarter" would advertise space compaction carries forward
/// anyway). This signal is per-UNIT/per-snapshot — a different grain.
///
/// Releasability is NOT recomputed here. It comes from
/// `policy::reclaimable::assess`, the same function `snapshot
/// mark-reclaimable` gates on, so the two can never disagree. Blocked
/// candidates are listed with their reason rather than hidden: that is
/// strictly more useful and cannot over-promise, and only the releasable
/// ones are summed into the total.
fn report_reclaimable(conn: &Connection, config: &Config, json_output: bool) -> Result<()> {
    use crate::policy::reclaimable::ReclaimVerdict;

    let found = crate::policy::reclaimable::candidates(conn, config)?;
    let summary = reclaimable_summary(&found);

    if json_output {
        crate::render::print_json(&summary);
    } else if found.is_empty() {
        println!("reclaimable: nothing to release (no unit has more than one current snapshot)");
    } else {
        println!(
            "snapshots that could be marked reclaimable ({}):",
            crate::render::plural(found.len() as i64, "candidate", "candidates")
        );
        for c in &found {
            match &c.verdict {
                ReclaimVerdict::Releasable {
                    superseding_version,
                    freeable_bytes,
                } => println!(
                    "  {} v{}: superseded by v{superseding_version} — RELEASABLE, frees {}\n      tapectl snapshot mark-reclaimable {} --version {}",
                    c.unit_name,
                    c.version,
                    crate::util::format_bytes_binary(*freeable_bytes),
                    c.unit_name,
                    c.version,
                ),
                ReclaimVerdict::Blocked {
                    freeable_bytes,
                    reason,
                    ..
                } => println!(
                    "  {} v{}: BLOCKED ({} would be freed) — {reason}",
                    c.unit_name,
                    c.version,
                    crate::util::format_bytes_binary(*freeable_bytes),
                ),
            }
        }
        let releasable = summary["releasable"].as_u64().unwrap_or(0);
        if releasable == 0 {
            println!("nothing to release: every candidate is blocked");
        } else {
            println!(
                "{releasable} releasable, freeing {} total",
                crate::util::format_bytes_binary(
                    summary["total_freeable_bytes"].as_i64().unwrap_or(0)
                )
            );
        }
    }
    Ok(())
}

/// The `--json` payload, built separately from printing so tests can
/// assert the numbers rather than only that rendering did not error.
/// The total sums the RELEASABLE candidates only — a blocked one's bytes
/// are shown per-row (they are what clearing the blocker would buy) but
/// must never be advertised as available.
fn reclaimable_summary(found: &[crate::policy::reclaimable::Candidate]) -> serde_json::Value {
    use crate::policy::reclaimable::ReclaimVerdict;

    let mut total_freeable: i64 = 0;
    let mut releasable = 0usize;
    let mut rows: Vec<serde_json::Value> = Vec::new();

    for c in found {
        let (is_releasable, superseding, bytes, reason) = match &c.verdict {
            ReclaimVerdict::Releasable {
                superseding_version,
                freeable_bytes,
            } => {
                releasable += 1;
                total_freeable += freeable_bytes;
                (
                    true,
                    Some(*superseding_version),
                    *freeable_bytes,
                    serde_json::Value::Null,
                )
            }
            ReclaimVerdict::Blocked {
                superseding_version,
                freeable_bytes,
                reason,
            } => (
                false,
                *superseding_version,
                *freeable_bytes,
                serde_json::Value::String(reason.clone()),
            ),
        };
        rows.push(serde_json::json!({
            "unit": c.unit_name, "version": c.version,
            "superseding_version": superseding,
            "freeable_bytes": bytes,
            "releasable": is_releasable,
            "blocked_reason": reason,
        }));
    }

    serde_json::json!({
        // Named for the command (`report reclaimable`, ADR-0012 item 209):
        // how many candidates are listed, releasable or blocked.
        "reclaimable": rows.len(),
        "releasable": releasable,
        "total_freeable_bytes": total_freeable,
        "candidates": rows,
    })
}

// ── Failed stages (#409, ADR-0012 item 91; coordinator fork X28) ──

/// One `stage create` that ended without staging its unit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct FailedStage {
    pub unit: String,
    pub version: i64,
    pub stage_set_id: i64,
    /// When the attempt began (`stage_sets.created_at`).
    pub started: String,
    /// The last moment the catalog recorded of the attempt: the end of its
    /// last recorded phase (`phase_timings`, written as the attempt
    /// unwinds, its failed phase included), tar's report (`tar_create_reports`,
    /// written when tar ends), or its source check (`source_validated_at`),
    /// whichever is latest. `None` when it recorded none of them: a crash or
    /// a power loss before tar ended leaves only the start.
    pub failed: Option<String>,
    /// `failed` less `started`, in hours. `None` with `failed`.
    pub hours_lost: Option<f64>,
}

/// Every failed stage attempt the catalog still has, oldest first.
///
/// A stage set is one attempt (each `stage create` inserts its own row). It
/// failed when it never reached `staged` (`staged_at` is set only there) and
/// is no longer in progress: `failed` (marked by `db::open`'s sweep, or the
/// failure path's own cleanup leaving it for the sweep), or `cleaned` after
/// `stage clean` released a failed set's files. A rebuilt row
/// (`origin = 'rebuilt'`) was never staged here and is left out. A row
/// `snapshot delete` removed takes its attempt with it.
///
/// Derived from the facts the catalog already keeps (ADR-0012 item 91): no
/// new column records a failure. The total is over the attempts with a
/// recorded end.
pub(crate) fn failed_stage_rows(conn: &Connection) -> Result<Vec<FailedStage>> {
    let mut stmt = conn.prepare(
        "SELECT ss.id, u.name, s.version, ss.created_at,
                (SELECT MAX(datetime(pt.started_at,
                                     '+' || (pt.duration_ms / 1000.0) || ' seconds'))
                   FROM phase_timings pt WHERE pt.stage_set_id = ss.id),
                (SELECT MAX(dr.captured_at) FROM tar_create_reports dr
                  WHERE dr.stage_set_id = ss.id),
                ss.source_validated_at
         FROM stage_sets ss
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE ss.status IN ('failed', 'cleaned') AND ss.staged_at IS NULL
           AND ss.origin = 'staged'
         ORDER BY ss.created_at, ss.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                [
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ],
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let parse = |t: &str| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").ok();
    Ok(rows
        .into_iter()
        .map(|(stage_set_id, unit, version, started, ends)| {
            // Every stamp is `datetime('now')`'s spelling, so the latest is
            // the greatest string.
            let failed = ends.into_iter().flatten().max();
            let hours_lost = match (parse(&started), failed.as_deref().and_then(parse)) {
                (Some(a), Some(b)) => Some(((b - a).num_seconds().max(0)) as f64 / 3600.0),
                _ => None,
            };
            FailedStage {
                unit,
                version,
                stage_set_id,
                started,
                failed,
                hours_lost,
            }
        })
        .collect())
}

/// `report failed-stages`' figures: the rows, and the total of the hours
/// that are known.
fn failed_stages_json(rows: &[FailedStage]) -> serde_json::Value {
    let total: f64 = rows.iter().filter_map(|r| r.hours_lost).sum();
    // Times in RFC 3339 with `Z` (ADR-0012 item 212); the rows keep the
    // stored values, which `hours_lost` was computed from.
    let shown: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let mut v = serde_json::to_value(r).expect("a failed stage serializes");
            v["started"] = crate::render::json_time(&r.started).into();
            v["failed"] = r.failed.as_deref().map(crate::render::json_time).into();
            v
        })
        .collect();
    serde_json::json!({
        "failed_stages": shown,
        "count": rows.len(),
        "total_hours_lost": total,
        "without_recorded_end": rows.iter().filter(|r| r.hours_lost.is_none()).count(),
    })
}

fn failed_stages_lines(rows: &[FailedStage]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["no failed stages recorded".to_string()];
    }
    let mut lines = vec![format!("failed stages ({}):", rows.len())];
    let t = crate::render::table_time;
    for r in rows {
        lines.push(match (&r.failed, r.hours_lost) {
            (Some(failed), Some(hours)) => format!(
                "  {} v{} (stage set {}): started {}, failed {}: {hours:.1} hours lost",
                r.unit,
                r.version,
                r.stage_set_id,
                t(&r.started),
                t(failed)
            ),
            _ => format!(
                "  {} v{} (stage set {}): started {}, no end recorded (the process stopped \
                 before it could record one): hours lost unknown",
                r.unit,
                r.version,
                r.stage_set_id,
                t(&r.started)
            ),
        });
    }
    let total: f64 = rows.iter().filter_map(|r| r.hours_lost).sum();
    let unknown = rows.iter().filter(|r| r.hours_lost.is_none()).count();
    lines.push(if unknown == 0 {
        format!("total: {total:.1} hours lost")
    } else {
        format!(
            "total: {total:.1} hours lost, not counting {} with no end recorded",
            crate::render::plural(unknown as i64, "stage", "stages")
        )
    });
    lines
}

/// `report failed-stages`.
fn report_failed_stages(conn: &Connection, json_output: bool) -> Result<()> {
    let rows = failed_stage_rows(conn)?;
    if json_output {
        crate::render::print_json(&failed_stages_json(&rows));
    } else {
        for line in failed_stages_lines(&rows) {
            println!("{line}");
        }
    }
    Ok(())
}

/// Count of volumes whose physical media is in service and accounted for
/// (the catalog summary). Group-B (issue #96): inventory, not copy-counting.
fn in_service_volume_count(conn: &Connection) -> Result<i64> {
    let sql = format!(
        "SELECT COUNT(*) FROM volumes WHERE {}",
        crate::policy::coverage::in_service("volumes")
    );
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

/// Bytes held by the volumes [`in_service_volume_count`] counts.
///
/// Filtered by the SAME predicate on purpose (issue #96): an unfiltered sum
/// here would report bytes carried by retired, erased, and missing media
/// beside a count that excludes exactly those volumes, so the two numbers
/// on one summary line would describe different populations.
fn in_service_bytes_written(conn: &Connection) -> Result<i64> {
    let sql = format!(
        "SELECT COALESCE(SUM(bytes_written),0) FROM volumes WHERE {}",
        crate::policy::coverage::in_service("volumes")
    );
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

/// The catalog's overview, gathered once so the text and JSON forms (and
/// the tests) read the same numbers. It was `report summary`'s; 1.9.0 moved
/// that command to `status` (ADR-0012 items 209 and 213), which is to show
/// it, and until it does nothing outside the tests reads it.
///
/// Issue #352: each count says what it counts. `tenants` excludes the
/// operator (an identity, not a tenant whose data is archived); `volumes`
/// is [`in_service_volume_count`], i.e. volumes holding data — not the
/// `active` status, which only `db import` sets; and the staging line
/// separates stage sets that still owe a copy (the same selection as
/// `stage list --owing`, [`crate::cli::stage::stage_set_rows`]) from those
/// merely held in staging until `stage clean` releases them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Summary {
    pub tenants: i64,
    pub units: i64,
    pub snapshots: i64,
    pub volumes: i64,
    /// `completed` writes: each holds its unit's version whole.
    pub writes: i64,
    /// `range` writes (#478): each holds a run of a spannable version's
    /// slices, a copy only together with the tapes holding the rest.
    pub ranges: i64,
    pub total_bytes: i64,
    /// Every `staged` stage set, written or not.
    pub staged_held: i64,
    /// The subset of [`Self::staged_held`] whose version still has fewer
    /// copies than its unit's resolved `min_copies`.
    pub staged_owing: i64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Summary {
    pub(crate) fn text_lines(&self) -> Vec<String> {
        let mut lines = vec![
            "tapectl summary".to_string(),
            format!("  Tenants:    {} (the operator not counted)", self.tenants),
            format!("  Units:      {} active", self.units),
            format!("  Snapshots:  {}", self.snapshots),
            format!(
                "  Volumes:    {} holding data (unwritten, retired, erased and \
                 quarantined not counted)",
                self.volumes
            ),
            if self.ranges == 0 {
                format!("  Writes:     {} completed", self.writes)
            } else {
                format!(
                    "  Writes:     {} completed (each a version whole), {} range(s) (part of a \
                     version across tapes)",
                    self.writes, self.ranges
                )
            },
            format!(
                "  Total data: {} on tape",
                crate::util::format_bytes_binary(self.total_bytes)
            ),
        ];
        if self.staged_held > 0 {
            let owing = if self.staged_owing == 0 {
                // Per VERSION, as `stage list --owing` scores it; `stage
                // clean` releases per UNIT (the MIN across current
                // versions) and keeps a held set whose unit is short on
                // another version, so this names the command that
                // decides and promises no outcome.
                "none owe a copy of their own version (`tapectl stage clean` decides \
                 which can be released)"
                    .to_string()
            } else {
                format!(
                    "{} still owe a copy (`tapectl stage list --owing` lists them)",
                    self.staged_owing
                )
            };
            lines.push(format!(
                "  Staging:    {} stage set(s) held, {owing}",
                self.staged_held
            ));
        }
        lines
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "tenants": self.tenants, "units": self.units, "snapshots": self.snapshots,
            "volumes": self.volumes, "writes": self.writes, "ranges": self.ranges,
            "total_bytes": self.total_bytes,
            "stage_sets_held": self.staged_held,
            "stage_sets_owing_a_copy": self.staged_owing,
        })
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn summarize(conn: &Connection, config: &Config) -> Result<Summary> {
    let units: i64 = conn.query_row(
        "SELECT COUNT(*) FROM units WHERE status = 'active'",
        [],
        |r| r.get(0),
    )?;
    let tenants: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tenants WHERE status = 'active' AND is_operator = 0",
        [],
        |r| r.get(0),
    )?;
    let snapshots: i64 = conn.query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))?;
    let volumes: i64 = in_service_volume_count(conn)?;
    // Whole copies and ranges apart (#478): a range is part of a copy, and
    // one count of both would read as that many copies.
    let (writes, ranges): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(status = 'completed'), 0), COALESCE(SUM(status = 'range'), 0)
         FROM writes WHERE status IN ('completed', 'range')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let total_bytes: i64 = in_service_bytes_written(conn)?;
    let staged = crate::cli::stage::stage_set_rows(
        conn,
        config,
        crate::cli::stage::Shown::Status("staged"),
    )?;
    Ok(Summary {
        tenants,
        units,
        snapshots,
        volumes,
        writes,
        ranges,
        total_bytes,
        staged_held: staged.len() as i64,
        staged_owing: staged.iter().filter(|r| r.owing).count() as i64,
    })
}

/// Per-unit `(name, status, copies, locations, warehouse_deposits)` rows
/// behind `report fire-risk`, split out from the printing so the computed
/// counts are directly assertable in tests without capturing stdout — the
/// same pattern as [`copies_rows`] and `dirty_rows`.
///
/// `warehouse_deposits` is reported separately from `copies` on purpose
/// (issue #73): a deposit counts as a copy, but ADR-0006 names its
/// evidence a different class — never re-verified, and it "dies weeks
/// after payment stops". Folding it invisibly into one number would let an
/// operator read "2 copies" as two cartridges.
/// Why a unit appears in `report fire-risk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FireRisk {
    /// No copies at all.
    NoCopies,
    /// Fewer copies than this unit's own copy floor.
    BelowMinimum,
    /// The unit's policy could not be resolved, so its threshold is unknown
    /// (issue #106). It is LISTED rather than skipped: a unit whose policy
    /// will not resolve cannot be shown as safe, and silently dropping it
    /// reproduces the exact silent-pass class #59 removed from `audit`.
    PolicyUnresolvable(String),
}

/// One at-risk unit. A struct rather than the old 5-tuple because #106 added
/// the *resolved per-unit* threshold and a risk reason, and a 7-tuple of
/// same-typed integers is a bug waiting to happen at the call site.
#[derive(Debug, Clone)]
pub(crate) struct FireRiskRow {
    pub unit: String,
    pub status: String,
    pub copies: i64,
    pub locations: i64,
    pub deposits: i64,
    /// This unit's own copy floor (`coverage::copy_floor`), not the global
    /// default (issue #106). `None` when the policy would not resolve.
    pub copy_floor: Option<i64>,
    pub risk: FireRisk,
}

/// The parenthetical the human-readable copy/location surfaces append when
/// some of a unit's copies are warehouse deposits (issue #73). Empty when
/// there are none, so nothing changes for an all-tape fleet.
///
/// Every word has to be true read alone: a deposit IS a copy (it is inside
/// the count it qualifies) and it is NOT a cartridge on a shelf.
fn warehouse_note(deposits: i64) -> String {
    match deposits {
        0 => String::new(),
        1 => " (1 is a warehouse deposit, never re-verified)".to_string(),
        n => format!(" ({n} are warehouse deposits, never re-verified)"),
    }
}

pub(crate) fn fire_risk_rows(conn: &Connection, config: &Config) -> Result<Vec<FireRiskRow>> {
    // Units with fewer copies than min_copies. Copies and locations come
    // from the shared deposit-aware expressions (issue #73), correlated to
    // `u.id`: they re-qualify volume eligibility at use time per ADR-0004
    // (issue #89) AND count recorded warehouse deposits per ADR-0006. A
    // correlated subquery rather than the old `COUNT(DISTINCT CASE WHEN
    // ...)` aggregate because deposits are not reachable from the
    // writes/volumes join at all — and it keeps units with zero writes in
    // the result (they simply evaluate to 0) without needing the LEFT JOIN
    // chain the aggregate form required.
    //
    // The threshold filter has to sit in an OUTER query: with the joins
    // gone there is no GROUP BY, so a HAVING clause would be a
    // single-group aggregate filter, not a per-row one.
    // Issue #106: the threshold is now resolved PER UNIT, so it cannot be a
    // bound parameter in the SQL any more. The query returns every active
    // unit with its counts and the comparison happens in Rust, against the
    // same dotfile > archive_set > defaults chain `audit` uses.
    //
    // That matters because both commands answer one question — "is this unit
    // under-covered?" — and before this they could DISAGREE: `audit` resolved
    // per unit while fire-risk applied `defaults.min_copies` (then named `min_copies_for_tape_only`) to
    // everything. The one an operator glances at was the wrong one.
    //
    // The old `OR copies = 0` is gone with it. Once the threshold is a real
    // per-unit `min_copies`, zero is already below any positive minimum, so
    // it read like a guard while guarding nothing.
    let scope = crate::policy::coverage::CoverageQuery::current_unit("u.id");
    let sql = format!(
        "SELECT u.id, u.name, u.status,
                {} as copies,
                {} as locations,
                {} as deposits
         FROM units u
         WHERE {}",
        crate::policy::coverage::copy_count_expr(&scope),
        crate::policy::coverage::location_count_expr(&scope),
        crate::policy::coverage::deposit_count_expr(&scope),
        judged_unit_status("u"),
    );
    let mut stmt = conn.prepare(&sql)?;
    let counts: std::collections::HashMap<i64, (String, String, i64, i64, i64)> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                (
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ),
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;

    // Two queries total, indexed by id — not one query per unit. `resolve`
    // needs a whole `Unit`, and `list_units` is the same call `audit` makes,
    // which keeps the two commands reading the same unit set as well as the
    // same threshold.
    let mut at_risk = Vec::new();
    // #539 (C2): a tape-only or missing unit below its floor is the unit
    // whose source is gone, the one `audit` judges and this must not leave out.
    for unit in crate::db::queries::list_units(conn, None, None)? {
        let Some((name, status, copies, locations, deposits)) = counts.get(&unit.id).cloned()
        else {
            continue;
        };
        let (copy_floor, risk) = match crate::policy::resolve(conn, config, &unit) {
            Ok(p) => {
                // The one copy floor (#493, ADR-0012 item 149: the larger of
                // `min_copies` and the `copies_at` sum), as `audit` judges.
                let floor =
                    crate::policy::coverage::copy_floor(config, p.copy_floor_base(), &unit.status);
                if copies == 0 {
                    (Some(floor), FireRisk::NoCopies)
                } else if copies < floor {
                    (Some(floor), FireRisk::BelowMinimum)
                } else {
                    continue;
                }
            }
            Err(e) => (None, FireRisk::PolicyUnresolvable(e.to_string())),
        };
        at_risk.push(FireRiskRow {
            unit: name,
            status,
            copies,
            locations,
            deposits,
            copy_floor,
            risk,
        });
    }
    Ok(at_risk)
}

/// `report fire-risk --json`, built apart from the printing so its keys are
/// assertable.
fn fire_risk_json(at_risk: &[FireRiskRow]) -> serde_json::Value {
    let risks: Vec<serde_json::Value> = at_risk
        .iter()
        .map(|r| {
            serde_json::json!({
                "unit": r.unit, "status": r.status, "copies": r.copies,
                "locations": r.locations, "warehouse_deposits": r.deposits,
                // The threshold this unit was actually judged against, so a
                // scripted consumer can tell a 2-copy unit failing a
                // min_copies=3 archive set from one failing the default. It
                // is the copy floor, not the `min_copies` setting (ADR-0012
                // item 208), so it carries the floor's name.
                "copy_floor": r.copy_floor,
                "risk": match &r.risk {
                    FireRisk::NoCopies => "no_copies",
                    FireRisk::BelowMinimum => "below_minimum",
                    FireRisk::PolicyUnresolvable(_) => "policy_unresolvable",
                },
                "detail": match &r.risk {
                    FireRisk::PolicyUnresolvable(e) => Some(e.clone()),
                    _ => None,
                },
            })
        })
        .collect();
    serde_json::json!({"at_risk": risks.len(), "units": risks})
}

fn report_fire_risk(conn: &Connection, config: &Config, json_output: bool) -> Result<()> {
    let at_risk = fire_risk_rows(conn, config)?;

    if json_output {
        crate::render::print_json(&fire_risk_json(&at_risk));
    } else if at_risk.is_empty() {
        println!("fire-risk: every unit has the copies its copy floor asks for");
    } else {
        println!(
            "FIRE RISK: {} at risk",
            crate::render::plural(at_risk.len() as i64, "unit", "units")
        );
        for r in &at_risk {
            match &r.risk {
                // Named separately from a copy shortfall because it is a
                // different problem with a different fix: nothing is known
                // to be wrong with this unit's coverage — the tool cannot
                // tell either way, which is strictly worse.
                FireRisk::PolicyUnresolvable(e) => println!(
                    "  {}: {}{}, {} — POLICY UNRESOLVABLE, coverage NOT checked ({e})",
                    r.unit,
                    crate::render::plural(r.copies, "copy", "copies"),
                    warehouse_note(r.deposits),
                    crate::render::plural(r.locations, "location", "locations"),
                ),
                other => {
                    let severity = if *other == FireRisk::NoCopies {
                        "ZERO COPIES"
                    } else {
                        "below its copy floor"
                    };
                    println!(
                        "  {}: {}{}, {} — {severity} (needs {})",
                        r.unit,
                        crate::render::plural(r.copies, "copy", "copies"),
                        warehouse_note(r.deposits),
                        crate::render::plural(r.locations, "location", "locations"),
                        r.copy_floor
                            .map(|m| m.to_string())
                            .unwrap_or_else(|| "?".into()),
                    );
                }
            }
        }
    }
    Ok(())
}

/// One location of a [`NeedsRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NeedsLocation {
    pub location: String,
    /// The unit's target there, times the tape-only multiplier for a
    /// tape-only unit (`coverage::location_target`); 0 is no target.
    pub target: i64,
    /// The unit's copies there (`coverage::copies_at_expr`).
    pub copies: i64,
}

impl NeedsLocation {
    fn short(&self) -> i64 {
        (self.target - self.copies).max(0)
    }
}

/// One unit of `report needs` (#493, ADR-0012 item 160).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NeedsRow {
    pub unit: String,
    pub status: String,
    /// Its copies in all (`coverage::copy_count_expr`).
    pub copies: i64,
    /// Its copy floor (`coverage::copy_floor` of `copy_floor_base`), `None`
    /// when its policy would not resolve.
    pub floor: Option<i64>,
    /// The tape-only multiplier its floor and targets were raised by.
    pub multiplier: i64,
    /// Every registered location (and any its map names that is not one), or
    /// only `--location`'s, in name order.
    pub locations: Vec<NeedsLocation>,
    /// With `--location`, its need there (item 158's groups).
    pub need: Option<crate::policy::coverage::NeedAt>,
    /// Why its policy would not resolve, as `audit` reports it.
    pub unresolvable: Option<String>,
}

impl NeedsRow {
    fn floor_short(&self) -> i64 {
        self.floor.map_or(0, |f| (f - self.copies).max(0))
    }
}

/// `report needs`'s rows (#493, ADR-0012 item 160): each unit `audit` checks
/// (active, tape-only, missing — a tape-only unit is exactly where location
/// policy matters, item 148) with its target, copies and shortfall at every
/// location, or at `location` with its [`NeedAt`] group there.
///
/// Listed: a unit with a target (at `location`, when given) or short of its
/// copy floor, every unit with `all`, and always one whose policy would not
/// resolve (its coverage cannot be judged, so it is never left out silently).
/// The per-location half is judged by the rule `audit`'s `location_presence`
/// uses (`coverage::location_target`), from counts fetched for the whole
/// catalog in one pass each: four statements, then each unit's
/// `policy::resolve`.
///
/// [`NeedAt`]: crate::policy::coverage::NeedAt
pub(crate) fn needs_rows(
    conn: &Connection,
    config: &Config,
    location: Option<&str>,
    all: bool,
) -> Result<Vec<NeedsRow>> {
    use crate::policy::coverage;

    let known: Vec<String> = conn
        .prepare("SELECT name FROM locations ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let location = location.map(str::trim);
    if let Some(x) = location {
        if !known.iter().any(|k| k == x) {
            let list = if known.is_empty() {
                "no locations are defined yet — add one with `tapectl location add <NAME>`"
                    .to_string()
            } else {
                format!("known locations: {}", known.join(", "))
            };
            return Err(crate::error::TapectlError::Other(format!(
                "location \"{x}\" not found ({list})"
            )));
        }
    }

    let copies_by_unit: std::collections::HashMap<i64, i64> = conn
        .prepare(&format!(
            "SELECT u.id, {} FROM units u",
            coverage::copy_count_expr(&coverage::CoverageQuery::current_unit("u.id"))
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let at_by_unit = coverage::copies_at_every_location_by_unit(conn)?;
    let no_copies = std::collections::BTreeMap::new();

    let mut rows = Vec::new();
    for unit in queries::list_units(conn, None, None)? {
        if !crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING.contains(&unit.status.as_str()) {
            continue;
        }
        let copies = copies_by_unit.get(&unit.id).copied().unwrap_or(0);
        let at = at_by_unit.get(&unit.id).unwrap_or(&no_copies);
        let multiplier = coverage::tape_only_multiplier(config, &unit.status);
        let resolved = match crate::policy::resolve(conn, config, &unit) {
            Ok(p) => p,
            Err(e @ crate::error::TapectlError::PolicyUnresolvable { .. }) => {
                rows.push(NeedsRow {
                    unit: unit.name.clone(),
                    status: unit.status.clone(),
                    copies,
                    floor: None,
                    multiplier,
                    locations: Vec::new(),
                    need: None,
                    unresolvable: Some(e.to_string()),
                });
                continue;
            }
            Err(e) => return Err(e),
        };
        let names: Vec<String> = match location {
            Some(x) => vec![x.to_string()],
            None => {
                let mut names: std::collections::BTreeSet<String> = known.iter().cloned().collect();
                names.extend(resolved.copies_at.keys().cloned());
                names.into_iter().collect()
            }
        };
        let locations: Vec<NeedsLocation> = names
            .into_iter()
            .map(|name| NeedsLocation {
                target: coverage::location_target(config, &resolved, &name, &unit.status),
                copies: at.get(&name).copied().unwrap_or(0),
                location: name,
            })
            .collect();
        let shortfall = coverage::Shortfall::judge(config, &resolved, &unit.status, copies, at);
        let need = location.map(|x| {
            coverage::NeedAt::judge(
                config,
                &resolved,
                &unit.status,
                x,
                copies,
                at.get(x).copied().unwrap_or(0),
            )
        });
        let has_target = locations.iter().any(|l| l.target > 0);
        if !(all || has_target || shortfall.under_copied()) {
            continue;
        }
        rows.push(NeedsRow {
            unit: unit.name.clone(),
            status: unit.status.clone(),
            copies,
            floor: Some(shortfall.min_copies),
            multiplier,
            locations,
            need,
            unresolvable: None,
        });
    }
    Ok(rows)
}

/// `report needs`'s text form, separate from the printing so a test pins the
/// wording.
fn needs_text_lines(rows: &[NeedsRow], location: Option<&str>) -> Vec<String> {
    use crate::policy::coverage::NeedAt;

    let copies_noun = |n: i64| if n == 1 { "copy" } else { "copies" };
    let mut lines = Vec::new();
    if rows.is_empty() {
        lines.push(match location {
            Some(x) => {
                format!("needs at {x}: no unit has a target there or is short of its copy floor")
            }
            None => "needs: no unit has a copy target or is short of its copy floor".to_string(),
        });
        return lines;
    }
    let units = crate::render::plural(rows.len() as i64, "unit", "units");
    lines.push(match location {
        Some(x) => format!("needs at {x} ({units}):"),
        None => format!("needs per location ({units}):"),
    });
    for r in rows {
        let Some(floor) = r.floor else {
            lines.push(format!(
                "  {} ({}): {} {} — POLICY UNRESOLVABLE, needs NOT checked ({})",
                r.unit,
                r.status,
                r.copies,
                copies_noun(r.copies),
                r.unresolvable.as_deref().unwrap_or("")
            ));
            continue;
        };
        let note = if r.multiplier > 1 {
            format!(" (tape-only {}x)", r.multiplier)
        } else {
            String::new()
        };
        let mut floor_text = format!("{} of {floor} copies{note}", r.copies);
        if r.floor_short() > 0 {
            floor_text.push_str(&format!(", {} short", r.floor_short()));
        }
        let at = |l: &NeedsLocation, here: &str| {
            let target = if l.target > 0 {
                format!("target {}", l.target)
            } else {
                "no target".to_string()
            };
            let short = if l.short() > 0 {
                format!(", {} short", l.short())
            } else {
                String::new()
            };
            format!(
                "{target}, {} {}{here}{short}",
                l.copies,
                copies_noun(l.copies)
            )
        };
        match (location, r.locations.first()) {
            (Some(_), Some(l)) => {
                let group = match r.need {
                    Some(NeedAt::Target { .. }) => " — group 1: its target here is unmet",
                    Some(NeedAt::Floor { .. }) => {
                        " — group 2: short of its copy floor, no target and no copy here"
                    }
                    _ => "",
                };
                lines.push(format!(
                    "  {} ({}): {}; {floor_text}{group}",
                    r.unit,
                    r.status,
                    at(l, " here")
                ));
            }
            _ => {
                lines.push(format!("  {} ({}): {floor_text}", r.unit, r.status));
                for l in &r.locations {
                    lines.push(format!("    {}: {}", l.location, at(l, "")));
                }
            }
        }
    }
    lines
}

/// `report needs --json`, separate from the printing so a test pins it.
/// `copy_floor` is null and `policy_unresolvable` the reason when a unit's policy
/// would not resolve; `group` is item 158's (1, 2 or null) with `--location`,
/// null without it.
fn needs_json(rows: &[NeedsRow], location: Option<&str>) -> serde_json::Value {
    let units: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "unit": r.unit,
                "status": r.status,
                "copies": r.copies,
                // The copy floor's name everywhere in JSON (OQ5, ADR-0012
                // item 208), as `fire_risk_json` and `stage list` carry it.
                "copy_floor": r.floor,
                "copy_floor_short": r.floor_short(),
                "multiplier": r.multiplier,
                "locations": r.locations.iter().map(|l| serde_json::json!({
                    "location": l.location,
                    "target": l.target,
                    "copies": l.copies,
                    "short": l.short(),
                })).collect::<Vec<_>>(),
                "group": r.need.and_then(|n| n.group()),
                "policy_unresolvable": r.unresolvable,
            })
        })
        .collect();
    serde_json::json!({ "location": location, "units": units })
}

fn report_needs(
    conn: &Connection,
    config: &Config,
    location: Option<&str>,
    all: bool,
    json_output: bool,
) -> Result<()> {
    let rows = needs_rows(conn, config, location, all)?;
    let location = location.map(str::trim);
    if json_output {
        crate::render::print_json(&needs_json(&rows, location));
    } else {
        for line in needs_text_lines(&rows, location) {
            println!("{line}");
        }
    }
    Ok(())
}

/// Per-unit `(name, copies, locations, volume_labels)` rows behind `report
/// copies`, split out from the printing so the computed counts are
/// directly assertable in tests without capturing stdout (same pattern as
/// `dirty_rows` above `report_dirty`).
///
/// `pub(crate)` so `cli::operations`'s tests can call this directly
/// against the same fixture a gate is tested with, proving `report
/// copies` and the gates agree on the count — see
/// `cli::audit::copy_count_for_unit`'s doc comment for why that
/// cross-file equality is worth proving explicitly.
///
/// Copies and locations route through `policy::coverage`'s shared
/// deposit-aware expressions, so this report can never disagree with the
/// gates about either count (ADR-0004 eligibility + ADR-0006 deposits).
/// The 5th field (`i64`) is how many of `copies` are warehouse deposits —
/// see [`FireRiskRow`] for why that is a separate number.
///
/// The 6th field (issue #236 finding 2 follow-up) is the SUBSET of the 4th
/// field's labels that are `in_service` but not currently ADR-0004-eligible
/// (not sealed) -- appended at the end, never inserted between existing
/// fields, so an out-of-fence positional consumer (`cli::volume`'s `(name,
/// ..)`, `cli::operations`'s `.1`) keeps working unchanged. Kept as a
/// SIBLING list rather than baked into the 4th field as a `*` marker: a
/// `*`-suffixed label inside `--json`'s `"volumes"` string is exactly the
/// #205/finding-5 defect this fix must not reintroduce (a raw fact must
/// carry no display-only annotation) -- `report_copies` renders the marker
/// for the table only, from these two clean lists.
///
/// From 1.7.0 the 4th field also lists a tape holding a `range` of a current
/// version (#478): it holds part of the version, and is a tape to fetch to
/// restore it. Which slices it holds is [`range_holdings_by_unit`]'s, beside
/// it, never folded into this list.
pub(crate) type CopyRow = (String, i64, i64, Option<String>, i64, Option<String>);

/// `u.status IN (...)` for the units `audit` judges
/// ([`crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING`]: active, tape-only and
/// missing), so `report copies`, `report fire-risk` and `report needs` list
/// the units `audit` does (LC-2, #613: `report copies` left out `missing`).
fn judged_unit_status(unit_alias: &str) -> String {
    let list = crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{unit_alias}.status IN ({list})")
}

pub(crate) fn copies_rows(conn: &Connection, unit_filter: Option<&str>) -> Result<Vec<CopyRow>> {
    let eligible = crate::policy::coverage::eligible("v");
    // Issue #236 finding 2: this label is "tapes holding any version", the
    // same physical-inventory question `policy::escrow`'s coverage query
    // asks of the SAME volume (`in_service`, not `eligible`) -- so a volume
    // that is `active` but not yet `sealed` still shows up here,
    // exactly where the escrow line three lines below already names it.
    // Using `eligible` (sealed-only) here silently dropped those volumes,
    // producing `[tapes holding any version: -]` directly above an escrow
    // line naming the tape that holds it. `volumes_not_eligible` names
    // which of `volumes`' labels do not currently count toward `copies` --
    // a clean, separate list rather than a marker baked into `volumes`
    // itself (see the field's doc above).
    let in_service = crate::policy::coverage::in_service("v");
    let scope = crate::policy::coverage::CoverageQuery::current_unit("u.id");
    // Copies/locations/deposits come from the shared deposit-aware
    // expressions (issue #73). The LEFT JOIN chain survives only for
    // `volumes` — the GROUP_CONCAT of TAPE labels, which is a list of
    // cartridges to go fetch and deliberately does not list warehouse
    // deposits; the deposit count is reported as its own column instead.
    let mut sql = format!(
        "SELECT u.name,
                {} as copies,
                {} as locations,
                GROUP_CONCAT(DISTINCT CASE WHEN {in_service} THEN v.label END) as volumes,
                {} as deposits,
                GROUP_CONCAT(DISTINCT CASE WHEN {in_service} AND NOT ({eligible})
                    THEN v.label END) as volumes_not_eligible
         FROM units u",
        crate::policy::coverage::copy_count_expr(&scope),
        crate::policy::coverage::location_count_expr(&scope),
        crate::policy::coverage::deposit_count_expr(&scope),
    );
    sql.push_str(
        "
         LEFT JOIN snapshots s ON s.unit_id = u.id AND s.status = 'current'
         LEFT JOIN stage_sets ss ON ss.snapshot_id = s.id
         LEFT JOIN writes w ON w.stage_set_id = ss.id AND w.status IN ('completed', 'range')
         LEFT JOIN volumes v ON v.id = w.volume_id
         WHERE ",
    );
    sql.push_str(&judged_unit_status("u"));
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(name) = unit_filter {
        sql.push_str(" AND u.name = ?");
        param_values.push(Box::new(name.to_string()));
    }
    sql.push_str(" GROUP BY u.id ORDER BY copies ASC, u.name");

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<CopyRow> = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// One tape holding a `range` of a unit's current version (#478): the run of
/// the version's slices it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RangeHolding {
    pub volume: String,
    pub version: i64,
    pub first_slice: i64,
    pub last_slice: i64,
    /// How many slices the version's stage set has.
    pub slices: i64,
}

impl RangeHolding {
    fn describe(&self) -> String {
        format!(
            "{} holds v{} slices {}-{} of {}",
            self.volume, self.version, self.first_slice, self.last_slice, self.slices
        )
    }
}

/// The tapes holding a `range` of each unit's current versions, per unit
/// name, in version and slice order: the same population as
/// [`copies_rows`]' tape list (a current version, an in-service volume, a
/// unit `audit` judges: active, tape-only or missing), each with the run of slices its range
/// `written` (#478; `volume-format-v3.md` §5.3). `report copies` prints them
/// under the unit, so a tape in the list that holds only part of a version
/// says which part.
pub(crate) fn range_holdings_by_unit(
    conn: &Connection,
    unit_filter: Option<&str>,
) -> Result<std::collections::BTreeMap<String, Vec<RangeHolding>>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT u.name, v.label, s.version, MIN(sl.slice_number), MAX(sl.slice_number),
                (SELECT COUNT(*) FROM stage_slices al WHERE al.stage_set_id = w.stage_set_id)
         FROM units u
         JOIN snapshots s ON s.unit_id = u.id AND s.status = 'current'
         JOIN stage_sets ss ON ss.snapshot_id = s.id
         JOIN writes w ON w.stage_set_id = ss.id AND w.status = 'range'
         JOIN volumes v ON v.id = w.volume_id
         JOIN write_positions wp ON wp.write_id = w.id AND wp.status = 'written'
         JOIN stage_slices sl ON sl.id = wp.stage_slice_id
         WHERE {judged} AND {in_service}
           AND (?1 IS NULL OR u.name = ?1)
         GROUP BY w.id
         ORDER BY u.name, s.version, MIN(sl.slice_number), v.label",
        judged = judged_unit_status("u"),
        in_service = crate::policy::coverage::in_service("v"),
    ))?;
    let mut out: std::collections::BTreeMap<String, Vec<RangeHolding>> = Default::default();
    for row in stmt.query_map(rusqlite::params![unit_filter], |r| {
        Ok((
            r.get::<_, String>(0)?,
            RangeHolding {
                volume: r.get(1)?,
                version: r.get(2)?,
                first_slice: r.get(3)?,
                last_slice: r.get(4)?,
                slices: r.get(5)?,
            },
        ))
    })? {
        let (unit, holding) = row?;
        out.entry(unit).or_default().push(holding);
    }
    Ok(out)
}

/// The table-only `*` rendering for `report copies`' volume list (issue
/// #236 finding 2 follow-up). Takes the two CLEAN, comma-separated lists
/// `copies_rows` returns (`volumes`, `volumes_not_eligible`) and produces
/// the marked display string -- `*` is applied here, in the renderer,
/// never baked into the raw fact `--json` emits (that would reintroduce
/// the exact #205/finding-5 defect: a display annotation smuggled into a
/// value a machine consumer parses as data).
fn mark_ineligible_volumes(vols: &str, not_eligible: &str) -> String {
    if vols.is_empty() {
        return vols.to_string();
    }
    let not_eligible: std::collections::HashSet<&str> = not_eligible.split(',').collect();
    vols.split(',')
        .map(|label| {
            if not_eligible.contains(label) {
                format!("{label}*")
            } else {
                label.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn report_copies(conn: &Connection, unit_filter: Option<&str>, json_output: bool) -> Result<()> {
    require_known_unit(conn, unit_filter)?;
    let rows = copies_rows(conn, unit_filter)?;
    let gaps = escrow_gaps_by_unit(conn, unit_filter)?;
    let ranges = range_holdings_by_unit(conn, unit_filter)?;

    if json_output {
        let json: Vec<serde_json::Value> = rows
            .iter()
            .map(|(name, copies, locs, vols, deposits, not_eligible)| {
                let no_escrow = gaps.get(name).cloned().unwrap_or_default();
                let held_as_ranges = ranges.get(name).cloned().unwrap_or_default();
                serde_json::json!({"unit": name, "copies": copies, "locations": locs,
                                   "volumes": vols, "warehouse_deposits": deposits,
                                   // Issue #236 finding 2 follow-up: additive,
                                   // never folded into "volumes" as a marker --
                                   // a raw fact carries no display annotation
                                   // (the finding-5 rule, applied here too).
                                   "volumes_not_eligible": not_eligible,
                                   "volumes_without_escrow": no_escrow,
                                   // #478: additive; each tape of the list
                                   // that holds a range, with its run.
                                   "ranges": held_as_ranges})
            })
            .collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else {
        for (name, copies, locs, vols, deposits, not_eligible) in &rows {
            // The COUNT and the LIST answer different questions, and since
            // issue #153 they can legitimately disagree: `copies` is how
            // many copies the unit's THINNEST current version has (ADR-0012
            // — a unit is as covered as its least-covered live version),
            // while the list is every tape carrying any version of it, i.e.
            // what an operator would go and fetch. Printing a bare `[...]`
            // beside the number read as an enumeration OF that number, so a
            // unit with two singly-copied versions rendered as
            // "1 copies ... [L6-0001,L6-0002]" — self-contradicting at a
            // glance. The list is labelled for what it is.
            //
            // Issue #236 finding 2: the label promises "any version", so the
            // query behind it (`copies_rows`) uses the same `in_service`
            // predicate `policy::escrow`'s coverage line below uses for the
            // SAME volume, not the narrower `eligible` (sealed-only) this
            // used to filter through. A label marked `*` in the TABLE ONLY
            // (`mark_ineligible_volumes`) is in the list but not currently
            // ADR-0004-eligible (not sealed), so it does not count toward
            // `copies` above -- called out once, after the list, rather
            // than silently dropped or baked into the raw `--json` value.
            let vols_str = vols.as_deref().unwrap_or("-");
            let marked = not_eligible
                .as_deref()
                .map(|ne| mark_ineligible_volumes(vols_str, ne))
                .unwrap_or_else(|| vols_str.to_string());
            println!(
                "  {name}: {copies} {}{}, {locs} {} [tapes holding any version: {}]{}",
                if *copies == 1 { "copy" } else { "copies" },
                warehouse_note(*deposits),
                if *locs == 1 { "location" } else { "locations" },
                marked,
                if not_eligible.is_some() {
                    " (* not sealed -- does not count toward copies)"
                } else {
                    ""
                }
            );
            // #478: a tape in the list that holds only a range of a
            // version says which slices, so "tapes holding any version" is
            // not read as that many whole copies.
            if let Some(held) = ranges.get(name) {
                println!(
                    "      ranges: {}",
                    held.iter()
                        .map(RangeHolding::describe)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            // A copy the current escrow key cannot open still counts as a
            // copy — it is real data on a real cartridge — so this is a note
            // beside the count, never a deduction from it. Silently lowering
            // the number would make an archive look less safe than it is;
            // omitting the note makes it look more recoverable than it is.
            if let Some(labels) = gaps.get(name) {
                if !labels.is_empty() {
                    println!(
                        "      escrow: NO on {} — the current escrow key cannot recover {}",
                        labels.join(", "),
                        if labels.len() == 1 { "it" } else { "them" }
                    );
                }
            }
        }
    }
    Ok(())
}

/// Volume labels per unit that the CURRENT escrow recipient cannot recover.
///
/// Routes through `policy::escrow::stage_set_coverage`, the same query
/// `audit`'s `escrow_coverage` check and `catalog locate` use (architecture
/// review C1), so `report copies`, `catalog locate` and `audit` cannot
/// disagree about a volume.
fn escrow_gaps_by_unit(
    conn: &Connection,
    unit_filter: Option<&str>,
) -> Result<std::collections::HashMap<String, Vec<String>>> {
    let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
    let Some(escrow) = crate::db::queries::escrow_public_key(conn)? else {
        return Ok(out); // nothing registered; nothing to compare against
    };

    // The query (which stage sets, on which volumes, with what recorded
    // recipient list) lives in `policy::escrow` so this report, `audit` and
    // `catalog locate` cannot disagree about a volume.
    let scope = match unit_filter {
        Some(name) => match crate::db::queries::get_unit_by_name(conn, name)? {
            Some(unit) => crate::policy::escrow::Scope::Unit(unit.id),
            None => return Ok(out), // no such unit; nothing to report
        },
        None => crate::policy::escrow::Scope::AllUnits,
    };
    let rows = crate::policy::escrow::stage_set_coverage(conn, scope, &escrow)?;

    for row in rows {
        // Unknown (rebuilt, #137) is listed too: it is not covered, and
        // this report answers "which volumes can the escrow key not open".
        if !matches!(row.coverage, crate::policy::escrow::Coverage::Covered) {
            let label = row.volume_label.unwrap_or_default();
            let labels = out.entry(row.unit_name).or_default();
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
    }
    Ok(out)
}

/// Per-unit `(name, copies, locations, warehouse_deposits)` rows behind
/// `report tape-only`, split out from the printing for the same
/// testability reason as [`copies_rows`] and [`fire_risk_rows`].
///
/// Tape-only is where the deposit distinction bites hardest: the source
/// directory is gone, so the copies listed here are all that exists. See
/// [`FireRiskRow`] for why the deposit count is reported separately.
pub(crate) type TapeOnlyRow = (String, i64, i64, i64);

pub(crate) fn tape_only_rows(
    conn: &Connection,
    unit_filter: Option<&str>,
) -> Result<Vec<TapeOnlyRow>> {
    // Same shared deposit-aware expressions as `report_fire_risk` and
    // `copies_rows` (issues #89 and #73): ADR-0004 eligibility re-checked
    // at use time, ADR-0006 warehouse deposits counted, one expression for
    // every surface so they cannot disagree.
    let scope = crate::policy::coverage::CoverageQuery::current_unit("u.id");
    let mut sql = format!(
        "SELECT u.name,
                {} as copies,
                {} as locations,
                {} as deposits
         FROM units u
         WHERE u.status = 'tape_only'",
        crate::policy::coverage::copy_count_expr(&scope),
        crate::policy::coverage::location_count_expr(&scope),
        crate::policy::coverage::deposit_count_expr(&scope),
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(name) = unit_filter {
        sql.push_str(" AND u.name = ?");
        param_values.push(Box::new(name.to_string()));
    }
    sql.push_str(" ORDER BY u.name");

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<TapeOnlyRow> = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn report_tape_only(conn: &Connection, unit_filter: Option<&str>, json_output: bool) -> Result<()> {
    require_known_unit(conn, unit_filter)?;
    let rows = tape_only_rows(conn, unit_filter)?;

    if json_output {
        let json: Vec<serde_json::Value> = rows
            .iter()
            .map(|(name, copies, locs, deposits)| {
                serde_json::json!({"unit": name, "copies": copies,
                 "locations": locs, "warehouse_deposits": deposits})
            })
            .collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else if rows.is_empty() {
        println!("no tape-only units");
    } else {
        println!("tape-only units:");
        for (name, copies, locs, deposits) in &rows {
            println!(
                "  {name}: {}{}, {}",
                crate::render::plural(*copies, "copy", "copies"),
                warehouse_note(*deposits),
                crate::render::plural(*locs, "location", "locations"),
            );
        }
    }
    Ok(())
}

/// One unit's dirty-scan row, split out from `report_dirty`'s printing so
/// the computed result is directly assertable in tests without capturing
/// stdout.
pub(crate) struct DirtyRow {
    pub(crate) name: String,
    pub(crate) state: &'static str, // "clean" | "new" | "unstaged" | "dirty" | "unreadable"
    pub(crate) added: Vec<String>,
    pub(crate) removed: Vec<String>,
    pub(crate) modified: Vec<String>,
    /// Set only when `state == "unreadable"` (issue #263): why
    /// `fingerprint::classify`'s walk failed for this unit — a dotfile
    /// present but not valid TOML, or one `deny_unknown_fields` now
    /// refuses (`[excludes] pattern` singular, an unrecognized `[policy]`
    /// key, a misspelled top-level table). `audit`'s `check_dirty` turns
    /// this into a named violation instead of the unit silently vanishing
    /// from the scan.
    pub(crate) error: Option<String>,
}

/// The scan behind `report dirty`: reuses `fingerprint::classify` — the
/// same scan `unit info --dirty` and `mark-tape-only`'s guard use — over
/// every `active` unit (mirroring `pending_units_for_collection`'s own
/// scope: `missing`/`tape_only`/`retired` units have no live directory this
/// scan should second-guess), optionally narrowed to one unit by name.
/// `global_excludes` is `config.defaults.global_excludes` (issue #49),
/// kept in lockstep with those other callers.
///
/// Issue #263: `classify` can now fail per-unit (a dotfile present but
/// unparseable propagates instead of silently degrading — see
/// `staging::exclude::dotfile_patterns`). This function is shared by
/// `report dirty` (informational) AND `audit`'s `collect_findings`, which
/// is documented there as advisory and MUST NOT abort the whole run over
/// one unit's bad dotfile (that invariant predates this issue and is not
/// renegotiable here) — so a per-unit failure is recorded as an
/// `"unreadable"` row, never propagated with `?`, exactly mirroring how
/// `collect_findings` already treats a per-unit `policy::resolve` failure.
pub(crate) fn dirty_rows(
    conn: &Connection,
    unit_filter: Option<&str>,
    global_excludes: &[String],
) -> Result<Vec<DirtyRow>> {
    use crate::collection::fingerprint::{self, PendingReason};

    // In-memory name filter (same pattern `unit list --tag` already uses)
    // rather than a second SQL path — `queries::list_units` is the one
    // place "active units" is derived from.
    let mut units = queries::list_units(conn, None, Some("active"))?;
    if let Some(name) = unit_filter {
        units.retain(|u| u.name == name);
    }

    let mut rows = Vec::with_capacity(units.len());
    for unit in &units {
        let (state, changes, error) = match fingerprint::classify(conn, unit, global_excludes) {
            Ok(None) => ("clean", fingerprint::FingerprintDiff::default(), None),
            Ok(Some(p)) if p.reason == PendingReason::New => {
                ("new", fingerprint::FingerprintDiff::default(), None)
            }
            Ok(Some(p)) if p.reason == PendingReason::Unstaged => {
                ("unstaged", fingerprint::FingerprintDiff::default(), None)
            }
            Ok(Some(p)) => ("dirty", p.changes, None),
            Err(e) => (
                "unreadable",
                fingerprint::FingerprintDiff::default(),
                Some(e.to_string()),
            ),
        };
        rows.push(DirtyRow {
            name: unit.name.clone(),
            state,
            added: changes.added,
            removed: changes.removed,
            modified: changes.modified,
            error,
        });
    }
    Ok(rows)
}

/// A [`DirtyRow::state`] as `report dirty --json` spells it: CONTEXT.md's
/// "Never Archived" is `never_archived` (ADR-0012 items 208 and 212), never
/// "new". The row keeps `"new"`: `status` sorts its home screen by it.
fn dirty_state_json(state: &str) -> &str {
    match state {
        "new" => "never_archived",
        other => other,
    }
}

/// `report dirty --json`: one object per unit, an array.
fn dirty_json(rows: &[DirtyRow]) -> serde_json::Value {
    rows.iter()
        .map(|r| {
            serde_json::json!({
                "unit": r.name, "state": dirty_state_json(r.state),
                "added": r.added, "removed": r.removed, "modified": r.modified,
                "error": r.error,
            })
        })
        .collect()
}

fn report_dirty(
    conn: &Connection,
    unit_filter: Option<&str>,
    json_output: bool,
    global_excludes: &[String],
) -> Result<()> {
    require_known_unit(conn, unit_filter)?;
    let rows = dirty_rows(conn, unit_filter, global_excludes)?;

    if json_output {
        crate::render::print_json(&dirty_json(&rows));
    } else if rows.is_empty() {
        println!("no active units");
    } else {
        let dirty_count = rows.iter().filter(|r| r.state == "dirty").count();
        println!(
            "dirty scan: {dirty_count} of {} dirty",
            crate::render::plural(rows.len() as i64, "active unit", "active units")
        );
        for r in &rows {
            match r.state {
                "clean" => println!("  {}: clean", r.name),
                // CONTEXT.md: "Never Archived", never "new" (ADR-0012 item
                // 208), here and in the JSON (`dirty_state_json`).
                "new" => println!("  {}: never archived", r.name),
                "unstaged" => println!(
                    "  {}: its newest version was never staged (the source matches it)",
                    r.name
                ),
                "unreadable" => println!(
                    "  {}: UNREADABLE — dirty scan could not run ({})",
                    r.name,
                    r.error.as_deref().unwrap_or("unknown error")
                ),
                _ => println!(
                    "  {}: dirty ({} added, {} removed, {} modified)",
                    r.name,
                    r.added.len(),
                    r.removed.len(),
                    r.modified.len(),
                ),
            }
        }
    }
    Ok(())
}

/// One row of `report verify-status`: one volume's verification session —
/// or, issue #293, the volume itself with no session at all. `outcome` is
/// the never-verified discriminator: it is NOT NULL on every real session
/// (schema default `'in_progress'`), so `None` here can only come from the
/// LEFT JOIN finding no session row.
///
/// `(label, verify_type, outcome, completed_at, checked, passed, failed,
/// started_at, write_lbp, write_lbp_note)` — each later column appended last
/// (`started_at` by issue #392, the volume's write check by #388) so every
/// older index is unchanged.
type VerifyStatusRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The query behind `report verify-status`, split out from the printing
/// (the same split `dirty_rows`/`report_dirty` use) so the FROM/JOIN shape
/// and the ordering can be asserted on directly rather than through
/// captured stdout.
fn verify_status_rows(
    conn: &Connection,
    volume_filter: Option<&str>,
) -> Result<Vec<VerifyStatusRow>> {
    // Issue #293: drive FROM volumes with a LEFT JOIN, not FROM
    // verification_sessions with an INNER JOIN. A volume with zero sessions
    // must still appear — that is the never-verified case this report
    // exists to surface — so it cannot be excluded by requiring a session
    // row to exist.
    //
    // Multiplicity: a volume with several sessions still produces one row
    // per session (unchanged from before) — the LEFT JOIN only adds the
    // single synthetic NULL-session row for a volume with none. This is a
    // deliberate choice, not an oversight: collapsing to one row per volume
    // would hide exactly the history (repeated failures, improving trend)
    // this report is for.
    let mut sql = String::from(
        "SELECT v.label, vs.verify_type, vs.outcome, vs.completed_at,
                vs.slices_checked, vs.slices_passed, vs.slices_failed, vs.started_at,
                v.write_lbp, v.write_lbp_note
         FROM volumes v
         LEFT JOIN verification_sessions vs ON vs.volume_id = v.id
         WHERE 1=1",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(label) = volume_filter {
        sql.push_str(" AND v.label = ?");
        param_values.push(Box::new(label.to_string()));
    } else {
        // Issue #336: the fleet-wide listing synthesises a "never verified"
        // line only for a volume that holds bytes a verify could check --
        // not for an erased, retired, missing, blank or merely initialized
        // one, which would otherwise sort to the TOP of "what to verify
        // next". A volume WITH sessions keeps every row whatever its status
        // now (its history is the report's point), and `--volume L` shows
        // the named volume regardless: the operator asked for it.
        sql.push_str(&format!(
            " AND (vs.id IS NOT NULL OR {})",
            crate::policy::coverage::holds_bytes_to_verify("v")
        ));
    }
    // Oldest evidence first (docs/operator-guide.md: "verification recency,
    // oldest first"), never-verified first of all: a NULL `completed_at` is
    // the oldest possible evidence, not the newest, so the leading
    // `(completed_at IS NOT NULL)` key sorts every NULL row ahead of every
    // real timestamp, and `completed_at ASC` then orders the real
    // timestamps oldest-first behind them. `v.label` breaks ties
    // deterministically: several never-verified volumes all share a NULL
    // `completed_at`, and a report an operator reads twice must not
    // reorder itself between runs.
    //
    // A completed FULL readback is dated by its START (ADR-0012 2026-10-07
    // item 30, `policy::evidence::full_readback_date`): a continued one
    // started at its oldest checkpoint, when some of its files were last
    // read, so it is older evidence than its completion says. Every other
    // row keeps its completion: a quick readback is no evidence at any date.
    sql.push_str(&format!(
        " ORDER BY (vs.completed_at IS NOT NULL) ASC,
                   CASE WHEN vs.verify_type = 'full' THEN {dated} ELSE vs.completed_at END ASC,
                   v.label ASC",
        dated = crate::policy::evidence::full_readback_date("vs"),
    ));

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<VerifyStatusRow> = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The `--json` element for one `VerifyStatusRow` (issue #293): carries
/// `never_verified` as its own explicit field rather than leaving a
/// consumer to infer it from `outcome`/`completed` being null — the whole
/// point of this fix is that the never-verified case must not depend on
/// omission to be recognized.
/// The human line for one `report verify-status` row.
///
/// Split out from the print loop for the same reason `verify_status_rows`
/// was: so the *words* an operator reads can be asserted directly. #293's
/// acceptance is that a never-verified volume is MARKED as such, not merely
/// present — a claim about this text, which nothing could check while it
/// existed only inside a `println!`. Three operator-facing strings in this
/// repo have already outlived the behaviour they described (#209, #274,
/// #281), so a string an acceptance criterion names gets a test.
fn verify_status_row_text(row: &VerifyStatusRow) -> String {
    let (label, vtype, outcome, completed, checked, passed, failed, started, lbp, note) = row;
    let write_check = write_check_words(lbp.as_deref(), note.as_deref());
    if outcome.is_none() {
        // The line that tells the operator what to verify next — spelled
        // out, not left as an empty column to interpret.
        return format!("  {label}: never verified (write check: {write_check})");
    }
    // Both ends, each named (issue #392): `volume info` printed the start
    // and this the completion, unlabelled, so one verify showed two times.
    format!(
        "  {label}: {} {}, started {}, completed {} ({}/{}/{} checked/passed/failed); write \
         check: {write_check}",
        vtype.as_deref().unwrap_or("?"),
        outcome.as_deref().unwrap_or("?"),
        started
            .as_deref()
            .map_or_else(|| "?".to_string(), crate::render::table_time),
        completed
            .as_deref()
            .map_or_else(|| "(not completed)".to_string(), crate::render::table_time),
        checked.unwrap_or(0),
        passed.unwrap_or(0),
        failed.unwrap_or(0),
    )
}

/// Whether the drive checked the volume's write with Logical Block
/// Protection (#388, `volumes.write_lbp`; ADR-0012 item 165), in a row's
/// few words, with the reason (`write_lbp_note`) when it did not check all
/// of it, as `volume info` gives it. Not recorded (written before tapectl
/// 1.7.2, or rebuilt from tape) is never "no LBP".
fn write_check_words(write_lbp: Option<&str>, note: Option<&str>) -> String {
    let why = note.unwrap_or("no reason recorded");
    match write_lbp {
        Some("on") => "LBP".into(),
        Some("off") => format!("no LBP ({why})"),
        Some("mixed") => format!("LBP on part ({why})"),
        _ => "not recorded".into(),
    }
}

fn verify_status_row_json(row: &VerifyStatusRow) -> serde_json::Value {
    let (label, vtype, outcome, completed, checked, passed, failed, started, lbp, note) = row;
    // Times in RFC 3339 with `Z` (ADR-0012 item 212); first-run's sealed
    // re-entry takes the latest `completed`, which sorts the same.
    serde_json::json!({
        "volume": label,
        "never_verified": outcome.is_none(),
        "type": vtype,
        "outcome": outcome,
        "started": started.as_deref().map(crate::render::json_time),
        "completed": completed.as_deref().map(crate::render::json_time),
        "checked": checked,
        "passed": passed,
        "failed": failed,
        "write_lbp": lbp,
        "write_lbp_note": note
    })
}

/// `report verify-status --json`: the rows, with `no_full_verify` on each
/// and the latest failure's positions on the session it belongs to.
fn verify_status_json(
    rows: &[VerifyStatusRow],
    latest_failure: Option<&LatestFailure>,
    unverified: &[String],
) -> serde_json::Value {
    let mut json: Vec<serde_json::Value> = rows.iter().map(verify_status_row_json).collect();
    // The top level stays the ARRAY it has always been — a consumer that
    // iterates it keeps working — and the detail rides on each element
    // of it, attached to the session it belongs to.
    for row in json.iter_mut() {
        let named = row
            .get("volume")
            .and_then(|v| v.as_str())
            .is_some_and(|label| unverified.iter().any(|u| u == label));
        row["no_full_verify"] = serde_json::json!(named);
    }
    if let Some(failure) = latest_failure {
        // `completed` is rendered (RFC 3339), so the failure's stored
        // time is rendered the same way before they are compared.
        let failed_at = failure
            .completed_at
            .as_deref()
            .map(crate::render::json_time);
        for row in json.iter_mut() {
            let is_the_one = row.get("volume").and_then(|v| v.as_str()) == Some(&failure.label)
                && row.get("completed").and_then(|v| v.as_str()) == failed_at.as_deref();
            if is_the_one {
                row["failing_positions"] = serde_json::json!(failure
                    .failures
                    .iter()
                    .map(|f| serde_json::json!({
                        "position": f.position,
                        "result": f.result,
                        "notes": f.notes,
                    }))
                    .collect::<Vec<_>>());
            }
        }
    }
    serde_json::Value::Array(json)
}

fn report_verify_status(
    conn: &Connection,
    volume_filter: Option<&str>,
    json_output: bool,
) -> Result<()> {
    require_known_volume(conn, volume_filter)?;
    let rows = verify_status_rows(conn, volume_filter)?;

    // Issue #142: the aggregate above says HOW MANY slices failed and never
    // which. `verification_results` now knows, so the most recent failed
    // session — the one an operator is actually acting on — names them.
    let latest_failure = latest_failed_session(conn, volume_filter)?;
    // Issue #387: every volume that counts as a copy with no passed FULL
    // readback recorded — the same query `audit`'s `no_full_verify` uses.
    let unverified = crate::policy::evidence::sealed_without_full_verify(conn, volume_filter)?;

    if json_output {
        crate::render::print_json(&verify_status_json(
            &rows,
            latest_failure.as_ref(),
            &unverified,
        ));
    } else if rows.is_empty() {
        // Now driven FROM volumes (issue #293), this fires only when no
        // volume matches at all (an empty catalog: a `--volume` label with
        // no such volume is refused above, ADR-0012 item 212) — never merely
        // because none has been verified, since a never-verified volume
        // produces a row of its own and no longer hides behind this message.
        println!("no volumes found");
    } else {
        for row in &rows {
            println!("{}", verify_status_row_text(row));
        }
        if let Some(failure) = &latest_failure {
            println!(
                "\n  most recent failure — {} at {}:",
                failure.label,
                failure
                    .completed_at
                    .as_deref()
                    .map_or_else(|| "?".to_string(), crate::render::table_time)
            );
            if failure.failures.is_empty() {
                // Honest about the gap rather than silent: a failure at a
                // metadata position (seal marker, front index, an envelope)
                // has no `write_positions` cursor row to hang a
                // `verification_results` row on, so the session knows the
                // count and this table cannot name it. `volume verify
                // --json` prints the full evidence.
                println!(
                    "    no per-slice detail recorded — the failure was at a metadata \
                     position, or was recorded by an older tapectl. Re-run `volume verify --json` for \
                     the full chain-walk evidence."
                );
            }
            for f in &failure.failures {
                println!("    position {}: {} — {}", f.position, f.result, f.notes);
            }
        }
        if let Some(text) = no_full_verify_text(&unverified) {
            println!("\n{text}");
        }
    }
    Ok(())
}

/// The block `report verify-status` ends with when a sealed volume has no
/// full readback recorded (issue #387, ADR-0012 2026-10-06 item 1): a
/// write's confirm is quick by default, so its rows above say `quick
/// passed` and nothing else would tell the operator the bytes were never
/// read back. `None` when there is nothing to name.
fn no_full_verify_text(labels: &[String]) -> Option<String> {
    if labels.is_empty() {
        return None;
    }
    let mut out = String::from(
        "  sealed with no full readback recorded — run `tapectl volume verify <label>`:",
    );
    for label in labels {
        out.push_str(&format!("\n    {label}"));
    }
    Some(out)
}

/// One recorded per-slice verification failure.
struct VerificationFailure {
    position: String,
    result: String,
    notes: String,
}

/// The most recent FAILED verification session, with whatever per-slice
/// detail `verification_results` holds for it (issue #142).
struct LatestFailure {
    label: String,
    completed_at: Option<String>,
    failures: Vec<VerificationFailure>,
}

fn latest_failed_session(
    conn: &Connection,
    volume_filter: Option<&str>,
) -> Result<Option<LatestFailure>> {
    let mut sql = String::from(
        "SELECT vs.id, v.label, vs.completed_at
         FROM verification_sessions vs
         JOIN volumes v ON v.id = vs.volume_id
         WHERE vs.outcome = 'failed'",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(label) = volume_filter {
        sql.push_str(" AND v.label = ?");
        param_values.push(Box::new(label.to_string()));
    }
    // `id` breaks the tie: `completed_at` is second-resolution, so two
    // sessions in one second would otherwise order arbitrarily.
    sql.push_str(" ORDER BY vs.completed_at DESC, vs.id DESC LIMIT 1");

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let session: Option<(i64, String, Option<String>)> = conn
        .query_row(&sql, params_ref.as_slice(), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let Some((session_id, label, completed_at)) = session else {
        return Ok(None);
    };

    let mut stmt = conn.prepare(
        "SELECT wp.position, vr.result, COALESCE(vr.notes, '')
         FROM verification_results vr
         JOIN write_positions wp ON wp.id = vr.write_position_id
         WHERE vr.session_id = ?1
         ORDER BY CAST(wp.position AS INTEGER)",
    )?;
    let failures: Vec<VerificationFailure> = stmt
        .query_map([session_id], |row| {
            Ok(VerificationFailure {
                position: row.get(0)?,
                result: row.get(1)?,
                notes: row.get(2)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(Some(LatestFailure {
        label,
        completed_at,
        failures,
    }))
}

/// One `health_logs` reading as `report health` shows it.
///
/// `volume` is `Option` from migration 021 (ADR-0013 §3): a drive-only
/// reading has no volume, and the report must still show it.
/// `drive_serial`/`cartridge_barcode` come through the reading's contact
/// (`contact_id -> cartridge_contacts -> drives / cartridges`) and are
/// `None` whenever that chain does not reach them — a pre-021 row has no
/// contact, a pre-019 contact has no drive, a contact with an
/// unidentified cartridge has no barcode. `None` is "not recorded", never a
/// guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HealthRow {
    pub(crate) volume: Option<String>,
    pub(crate) operation: Option<String>,
    pub(crate) logged_at: String,
    pub(crate) bytes: Option<i64>,
    pub(crate) corrected: Option<i64>,
    pub(crate) uncorrected: Option<i64>,
    /// tape_alerts (issue #107). `Option` is the whole point: rows written
    /// before migration 009 genuinely do not know, and rendering that as 0
    /// would assert the drive reported no alerts when nothing was recorded.
    pub(crate) tape_alerts: Option<i64>,
    /// raw_log (issue #120): re-parsed on read via
    /// `HealthCounters::from_raw_log` to surface the ECC parameters that
    /// `total_corrected` alone can miss on some drives (see
    /// `src/tape/health.rs` module doc). `None`/empty means an older row —
    /// the derived fields render as "n/a". A blob missing page 0x02 or 0x03
    /// (a partial collection) derives them as unrecorded: "-" (issue #322).
    pub(crate) raw_log: Option<String>,
    pub(crate) drive_serial: Option<String>,
    pub(crate) cartridge_barcode: Option<String>,
}

/// The query behind `report health`, split from the printing (the
/// `verify_status_rows` pattern) so the FROM/JOIN shape is assertable.
///
/// Driven FROM `health_logs` with LEFT JOINs throughout. It was an INNER
/// JOIN to `volumes`, which was correct only while `volume_id` was NOT
/// NULL: from migration 021 a drive-only reading has no volume, and an
/// INNER JOIN would drop it silently — captured and invisible, #293's
/// defect in a second report (ADR-0013 §3 assigns that fix to 021's
/// author). The contact/drive/cartridge joins are LEFT for the same reason:
/// every link in that chain is nullable, and a reading must never vanish
/// because its attribution is unknown.
///
/// A `--volume` filter still narrows to that volume's readings, which by
/// definition excludes the drive-only ones.
pub(crate) fn health_rows(
    conn: &Connection,
    volume_filter: Option<&str>,
) -> Result<Vec<HealthRow>> {
    let mut sql = String::from(
        "SELECT v.label, h.operation, h.logged_at, h.total_bytes,
                h.total_corrected, h.total_uncorrected, h.tape_alerts, h.raw_log,
                d.serial, c.barcode
         FROM health_logs h
         LEFT JOIN volumes v ON v.id = h.volume_id
         LEFT JOIN cartridge_contacts cc ON cc.id = h.contact_id
         LEFT JOIN drives d ON d.id = cc.drive_id
         LEFT JOIN cartridges c ON c.id = cc.cartridge_id
         WHERE 1=1",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(label) = volume_filter {
        sql.push_str(" AND v.label = ?");
        param_values.push(Box::new(label.to_string()));
    }
    // `id` breaks the tie: `logged_at` is second-resolution.
    sql.push_str(" ORDER BY h.logged_at DESC, h.id DESC LIMIT 50");

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok(HealthRow {
                volume: row.get(0)?,
                operation: row.get(1)?,
                logged_at: row.get(2)?,
                bytes: row.get(3)?,
                corrected: row.get(4)?,
                uncorrected: row.get(5)?,
                tape_alerts: row.get(6)?,
                raw_log: row.get(7)?,
                drive_serial: row.get(8)?,
                cartridge_barcode: row.get(9)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// `report health --json`'s `readings`: one object per reading. Additive-key rule: every
/// key that existed keeps its name and meaning; `volume` may now be `null`
/// (a drive-only reading, migration 021), and `drive_serial` /
/// `cartridge_barcode` are new and `null` whenever not recorded.
pub(crate) fn health_json(rows: &[HealthRow]) -> serde_json::Value {
    serde_json::Value::Array(
        rows.iter()
            .map(|r| {
                let derived = derive_trending_counters(r.raw_log.as_deref());
                serde_json::json!({
                    "volume": r.volume,
                    "operation": r.operation,
                    "at": crate::render::json_time(&r.logged_at),
                    "bytes": r.bytes,
                    "corrected": r.corrected,
                    "uncorrected": r.uncorrected,
                    "tape_alerts": r.tape_alerts,
                    // New (issue #120), additive: the existing "corrected" key is
                    // untouched (still `total_corrected`, in case anything parses
                    // it) — these two are `null` when raw_log is absent/empty,
                    // same convention as "tape_alerts" above.
                    // `null` too when a page the figure sums was not read
                    // in that contact (issue #322) — never a partial sum.
                    "corrected_no_delay": derived.as_ref().and_then(|h| h.corrected_no_delay),
                    "ecc_invocations": derived.as_ref().and_then(|h| h.correction_algorithm_invocations),
                    // New (issue #296), additive: which drive and which
                    // cartridge, through the reading's contact.
                    "drive_serial": r.drive_serial,
                    "cartridge_barcode": r.cartridge_barcode,
                })
            })
            .collect(),
    )
}

fn report_health(
    conn: &Connection,
    config: &Config,
    volume_filter: Option<&str>,
    json_output: bool,
) -> Result<()> {
    require_known_volume(conn, volume_filter)?;
    let rows = health_rows(conn, volume_filter)?;
    if json_output {
        let factor = config.health().read_error_rise_factor;
        crate::render::print_json(&report_health_json(conn, &rows, factor, volume_filter)?);
        return Ok(());
    }
    // Issue #340: before the listing, whatever `--volume` says and however
    // many readings there are, every non-zero TapeAlert ever journalled.
    for line in tape_alert_block(&tape_alert_sightings(conn)?) {
        println!("{line}");
    }
    // Issue #421: each cartridge's corrected read errors per GiB, verify
    // over verify, with a rise past the factor flagged.
    for line in read_error_trend_block(conn, config.health().read_error_rise_factor)? {
        println!("{line}");
    }
    // Issue #430: each drive's last cleaning, and each cleaning cartridge's
    // recorded uses against its rated life. Fleet-wide like the two blocks
    // above, and absent until a cleaning cartridge is registered or a
    // cleaning recorded.
    for line in crate::tape::cleaning::block(conn)? {
        println!("{line}");
    }
    // Issue #439: each write's feed ratio, those above the threshold first
    // (ADR-0012 item 170: the cause each names is the drive's). Unlike the two
    // fleet-wide blocks above (a TapeAlert or a rising cartridge must not be
    // hidden by a filter), this one is about writes, so `--volume` narrows it.
    for line in feed_ratio_block(&feed_ratio_rows(conn, volume_filter)?) {
        println!("{line}");
    }
    if rows.is_empty() {
        println!("no health logs recorded");
    } else {
        for r in &rows {
            println!(
                "{}{}",
                health_line(
                    r.volume.as_deref().unwrap_or(NO_VOLUME),
                    r.operation.as_deref(),
                    &r.logged_at,
                    r.corrected,
                    r.uncorrected,
                    r.tape_alerts,
                    r.raw_log.as_deref(),
                ),
                health_attribution(r.drive_serial.as_deref(), r.cartridge_barcode.as_deref()),
            );
        }
    }
    Ok(())
}

/// `report cartridge-health` (issue #307): every registered cartridge,
/// worst first — attention (with each reason), then never examined, then
/// clean ([`crate::tape::cartridge_health`]). No truncation: the fleet is the
/// answer to "which of my tapes is worst", and a cartridge left off it would
/// read as fine.
fn report_cartridge_health(conn: &Connection, config: &Config, json_output: bool) -> Result<()> {
    use crate::tape::cartridge_health;
    let fleet = cartridge_health::fleet(conn, config.health().read_error_rise_factor)?;
    if json_output {
        crate::render::print_json(&cartridge_health::fleet_json(&fleet));
        return Ok(());
    }
    if fleet.cartridges.is_empty() {
        println!("no cartridges registered");
    }
    for h in &fleet.cartridges {
        for line in cartridge_health::render(h) {
            println!("{line}");
        }
    }
    // Issue #307: what resolves to no cartridge is said, never dropped.
    for line in cartridge_health::render_unattributed(&fleet.unattributed) {
        println!("{line}");
    }
    Ok(())
}

/// `report health --json`: the readings ([`health_json`], each exactly as
/// before) under `readings`, and the read-error trends the text output
/// prints (issue #421) under `read_error_trends`, with the
/// `read_error_rise_factor` and `read_error_rise_floor_per_gib` (ADR-0012
/// 2026-10-07 item 7) they were judged against. An object since the
/// trends joined it: the readings used to be the whole document, a bare
/// array, which has no room for a second block. Like the text block, the
/// trends cover every cartridge whatever `--volume` says.
/// `feed_ratios` (issue #439, additive) is the text's feed-ratio block as
/// data: every recorded write's [`FeedRatioRow`], newest first, narrowed by
/// `volume_filter` (the text block puts those above the threshold first;
/// here the `verdict` says which they are, and `cause` what each names).
/// Each trend point carries `scope`, `scope_unknown` and
/// `recorded_before_fix` (issue #495, additive), and its `gib_read` is the
/// GiB the verify read, null when the point recorded none.
pub(crate) fn report_health_json(
    conn: &Connection,
    rows: &[HealthRow],
    factor: f64,
    volume_filter: Option<&str>,
) -> Result<serde_json::Value> {
    let trends: Vec<serde_json::Value> = crate::tape::read_errors::trends(conn)?
        .iter()
        .map(|t| {
            let points: Vec<serde_json::Value> = t
                .points
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "at": crate::render::json_time(&p.at),
                        "volume": p.volume,
                        "drive_serial": p.drive_serial,
                        "gib_read": p.gib_read,
                        "corrected": p.corrected,
                        "uncorrected": p.uncorrected,
                        "corrected_per_gib": p.corrected_per_gib,
                        "scope": p.scope,
                        "scope_unknown": p.scope_unknown,
                        "recorded_before_fix": p.recorded_before_fix,
                    })
                })
                .collect();
            let rising = t.rising(factor).map(|rise| {
                serde_json::json!({
                    "previous": rise.previous,
                    "newest": rise.newest,
                    "message": crate::tape::read_errors::rise_message(t, rise, factor),
                })
            });
            // T6 (item 347 Q23), additive: a rise across two drives is not
            // the cartridge's, so it is never `rising`.
            let across_drives = t.across_drives(factor).map(|a| {
                serde_json::json!({
                    "first_drive": a.first,
                    "second_drive": a.second,
                    "previous": a.rise.previous,
                    "newest": a.rise.newest,
                    "message": crate::tape::read_errors::across_drives_message(t, &a, factor),
                })
            });
            serde_json::json!({
                "cartridge": t.cartridge,
                "points": points,
                "rising": rising,
                "across_drives": across_drives,
            })
        })
        .collect();
    let mut doc = serde_json::json!({
        "readings": health_json(rows),
        "read_error_trends": trends,
        "read_error_rise_factor": factor,
        "read_error_rise_floor_per_gib": crate::tape::read_errors::RISE_FLOOR_PER_GIB,
    });
    // Issue #303, additive: every TapeAlert sighting the text prints ahead
    // of its listing, each flag by code with its class.
    doc["tape_alerts_raised"] = tape_alert_sightings(conn)?
        .iter()
        .map(tape_alert_sighting_json)
        .collect();
    // Issue #439, additive: every recorded write's feed ratio, newest
    // first (the text block lists the uneven ones first), narrowed by
    // `--volume`.
    doc["feed_ratios"] = serde_json::to_value(feed_ratio_rows(conn, volume_filter)?)
        .expect("a feed-ratio row serializes");
    // Issue #430, additive and ABSENT until the feature is used (a cleaning
    // cartridge registered or a cleaning recorded): each drive's cleanings
    // and each cleaning cartridge's uses against its rated life — the text
    // block as data. Fleet-wide, whatever `--volume` says.
    if let Some(cleanings) = crate::tape::cleaning::json(conn)? {
        doc["cleanings"] = cleanings;
    }
    Ok(doc)
}

/// `report health`'s read-error trend block (issue #421, ADR-0012
/// 2026-10-06 item 12): one line per cartridge with recorded verifies —
/// its corrected read errors per GiB, oldest to newest, and the uncorrected
/// counts — and a `RISING` line for a cartridge past `factor`
/// (`[health] read_error_rise_factor`) in one drive, or an `ACROSS TWO
/// DRIVES` line for a rise between two drives, which is not the
/// cartridge's (T6, item 347 Q23). Empty when no verify recorded any.
pub(crate) fn read_error_trend_block(conn: &Connection, factor: f64) -> Result<Vec<String>> {
    let trends = crate::tape::read_errors::trends(conn)?;
    if trends.is_empty() {
        return Ok(Vec::new());
    }
    let mut out =
        vec!["Corrected read errors per GiB, by cartridge, verify over verify:".to_string()];
    for t in &trends {
        out.push(format!("  {}: {}", t.cartridge, t.render()));
        if let Some(rise) = t.rising(factor) {
            out.push(format!(
                "    ** RISING — {} **",
                crate::tape::read_errors::rise_message(t, rise, factor)
            ));
        } else if let Some(a) = t.across_drives(factor) {
            out.push(format!(
                "    ** ACROSS TWO DRIVES — {} **",
                crate::tape::read_errors::across_drives_message(t, &a, factor)
            ));
        }
    }
    Ok(out)
}

/// How one recorded write's feed ratio was judged (issue #439), by the
/// threshold the write itself carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FeedVerdict {
    /// At or below the threshold the write was judged against.
    Streamed,
    /// Above it, and `volume write` raised its warning.
    AboveThreshold,
    /// Above it, but the writer suppressed the warning (`suppressed` says
    /// why): the figure is recorded and shown, and is not a verdict on the
    /// host.
    AboveThresholdSuppressed,
}

/// One `write_feed_ratio` event (`tape::feed_ratio`, issue #338) as `volume
/// info` and `report health` show it: the native tape a write used per data
/// byte it sent, with the verdict the write was judged by.
///
/// `ratio` and `threshold` are the row's own `details` figures, not the
/// constant in force today: the writer records the threshold "so a later
/// change to the constant does not rewrite history", and a reader that
/// re-judged by the current constant would. `native_bop_to_eod_mb` and
/// `data_bytes` are the two facts the ratio divides; `None` only on a row
/// whose `details` is missing or unreadable.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct FeedRatioRow {
    pub(crate) volume: String,
    /// When the event was recorded (`events.timestamp`, UTC). RFC 3339 with
    /// `Z` in the JSON (ADR-0012 item 212).
    #[serde(serialize_with = "serialize_json_time")]
    pub(crate) at: String,
    pub(crate) ratio: f64,
    pub(crate) threshold: f64,
    pub(crate) verdict: FeedVerdict,
    /// `details.suppressed`: why the warning was withheld, e.g.
    /// `capacity_override`. Present on every row written for a drive with a
    /// declared capacity, whatever its ratio.
    pub(crate) suppressed: Option<String>,
    pub(crate) native_bop_to_eod_mb: Option<u64>,
    pub(crate) data_bytes: Option<u64>,
    /// The drive's own wear figure beside the ratio (issue #488): HP page
    /// 0x34's tape direction changes per 100 MB written, from the same sweep.
    /// ABSENT from `--json`, not null, when there is none (not an HP drive,
    /// no page 0x34 read, or an older event whose journal row is gone).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repositions_per_100mb: Option<u32>,
    /// Where `repositions_per_100mb` came from: [`RepositionsFrom`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repositions_from: Option<RepositionsFrom>,
    /// Page 0x02's corrections across the write (ADR-0012 item 170), its
    /// `details.corrections`: the write's sweep less the previous contact's
    /// in the same load. ABSENT when the write recorded none (not known, or
    /// written before the figure was kept).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) corrections: Option<i64>,
    /// `details.corrections_per_gib`: per GiB of data sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) corrections_per_gib: Option<f64>,
    /// `details.corrections_threshold_per_gib`: the jump threshold the write
    /// was judged against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) corrections_threshold_per_gib: Option<f64>,
    /// The cause an above-threshold, unsuppressed ratio names (item 170),
    /// from the row's own figures and thresholds: `repositions` (the host),
    /// `corrections` (the drive or the cartridge) or `unattributed`. ABSENT
    /// on every other verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cause: Option<crate::tape::feed_ratio::Cause>,
}

/// A stored time as JSON says it: RFC 3339 with `Z` (ADR-0012 item 212).
fn serialize_json_time<S: serde::Serializer>(
    t: &str,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&crate::render::json_time(t))
}

/// Where a write's repositions figure was read from (issue #488).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RepositionsFrom {
    /// The event's own `details.repositions_per_100mb`, recorded by the
    /// write (`feed_ratio::assess_and_record`, since #488).
    Event,
    /// Decoded now from the page 0x34 the event's contact journalled: an
    /// event written before #488 recorded none, but its sweep kept the bytes.
    Journal,
}

/// A `write_feed_ratio` event's repositions figure (issue #488): its own
/// `details` key when the write recorded one, else HP page 0x34 decoded from
/// the journal row of the contact `details.contact_id` names — the contact
/// whose sweep the ratio itself was computed from
/// (`log_pages::journalled_hp_performance`, keyed on vendor HP). A journal
/// read that fails costs only the figure.
fn feed_ratio_repositions(
    conn: &Connection,
    details: Option<&serde_json::Value>,
) -> Option<(u32, RepositionsFrom)> {
    use crate::tape::feed_ratio::REPOSITIONS_KEY;
    let get = |k: &str| details.and_then(|d| d.get(k));
    if let Some(n) = get(REPOSITIONS_KEY)
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        return Some((n, RepositionsFrom::Event));
    }
    let contact_id = get("contact_id").and_then(serde_json::Value::as_i64)?;
    crate::tape::log_pages::journalled_hp_performance(conn, contact_id)
        .ok()
        .flatten()
        .and_then(|p| p.repositions_per_100mb)
        .map(|n| (n, RepositionsFrom::Journal))
}

/// `", repositions per 100 MB: N"`, or nothing when there is no figure —
/// so a line without one reads exactly as it did before #488.
fn repositions_clause(repositions: Option<u32>) -> String {
    repositions
        .map(|n| format!(", repositions per 100 MB: {n}"))
        .unwrap_or_default()
}

/// `", page 0x02 corrections: N (X per GiB)"` (ADR-0012 item 170), or
/// nothing when the write recorded none — so a line without the figure reads
/// as it did before.
fn corrections_clause(corrections: Option<i64>, per_gib: Option<f64>) -> String {
    match (corrections, per_gib) {
        (Some(n), Some(x)) => format!(", page 0x02 corrections: {n} ({x:.1} per GiB)"),
        (Some(n), None) => format!(", page 0x02 corrections: {n}"),
        _ => String::new(),
    }
}

/// [`corrections_clause`] from a `write_feed_ratio` event's stored details.
fn corrections_clause_of(details: Option<&str>) -> String {
    use crate::tape::feed_ratio::{CORRECTIONS_KEY, CORRECTIONS_PER_GIB_KEY};
    let d: Option<serde_json::Value> = details.and_then(|s| serde_json::from_str(s).ok());
    let get = |k: &str| d.as_ref().and_then(|d| d.get(k));
    corrections_clause(
        get(CORRECTIONS_KEY).and_then(serde_json::Value::as_i64),
        get(CORRECTIONS_PER_GIB_KEY).and_then(serde_json::Value::as_f64),
    )
}

impl FeedRatioRow {
    /// Build a row from one event's `new_value` and `details`. `None` when
    /// no finite ratio can be read from either: `details.ratio` (unrounded)
    /// first, then `new_value` (the same figure to four places). The writer
    /// always records both, so only a hand-edited row lands here.
    fn from_event(
        volume: String,
        at: String,
        new_value: Option<&str>,
        details: Option<&str>,
    ) -> Option<FeedRatioRow> {
        use crate::tape::feed_ratio::FEED_RATIO_WARN_THRESHOLD;
        let d: Option<serde_json::Value> = details.and_then(|s| serde_json::from_str(s).ok());
        let get = |k: &str| d.as_ref().and_then(|d| d.get(k));
        let ratio = get("ratio")
            .and_then(serde_json::Value::as_f64)
            .or_else(|| new_value.and_then(|v| v.trim().parse().ok()))
            .filter(|r: &f64| r.is_finite())?;
        let threshold = get("threshold")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(FEED_RATIO_WARN_THRESHOLD);
        let suppressed = get("suppressed")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let verdict = match (ratio > threshold, suppressed.is_some()) {
            (false, _) => FeedVerdict::Streamed,
            (true, false) => FeedVerdict::AboveThreshold,
            (true, true) => FeedVerdict::AboveThresholdSuppressed,
        };
        Some(FeedRatioRow {
            volume,
            at,
            ratio,
            threshold,
            verdict,
            suppressed,
            native_bop_to_eod_mb: get("native_bop_to_eod_mb").and_then(serde_json::Value::as_u64),
            data_bytes: get("data_bytes").and_then(serde_json::Value::as_u64),
            repositions_per_100mb: None,
            repositions_from: None,
            corrections: get(crate::tape::feed_ratio::CORRECTIONS_KEY)
                .and_then(serde_json::Value::as_i64),
            corrections_per_gib: get(crate::tape::feed_ratio::CORRECTIONS_PER_GIB_KEY)
                .and_then(serde_json::Value::as_f64),
            corrections_threshold_per_gib: get(crate::tape::feed_ratio::CORRECTIONS_THRESHOLD_KEY)
                .and_then(serde_json::Value::as_f64),
            cause: None,
        })
    }

    /// The cause an above-threshold, unsuppressed ratio names (ADR-0012 item
    /// 170), judged by the row's own repositions and corrections against the
    /// threshold the write recorded (today's constant for a row that recorded
    /// none). `None` on every other verdict.
    fn judged_cause(&self) -> Option<crate::tape::feed_ratio::Cause> {
        (self.verdict == FeedVerdict::AboveThreshold).then(|| {
            crate::tape::feed_ratio::judge_cause(
                self.repositions_per_100mb,
                self.corrections_per_gib,
                self.corrections_threshold_per_gib
                    .unwrap_or(crate::tape::feed_ratio::CORRECTIONS_JUMP_PER_GIB),
            )
        })
    }

    /// The verdict in words, naming the threshold the write was judged by.
    pub(crate) fn verdict_text(&self) -> String {
        let t = self.threshold;
        match self.verdict {
            FeedVerdict::Streamed => format!("streamed, within {t:.2}"),
            FeedVerdict::AboveThreshold => {
                use crate::tape::feed_ratio::Cause;
                match self.cause.unwrap_or(Cause::Unattributed) {
                    Cause::Repositions => format!(
                        "above {t:.2}: the drive was fed unevenly and spent tape repositioning — \
                         see the operator guide, \"A quiet host while the tape runs\""
                    ),
                    Cause::Corrections => format!(
                        "above {t:.2}: the drive corrected heavily, not the host — run a \
                         cleaning cartridge, and check the medium if it recurs"
                    ),
                    Cause::Unattributed => format!(
                        "above {t:.2}, no cause named: no repositions and no correction jump on \
                         record"
                    ),
                }
            }
            FeedVerdict::AboveThresholdSuppressed => format!(
                "above {t:.2}, not judged: warning suppressed ({}) — a drive that declares \
                 its own capacity reports a figure unrelated to the write",
                self.suppressed.as_deref().unwrap_or("suppressed")
            ),
        }
    }
}

/// Every recorded write's feed ratio, newest first — the one reader behind
/// `volume info` and `report health` (issue #439). Read from the
/// `write_feed_ratio` events `volume write` records
/// ([`crate::tape::feed_ratio::assess_and_record`]), which link to their
/// volume by `entity_type = 'volume'` and `entity_id`; the label comes from
/// `volumes`, so a renamed volume shows its current one.
///
/// `volume_label` narrows to one volume. A write whose drive gave no page
/// 0x0c reading recorded no event and has no row: callers that need to say
/// so ([`render_feed_ratio_lines`]) know whether the volume was ever written.
pub(crate) fn feed_ratio_rows(
    conn: &Connection,
    volume_label: Option<&str>,
) -> Result<Vec<FeedRatioRow>> {
    use crate::tape::feed_ratio::{EVENT_ACTION, EVENT_FIELD};
    let mut stmt = conn.prepare(
        "SELECT v.label, e.timestamp, e.new_value, e.details
         FROM events e
         JOIN volumes v ON v.id = e.entity_id
         WHERE e.entity_type = 'volume' AND e.action = ?1 AND e.field = ?2
           AND (?3 IS NULL OR v.label = ?3)
         ORDER BY e.timestamp DESC, e.id DESC",
    )?;
    let rows = stmt
        .query_map(
            rusqlite::params![EVENT_ACTION, EVENT_FIELD, volume_label],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(volume, at, new_value, details)| {
            let mut row =
                FeedRatioRow::from_event(volume, at, new_value.as_deref(), details.as_deref())?;
            // Issue #488: the drive's wear figure beside the ratio.
            let d: Option<serde_json::Value> = details
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            if let Some((n, from)) = feed_ratio_repositions(conn, d.as_ref()) {
                row.repositions_per_100mb = Some(n);
                row.repositions_from = Some(from);
            }
            // ADR-0012 item 170: the cause, once both figures are known.
            row.cause = row.judged_cause();
            Some(row)
        })
        .collect())
}

/// `volume info`'s feed-ratio lines: one per recorded write, under a
/// "Feed ratio:" label. A volume that has been written but has no row says
/// "not recorded" rather than saying nothing — absence has three causes
/// (the drive listed no page 0x0c, the write predates the figure, the
/// volume was rebuilt from tape) and silence reads as "fine". A volume never
/// written (`written` false) has nothing to record and prints nothing.
pub(crate) fn render_feed_ratio_lines(rows: &[FeedRatioRow], written: bool) -> String {
    const LABEL: &str = "  Feed ratio:  ";
    if rows.is_empty() {
        return if written {
            format!(
                "{LABEL}not recorded — the drive gave no page 0x0c reading for this write, \
                 or it was written before the figure was kept\n"
            )
        } else {
            String::new()
        };
    }
    let mut out = String::new();
    for (i, r) in rows.iter().enumerate() {
        let lead = if i == 0 {
            LABEL.to_string()
        } else {
            " ".repeat(LABEL.len())
        };
        out.push_str(&format!(
            "{lead}{:.4} ({}){}{}, recorded {}\n",
            r.ratio,
            r.verdict_text(),
            repositions_clause(r.repositions_per_100mb),
            corrections_clause(r.corrections, r.corrections_per_gib),
            r.at
        ));
    }
    out
}

/// `report health`'s feed-ratio block (issue #439): one line per recorded
/// write — its volume, native tape bytes per data byte sent, and the
/// verdict naming the threshold and the cause the drive's evidence names
/// (ADR-0012 item 170) — with the writes above the threshold first and
/// marked `!!`. No truncation: a starved write dropped from the
/// list would read as fine. Empty when no write recorded one.
pub(crate) fn feed_ratio_block(rows: &[FeedRatioRow]) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut out = vec![
        "Write feed ratio (native tape bytes per data byte sent), those above the threshold first:"
            .to_string(),
    ];
    let starved = |r: &&FeedRatioRow| r.verdict == FeedVerdict::AboveThreshold;
    for r in rows
        .iter()
        .filter(starved)
        .chain(rows.iter().filter(|r| !starved(r)))
    {
        out.push(format!(
            "  {}{}: {:.4} ({}){}{}, {}",
            if starved(&r) { "!! " } else { "   " },
            r.volume,
            r.ratio,
            r.verdict_text(),
            repositions_clause(r.repositions_per_100mb),
            corrections_clause(r.corrections, r.corrections_per_gib),
            crate::render::table_time(&r.at)
        ));
    }
    out
}

/// What a drive-only reading (no volume, migration 021) prints in the label
/// slot.
const NO_VOLUME: &str = "(no volume)";

/// The drive/cartridge suffix of a `report health` line (issue #296). `-`
/// is "not recorded", the same convention `alerts=-` already uses.
fn health_attribution(drive_serial: Option<&str>, cartridge_barcode: Option<&str>) -> String {
    format!(
        " drive={} cartridge={}",
        drive_serial.unwrap_or("-"),
        cartridge_barcode.unwrap_or("-")
    )
}

/// Re-derive the trending counters (issue #120) from a stored `raw_log`,
/// treating `None` and an all-whitespace/empty string the same way — both
/// mean "nothing to derive from" (an older row). A partial collection is
/// NOT this case: it derives, and a figure whose page is missing comes back
/// `None` (issue #322).
fn derive_trending_counters(raw_log: Option<&str>) -> Option<crate::tape::health::HealthCounters> {
    raw_log
        .filter(|s| !s.trim().is_empty())
        .map(crate::tape::health::HealthCounters::from_raw_log)
}

/// Render one `report health` line. Pulled out of `report_health`'s loop so
/// it can be exercised directly in tests (issue #120) without a database.
///
/// `corrected`/`uncorrected` are `total_corrected`/`total_uncorrected` as
/// stored; `corrected_no_delay`/`ecc_invocations` are derived from
/// `raw_log` on the fly and print as `n/a` when it is NULL/empty, and as `-`
/// when a page they sum was not in it (issue #322) — see the
/// module doc on `src/tape/health.rs` for why a single "corrected" number
/// isn't the whole story on every drive.
fn health_line(
    label: &str,
    operation: Option<&str>,
    logged_at: &str,
    corrected: Option<i64>,
    uncorrected: Option<i64>,
    tape_alerts: Option<i64>,
    raw_log: Option<&str>,
) -> String {
    let derived = derive_trending_counters(raw_log);
    // Two different absences, kept apart: `n/a` is "no raw_log to derive
    // from at all" (an older row); `-` is "derived, but a page this figure
    // sums was not read in that contact" (issue #322) — the same `-` a NULL
    // stored column renders as.
    let trending = |f: fn(&crate::tape::health::HealthCounters) -> Option<i64>| match &derived {
        None => "n/a".to_string(),
        Some(h) => f(h).map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
    };
    let corrected_no_delay = trending(|h| h.corrected_no_delay);
    let ecc_invocations = trending(|h| h.correction_algorithm_invocations);

    // A raised tape alert is the drive saying the medium or the head is
    // going bad. It is shouted rather than tucked in with the counters,
    // because unlike them it is actionable without a baseline or a trend.
    // "-" is not-recorded (pre-009 row); 0 is recorded-and-clean.
    let alert_note = match tape_alerts {
        Some(1) => "  ** 1 TAPE ALERT — named above, with what it asks **".to_string(),
        Some(n) if n > 1 => {
            format!("  ** {n} TAPE ALERTS — named above, with what each asks **")
        }
        _ => String::new(),
    };

    format!(
        "  {label} {}: {} — uncorrected={} corrected_total={} corrected_no_delay={} ecc_invocations={} alerts={}{}",
        operation.unwrap_or("?"),
        crate::render::table_time(logged_at),
        // NULL is "not recorded" here too (issue #317's rule): `-`, never 0.
        uncorrected
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".into()),
        corrected.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
        corrected_no_delay,
        ecc_invocations,
        tape_alerts.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
        alert_note,
    )
}

// ---- issue #340: the first non-zero TapeAlert must be seen ----
//
// Whether the HP LTO-6 clears TapeAlert (log page 0x2E) on read is
// unanswered because every 0x2E ever read — every capture, every rehearsal —
// was all-zero. No code path depends on the answer (one read per contact,
// journalled verbatim, ADR-0013). What must not happen is the first real
// flag going by unnoticed in `alerts=1` at the end of a fifty-row listing.
//
// Which source is authoritative. One read of 0x2E per contact feeds BOTH
// records (`log_pages::sweep` → `record_sweep` journals the capture; the
// same capture's decode goes through `HealthCounters::from_decoded_pages`
// and its flag count becomes `health_logs.tape_alerts`). So `tape_alerts` is
// a parser's summary of the observation and the journal row IS the
// observation: raw bytes plus the offline decode, verbatim. ADR-0013 says
// consumers read the journal, and its §7 is the reason — a summary written by
// one build cannot be told apart from a hardware change unless the text it
// was parsed from is still there. The journal is therefore where the FLAGS
// come from. Two things keep `health_logs.tape_alerts` in the DETECTION
// anyway: `record_sweep` is best-effort (a refused insert is skipped, not
// fatal), and rows written before migration 023 have no journal at all — for
// those, `raw_log`'s `=== page 0x2e ===` section is the same decode and is
// read the same way. When the two sources disagree, the line says so; that
// disagreement is exactly the parser-bug signal §7 exists for.

/// Log page 0x2E, TapeAlert (SSC-3).
const TAPE_ALERT_PAGE: u8 = 0x2e;

/// Every TapeAlert flag a decoded page 0x2E lists, in page order:
/// `(flag number, name, raised)`.
///
/// sg_logs prints one line per parameter, `  <name>: <0|1>`, in parameter
/// order, and TapeAlert's parameter code IS the flag number (1..=64,
/// SSC-3) — so the flag number is the line's ordinal among flag lines. The
/// two places sg_logs spells the code itself agree: "Obsolete (28h)" is the
/// 40th line and "Reserved parameter code 0x3d" the 61st (pinned in the
/// tests against the real HP LTO-6 decode). The header line, an identity
/// header, and anything else without a `: 0`/`: 1` tail is not a flag line
/// and is not counted. `": 1"` is raised — the same criterion
/// `parse_sg_logs_page` counts `tape_alerts` by, so the two agree.
pub(crate) fn tape_alert_flag_lines(decoded: &str) -> Vec<(u8, String, bool)> {
    let mut out = Vec::new();
    for line in decoded.lines() {
        let line = line.trim();
        let Some(idx) = line.rfind(": ") else {
            continue;
        };
        let raised = match line[idx + 2..].trim() {
            "1" => true,
            "0" => false,
            _ => continue,
        };
        let number = u8::try_from(out.len() + 1).unwrap_or(u8::MAX);
        out.push((number, line[..idx].to_string(), raised));
    }
    out
}

/// The raised flags of a decoded page 0x2E: `(flag number, name)`. Empty
/// for a page with nothing raised — and for text that is not a 0x2E decode.
pub(crate) fn raised_tape_alert_flags(decoded: &str) -> Vec<(u8, String)> {
    tape_alert_flag_lines(decoded)
        .into_iter()
        .filter(|(_, _, raised)| *raised)
        .map(|(n, name, _)| (n, name))
        .collect()
}

/// The raised flags of one journalled 0x2E capture, and whether their
/// numbers came from the bytes (issue #303).
///
/// The bytes are the observation (`log_page_journal.raw`, one LOG SENSE per
/// contact) and carry each flag's parameter code, which IS its number; the
/// decode is sg_logs' rendering of those bytes and numbers a flag only by its
/// line's position. So a whole page's bytes decide which flags are raised
/// and their numbers; the decode supplies the names, by position, only when
/// it lists exactly the parameters the bytes do, in order (otherwise the
/// position names another flag), and SSC-3's name or the code stands in.
/// Without a whole page — a capture journalled before the bytes were whole,
/// or damaged — the decode's line order is all there is, as before.
pub(crate) fn journal_flags(
    raw: Option<&[u8]>,
    decoded: Option<&str>,
) -> (Vec<(u8, String)>, bool) {
    use crate::tape::alert_flags;
    let lines = decoded.map(tape_alert_flag_lines).unwrap_or_default();
    let Some(params) = raw.and_then(alert_flags::flags_from_page) else {
        return (
            decoded.map(raised_tape_alert_flags).unwrap_or_default(),
            false,
        );
    };
    let decode_matches = lines.len() == params.len()
        && params
            .iter()
            .enumerate()
            .all(|(i, p)| p.code == i as u16 + 1 && lines[i].2 == p.raised);
    let flags = params
        .iter()
        .enumerate()
        .filter(|(_, p)| p.raised)
        .map(|(i, p)| {
            let number = u8::try_from(p.code).unwrap_or(u8::MAX);
            let name = if decode_matches {
                lines[i].1.clone()
            } else if let Some(n) = alert_flags::ssc3_name(p.code) {
                n.to_string()
            } else {
                match lines.get(i) {
                    // A one-line-per-parameter decode names parameter i.
                    Some((_, n, true)) if lines.len() == params.len() => n.clone(),
                    _ => format!("parameter {:#06x}", p.code),
                }
            };
            (number, name)
        })
        .collect();
    (flags, true)
}

/// The `=== page 0x2e ===` section of a `health_logs.raw_log` blob (the
/// shape `Sweep::health` writes), or `None` when the blob has none.
fn tape_alert_section_of_raw_log(raw_log: &str) -> Option<String> {
    let marker = format!("=== page 0x{TAPE_ALERT_PAGE:02x} ===");
    let mut section: Option<String> = None;
    for line in raw_log.lines() {
        match &mut section {
            None if line.trim() == marker => section = Some(String::new()),
            None => {}
            Some(_) if line.trim().starts_with("=== page 0x") => break,
            Some(s) => {
                s.push_str(line);
                s.push('\n');
            }
        }
    }
    section
}

/// Where a sighting's flags were read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TapeAlertSource {
    /// A `log_page_journal` row for page 0x2E (the observation itself).
    Journal { row_id: i64 },
    /// A `health_logs` row's `raw_log` — a contact the journal has no 0x2E
    /// row for (pre-023, or a skipped insert). `row_id` is the health row.
    HealthLog { row_id: i64 },
}

/// One contact on which page 0x2E said something was raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TapeAlertSighting {
    /// `None` only for a pre-021 health row, which had no contact to name.
    pub(crate) contact_id: Option<i64>,
    /// The command verbatim (`cartridge_contacts.operation`); with no
    /// contact, the reading kind (`health_logs.operation`).
    pub(crate) operation: Option<String>,
    /// When the page was read (`captured_at`), or the health row's
    /// `logged_at` when it is the source.
    pub(crate) at: String,
    pub(crate) drive_serial: Option<String>,
    pub(crate) cartridge_barcode: Option<String>,
    /// `(flag number, name)`, page order. Empty only when
    /// `health_logs.tape_alerts` is non-zero but no decode is left to name
    /// the flags from.
    pub(crate) flags: Vec<(u8, String)>,
    /// `health_logs.tape_alerts` for the same contact — the count the
    /// capturing build parsed. `None` when no health row recorded one.
    pub(crate) recorded_count: Option<i64>,
    pub(crate) source: TapeAlertSource,
    /// Issue #303: the flag numbers are the page's parameter codes, read
    /// from the journalled bytes (`log_page_journal.raw`). `false` when no
    /// whole page was there to read them from — a `health_logs.raw_log`
    /// source, or a damaged capture — and they are the decode's line order.
    pub(crate) codes_from_bytes: bool,
}

impl TapeAlertSighting {
    /// The journal's flags and the capturing parser's count disagree.
    fn disagrees(&self) -> bool {
        matches!(self.recorded_count, Some(n) if n != self.flags.len() as i64)
    }

    /// What the raised flags ask of the operator, worst first (issue #303):
    /// the drive, the cartridge, cleaning, or not said.
    pub(crate) fn classes(&self) -> Vec<crate::tape::alert_flags::AlertClass> {
        let codes: Vec<u16> = self.flags.iter().map(|(n, _)| u16::from(*n)).collect();
        crate::tape::alert_flags::classes(&codes)
    }
}

/// Every non-zero TapeAlert on record, oldest first: journal 0x2E rows with
/// a raised flag in their decode, then `health_logs` rows with
/// `tape_alerts > 0` whose contact the journal did not already speak for.
/// The whole table, no `LIMIT`, no `--volume`: a TapeAlert is a drive or
/// medium event and the first one may be older than the last fifty
/// readings.
pub(crate) fn tape_alert_sightings(conn: &Connection) -> Result<Vec<TapeAlertSighting>> {
    let mut out: Vec<TapeAlertSighting> = Vec::new();

    let mut stmt = conn.prepare(
        "SELECT j.id, j.contact_id, j.captured_at, j.decoded,
                cc.operation, d.serial, c.barcode,
                (SELECT h.tape_alerts FROM health_logs h
                  WHERE h.contact_id = j.contact_id ORDER BY h.id DESC LIMIT 1),
                j.raw
         FROM log_page_journal j
         LEFT JOIN cartridge_contacts cc ON cc.id = j.contact_id
         LEFT JOIN drives d ON d.id = cc.drive_id
         LEFT JOIN cartridges c ON c.id = cc.cartridge_id
         WHERE j.page_code = ?1 AND j.ok = 1 AND (j.decoded IS NOT NULL OR j.raw IS NOT NULL)
         ORDER BY j.captured_at, j.id",
    )?;
    #[allow(clippy::type_complexity)]
    let journal: Vec<(
        i64,
        Option<i64>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<Vec<u8>>,
    )> = stmt
        .query_map([TAPE_ALERT_PAGE], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (row_id, contact_id, at, decoded, operation, serial, barcode, recorded, raw) in journal {
        let (flags, codes_from_bytes) = journal_flags(raw.as_deref(), decoded.as_deref());
        // A contact whose journal shows nothing raised is not a sighting —
        // unless its health row says otherwise, which the second query
        // catches (`spoken_for` only excludes contacts surfaced here).
        if flags.is_empty() {
            continue;
        }
        out.push(TapeAlertSighting {
            contact_id,
            operation,
            at,
            drive_serial: serial,
            cartridge_barcode: barcode,
            flags,
            recorded_count: recorded,
            source: TapeAlertSource::Journal { row_id },
            codes_from_bytes,
        });
    }
    let spoken_for: Vec<i64> = out.iter().filter_map(|s| s.contact_id).collect();

    let mut stmt = conn.prepare(
        "SELECT h.id, h.contact_id, h.logged_at, h.operation, h.tape_alerts, h.raw_log,
                cc.operation, d.serial, c.barcode
         FROM health_logs h
         LEFT JOIN cartridge_contacts cc ON cc.id = h.contact_id
         LEFT JOIN drives d ON d.id = cc.drive_id
         LEFT JOIN cartridges c ON c.id = cc.cartridge_id
         WHERE h.tape_alerts > 0
         ORDER BY h.logged_at, h.id",
    )?;
    let health = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (row_id, contact_id, at, kind, count, raw_log, operation, serial, barcode) in health {
        if contact_id.is_some_and(|c| spoken_for.contains(&c)) {
            continue;
        }
        let flags = raw_log
            .as_deref()
            .and_then(tape_alert_section_of_raw_log)
            .map(|s| raised_tape_alert_flags(&s))
            .unwrap_or_default();
        out.push(TapeAlertSighting {
            contact_id,
            operation: operation.or(kind),
            at,
            drive_serial: serial,
            cartridge_barcode: barcode,
            flags,
            recorded_count: Some(count),
            source: TapeAlertSource::HealthLog { row_id },
            codes_from_bytes: false,
        });
    }
    // Journal rows and health rows were each in time order; interleave.
    out.sort_by(|a, b| a.at.cmp(&b.at));
    Ok(out)
}

/// The one line a sighting prints. Greppable prefix, every identifier the
/// operator needs to find the contact again, and the flag numbers with
/// their names.
pub(crate) fn tape_alert_line(s: &TapeAlertSighting) -> String {
    let numbers: Vec<String> = s.flags.iter().map(|(n, _)| n.to_string()).collect();
    let names: Vec<&str> = s.flags.iter().map(|(_, name)| name.as_str()).collect();
    let flags = if s.flags.is_empty() {
        "flags=? (no 0x2E decode left to name them from)".to_string()
    } else {
        format!("flags={} ({})", numbers.join(","), names.join("; "))
    };
    let source = match s.source {
        TapeAlertSource::Journal { row_id } => format!("log_page_journal#{row_id}"),
        TapeAlertSource::HealthLog { row_id } => format!("health_logs#{row_id}"),
    };
    let disagreement = match s.recorded_count {
        Some(n) if s.disagrees() => {
            format!(" health_logs.tape_alerts={n} DISAGREES with the decode — parser bug or a later sweep, see ADR-0013 §7")
        }
        _ => String::new(),
    };
    // Issue #303: what the flags ask, named — not "check the drive/medium".
    let verdict = if s.flags.is_empty() {
        String::new()
    } else {
        // #430: the cleaning class speaks per flag (22/23 are about the
        // cleaning cartridge, not the drive), from the one text it has.
        let mut parts: Vec<&str> = Vec::new();
        for c in s.classes() {
            if c == crate::tape::alert_flags::AlertClass::Cleaning {
                for (n, _) in &s.flags {
                    if let Some(a) = crate::tape::alert_flags::cleaning_action(u16::from(*n)) {
                        if !parts.contains(&a) {
                            parts.push(a);
                        }
                    }
                }
            } else {
                parts.push(c.verdict());
            }
        }
        format!(" => {}", parts.join(" | "))
    };
    format!(
        "!! TAPE ALERT contact={} op=\"{}\" at={} drive={} cartridge={} {} source={}{}{}",
        s.contact_id
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".into()),
        s.operation.as_deref().unwrap_or("?"),
        s.at,
        s.drive_serial.as_deref().unwrap_or("-"),
        s.cartridge_barcode.as_deref().unwrap_or("-"),
        flags,
        source,
        disagreement,
        verdict,
    )
}

/// One sighting for `report health --json` (issue #303): where and when,
/// and each raised flag by code, name and class.
pub(crate) fn tape_alert_sighting_json(s: &TapeAlertSighting) -> serde_json::Value {
    let (source, row_id) = match s.source {
        TapeAlertSource::Journal { row_id } => ("log_page_journal", row_id),
        TapeAlertSource::HealthLog { row_id } => ("health_logs", row_id),
    };
    serde_json::json!({
        "contact_id": s.contact_id,
        "operation": s.operation,
        "at": crate::render::json_time(&s.at),
        "drive_serial": s.drive_serial,
        "cartridge": s.cartridge_barcode,
        "flags": s.flags.iter().map(|(code, name)| serde_json::json!({
            "code": code,
            "name": name,
            "class": crate::tape::alert_flags::class_of(u16::from(*code)).as_str(),
        })).collect::<Vec<_>>(),
        "codes_from": if s.codes_from_bytes { "bytes" } else { "decode_order" },
        "recorded_count": s.recorded_count,
        "source": source,
        "source_row_id": row_id,
    })
}

/// The block `report health` prints ahead of its listing: one line per
/// sighting and, once, how to answer the read-to-clear question from the
/// journal. Empty when nothing was ever raised — which is every tape so far.
pub(crate) fn tape_alert_block(sightings: &[TapeAlertSighting]) -> Vec<String> {
    if sightings.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = sightings.iter().map(tape_alert_line).collect();
    lines.push(format!(
        "   read-to-clear: compare that contact's page 0x2E bytes with the NEXT \
         contact's on the same drive — SELECT j.contact_id, j.captured_at, hex(j.raw) FROM \
         log_page_journal j JOIN cartridge_contacts cc ON cc.id = j.contact_id WHERE \
         j.page_code = {} AND cc.drive_id = <drive> ORDER BY j.captured_at, j.id; an all-zero \
         next read with nothing done in between says the drive clears TapeAlert on read.",
        TAPE_ALERT_PAGE
    ));
    lines
}

/// Per-volume capacity rows: `(label, capacity_bytes, bytes_written, status)`.
/// Group-B (issue #96) plus `initialized` — this listing deliberately shows
/// provisioned-but-not-yet-written media too, so the operator can see a tape
/// that is ready to receive bytes.
fn per_volume_capacity_rows(conn: &Connection) -> Result<Vec<(String, i64, i64, String)>> {
    let sql = format!(
        "SELECT label, capacity_bytes, bytes_written, status FROM volumes
         WHERE {}
         ORDER BY label",
        crate::policy::coverage::in_service_or_provisioned("volumes")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Aggregate capacity across in-service media: `(total_capacity,
/// total_bytes_written, volume_count)`. Group-B (issue #96).
fn capacity_totals(conn: &Connection) -> Result<(i64, i64, i64)> {
    let sql = format!(
        "SELECT COALESCE(SUM(capacity_bytes),0), COALESCE(SUM(bytes_written),0), COUNT(*)
         FROM volumes WHERE {}",
        crate::policy::coverage::in_service("volumes")
    );
    Ok(conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
}

/// `report capacity --per-volume`'s table (ADR-0012 item 212): Used is
/// what is written of the capacity, the written figure a data size (binary)
/// and the capacity a cartridge's (decimal), as
/// `util::format_capacity_progress` says them.
fn capacity_table(rows: &[(String, i64, i64, String)], width: Option<usize>) -> String {
    crate::render::table_with(
        &["volume", "status", "used"],
        rows.iter()
            .map(|(label, cap, written, status)| {
                vec![
                    label.clone(),
                    status.clone(),
                    crate::util::format_capacity_progress(*written, *cap),
                ]
            })
            .collect(),
        width,
    )
}

fn report_capacity(conn: &Connection, per_volume: bool, json_output: bool) -> Result<()> {
    if per_volume {
        let rows = per_volume_capacity_rows(conn)?;

        if json_output {
            let json: Vec<serde_json::Value> = rows.iter().map(|(label, cap, written, status)| {
                serde_json::json!({"volume": label, "capacity": cap, "written": written, "status": status})
            }).collect();
            crate::render::print_json(&serde_json::Value::Array(json));
        } else {
            // Issue #204: `cap` (`volumes.capacity_bytes`) is decimal by
            // ADR-0012 ruling and stored decimal — dividing it by 1024^3
            // and calling the result GB, as this line used to, understated
            // it by ~7%, the same wrong-number class `cartridge info` had.
            // `format_capacity_progress` keeps `written` (a measured data
            // size) binary and `cap` (a marketed capacity) decimal, per the
            // shared, tested helper.
            println!("{}", capacity_table(&rows, crate::render::terminal_width()));
        }
    } else {
        let (total_cap, total_written, vol_count) = capacity_totals(conn)?;

        if json_output {
            crate::render::print_json(&serde_json::json!({
                "volumes": vol_count, "total_capacity": total_cap, "total_written": total_written,
            }));
        } else {
            println!(
                "capacity: {}, {}",
                crate::render::plural(vol_count, "volume", "volumes"),
                crate::util::format_capacity_progress(total_written, total_cap)
            );
        }
    }
    Ok(())
}

/// `report age`'s table (ADR-0012 item 212): each current snapshot and when
/// it was made, in UTC.
fn age_table(rows: &[(String, i64, String, String)], width: Option<usize>) -> String {
    crate::render::table_with(
        &["unit", "version", "created"],
        rows.iter()
            .map(|(name, ver, _status, created)| {
                vec![
                    name.clone(),
                    format!("v{ver}"),
                    crate::render::table_time(created),
                ]
            })
            .collect(),
        width,
    )
}

fn report_age(conn: &Connection, unit_filter: Option<&str>, json_output: bool) -> Result<()> {
    require_known_unit(conn, unit_filter)?;
    let mut sql = String::from(
        "SELECT u.name, s.version, s.status, s.created_at
         FROM snapshots s
         JOIN units u ON u.id = s.unit_id
         WHERE s.status = 'current'",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(name) = unit_filter {
        sql.push_str(" AND u.name = ?");
        param_values.push(Box::new(name.to_string()));
    }
    sql.push_str(" ORDER BY s.created_at ASC");

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(String, i64, String, String)> = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if json_output {
        let json: Vec<serde_json::Value> = rows
            .iter()
            .map(|(name, ver, status, created)| {
                serde_json::json!({"unit": name, "version": ver, "status": status,
                               "created_at": crate::render::json_time(created)})
            })
            .collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else if rows.is_empty() {
        println!("no current snapshots");
    } else {
        println!("current snapshots, oldest first:");
        println!("{}", age_table(&rows, crate::render::terminal_width()));
    }
    Ok(())
}

/// One `report events` line, as a pure string so the whole rendering can be
/// asserted (the #56 lesson: a formatter that only exists inline gets tested
/// by proxy, or not at all).
///
/// The old/new values used to be destructured as `_old, _new` and dropped on
/// the floor, so the default output named the FIELD that changed and never
/// what it changed from or to. That made issue #185 unobservable from the
/// command an operator actually runs: #185 fixed move events to carry
/// location NAMES on both sides (ADR-0012), and the whole point of that
/// ruling is that "a reader cannot tell what `3` was without querying a table
/// the event was supposed to spare them" — but a reader of `report events`
/// could not tell what ANY value was. `--json` carried both all along, which
/// is why the gap survived; the human view is the one an operator reaches for
/// first.
///
/// A creation or deletion event carries neither value and renders exactly as
/// before, so the added clause appears only where there is something to say.
fn event_line(
    ts: &str,
    etype: &str,
    label: Option<&str>,
    action: &str,
    field: Option<&str>,
    old: Option<&str>,
    new: Option<&str>,
) -> String {
    let label_str = label.unwrap_or("?");
    let field_str = field.map(|f| format!(".{f}")).unwrap_or_default();
    // Issue #236 finding 4: an arrow asserts a TRANSITION, which requires a
    // named `field` that actually changed value. Four production writers
    // (`binding::mount_and_record`'s `displaced`, `write::abort_write` and
    // `write::resume`'s `write_aborted`, `quarantine::log_quarantine`'s
    // `write_quarantined`) carry `field = None` and populate exactly ONE of
    // `old_value`/`new_value` as a bare payload, not a "before" half. With
    // the old unconditional arrow, `displaced`'s payload (`old_value =
    // Some(label)`) rendered as "L6-0004 → (none)" — false: the cartridge
    // did not go to nothing, it now holds the new volume. Render the arrow
    // only when there IS a named field; a lone value with no field is a
    // suffix in its own right, not a transition's dangling other half.
    let change = match field {
        Some(_) => match (old, new) {
            (None, None) => String::new(),
            // "(none)" is the rendering for an absent side — an entity that
            // was in no location before this move reads as a real
            // transition rather than as a missing word.
            (o, n) => format!(
                ": {} \u{2192} {}",
                o.unwrap_or("(none)"),
                n.unwrap_or("(none)")
            ),
        },
        None => match (old, new) {
            (None, None) => String::new(),
            // Not observed by any writer today, but a genuine pair with no
            // field name is still a transition, not two independent facts.
            (Some(o), Some(n)) => format!(": {o} \u{2192} {n}"),
            (Some(v), None) | (None, Some(v)) => format!(": {v}"),
        },
    };
    format!(
        "{} {etype}/{label_str} {action}{field_str}{change}",
        crate::render::table_time(ts)
    )
}

fn report_events(
    conn: &Connection,
    entity_filter: Option<&str>,
    days: Option<i64>,
    json_output: bool,
) -> Result<()> {
    let mut sql = String::from(
        "SELECT timestamp, entity_type, entity_label, action, field, old_value, new_value, details
         FROM events WHERE 1=1",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(entity) = entity_filter {
        sql.push_str(" AND entity_type = ?");
        param_values.push(Box::new(entity.to_string()));
    }
    if let Some(d) = days {
        sql.push_str(&format!(" AND timestamp >= datetime('now', '-{d} days')"));
    }
    sql.push_str(" ORDER BY timestamp DESC LIMIT 100");

    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    type Row = (
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // Issue #488: a `write_feed_ratio` event shows the drive's repositions
    // per 100 MB beside the ratio — recorded in its `details` since #488,
    // decoded from its contact's journalled page 0x34 before that.
    let repositions = |action: &str, details: &Option<String>| {
        if action != crate::tape::feed_ratio::EVENT_ACTION {
            return None;
        }
        let d: Option<serde_json::Value> = details
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        feed_ratio_repositions(conn, d.as_ref())
    };

    if json_output {
        // `details` is the event's own record (`volume rewrite` names the
        // window in which staging holds the only copy there): JSON when it
        // was written as JSON, else the text as stored.
        let json: Vec<serde_json::Value> = rows.iter().map(|(ts, etype, label, action, field, old, new, details)| {
            let wear = repositions(action, details);
            let details = details.as_deref().map(|d| {
                serde_json::from_str::<serde_json::Value>(d)
                    .unwrap_or_else(|_| serde_json::Value::String(d.to_string()))
            });
            let mut v = serde_json::json!({"timestamp": crate::render::json_time(ts), "entity_type": etype, "entity_label": label, "action": action, "field": field, "old_value": old, "new_value": new, "details": details});
            // Additive, and only where there is a figure: `details` stays the
            // row as stored, so a decoded figure sits beside it.
            if let Some((n, from)) = wear {
                v["repositions_per_100mb"] = n.into();
                v["repositions_from"] = serde_json::to_value(from).expect("an enum serializes");
            }
            v
        }).collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else if rows.is_empty() {
        println!("no events found");
    } else {
        for (ts, etype, label, action, field, old, new, details) in &rows {
            println!(
                "  {}{}{}",
                event_line(
                    ts,
                    etype,
                    label.as_deref(),
                    action,
                    field.as_deref(),
                    old.as_deref(),
                    new.as_deref()
                ),
                repositions_clause(repositions(action, details).map(|(n, _)| n)),
                if action == crate::tape::feed_ratio::EVENT_ACTION {
                    corrections_clause_of(details.as_deref())
                } else {
                    String::new()
                }
            );
        }
    }
    Ok(())
}

/// One sealed volume's archive-data accounting for compaction (issue #353).
///
/// Every figure here is SLICE data (`stage_slices.encrypted_bytes` of the
/// stage sets completed-written to the volume). The volume's fixed
/// metadata — ID thunk, system guide, RESTORE.sh, front index, envelopes,
/// seal marker — is deliberately left out: `volumes.bytes_written` counts
/// it, and dividing live data by that total made every small, freshly
/// written volume read as "half dead" and advised a `compact-read` that
/// would reclaim nothing. Compaction can only ever free the bytes of
/// reclaimable/purged snapshots, so those are what the ratio is against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionRow {
    pub label: String,
    /// Slice bytes of snapshots that are still live (not reclaimable or
    /// purged) — what a compaction would have to carry forward.
    pub live_bytes: i64,
    /// Slice bytes of reclaimable/purged snapshots — what a compaction
    /// would free.
    pub reclaimable_bytes: i64,
}

impl CompactionRow {
    /// All archive data ever written to the volume: live + reclaimable.
    pub fn data_bytes(&self) -> i64 {
        self.live_bytes + self.reclaimable_bytes
    }

    /// Live data as a fraction of [`Self::data_bytes`]; 1.0 for a volume
    /// holding no slice data at all (nothing to reclaim).
    pub fn utilization(&self) -> f64 {
        let data = self.data_bytes();
        if data > 0 {
            self.live_bytes as f64 / data as f64
        } else {
            1.0
        }
    }

    /// Whether this volume is a compaction candidate under `threshold`.
    /// A volume with NO reclaimable data is never one, whatever its ratio:
    /// compacting it frees nothing (issue #353).
    pub fn is_candidate(&self, threshold: f64) -> bool {
        self.reclaimable_bytes > 0 && self.utilization() < threshold
    }

    /// What the percentage measures, in words — shared by `audit`'s
    /// `compaction_candidate` finding and `report compaction-candidates`
    /// so the two can never describe the number differently.
    pub fn describe_utilization(&self) -> String {
        format!(
            "live data is {:.0}% of the archive data on this volume ({} live, {} in \
             reclaimable/purged snapshots)",
            self.utilization() * 100.0,
            crate::util::format_bytes_binary(self.live_bytes),
            crate::util::format_bytes_binary(self.reclaimable_bytes),
        )
    }
}

/// Compaction rows for every sealed volume holding completed writes or
/// ranges, least utilized first. Group-A (issue #96): compaction only ever
/// targets a *finished* volume, so this is the ADR-0004 `sealed` predicate.
/// The one derivation behind both `report compaction-candidates` and
/// `audit`'s `compaction_candidate` check (issue #353) — never a second copy.
///
/// A volume that holds a `range` is a row like any other (T5.3; ADR-0012
/// item 288 over item 133: compaction carries a range), sized by what it
/// holds: a `completed` write holds every slice of its set, a `range` the
/// slices it has `written`.
pub(crate) fn compaction_candidate_rows(conn: &Connection) -> Result<Vec<CompactionRow>> {
    let sql = format!(
        "SELECT v.label,
                SUM(CASE WHEN s.status NOT IN ('reclaimable','purged') THEN ss.encrypted_bytes ELSE 0 END) as live_bytes,
                SUM(CASE WHEN s.status IN ('reclaimable','purged') THEN ss.encrypted_bytes ELSE 0 END) as reclaimable_bytes
         FROM volumes v
         JOIN writes w ON w.volume_id = v.id AND w.status IN ('completed', 'range')
         JOIN stage_sets sts ON sts.id = w.stage_set_id
         JOIN snapshots s ON s.id = sts.snapshot_id
         JOIN stage_slices ss ON ss.stage_set_id = sts.id
              AND (w.status = 'completed'
                   OR EXISTS (SELECT 1 FROM write_positions wp
                               WHERE wp.write_id = w.id AND wp.stage_slice_id = ss.id
                                 AND wp.status = 'written'))
         WHERE {}
         GROUP BY v.id
         ORDER BY live_bytes * 1.0 / NULLIF(live_bytes + reclaimable_bytes, 0) ASC, v.label ASC",
        crate::policy::coverage::eligible("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(CompactionRow {
                label: row.get(0)?,
                live_bytes: row.get(1)?,
                reclaimable_bytes: row.get(2)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn report_compaction_candidates(
    conn: &Connection,
    config: &Config,
    json_output: bool,
) -> Result<()> {
    let threshold = config.compaction.utilization_threshold;

    let rows = compaction_candidate_rows(conn)?;

    if json_output {
        let json: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "volume": r.label, "data_bytes": r.data_bytes(), "live_bytes": r.live_bytes,
                    "reclaimable_bytes": r.reclaimable_bytes, "utilization": r.utilization(),
                    "flagged": r.is_candidate(threshold),
                })
            })
            .collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else {
        let mut flagged = 0;
        for r in &rows {
            let flag = if r.is_candidate(threshold) {
                flagged += 1;
                " *** CANDIDATE ***"
            } else {
                ""
            };
            println!("  {}: {}{flag}", r.label, r.describe_utilization());
        }
        if flagged == 0 {
            println!(
                "no compaction candidates (threshold: live data below {:.0}% of the archive \
                 data on a volume)",
                threshold * 100.0
            );
        }
    }
    Ok(())
}

// ── The compaction planner (issue #483; ADR-0012 2026-10-19 item 106) ──

/// A flagged volume as the planner sees it: its label, the live slices it
/// would have to carry (by slice id, so a version held by two candidates is
/// carried once), and the reclaimable bytes it would free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanCandidate {
    pub label: String,
    pub live: std::collections::BTreeMap<i64, i64>,
    pub reclaimable_bytes: i64,
    /// Each live slice's `(stage set, slice number)`, by slice id: what the
    /// join check reads. Empty means no check.
    pub numbers: std::collections::BTreeMap<i64, (i64, i64)>,
}

/// Candidates whose union of live slices fits one destination tape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanGroup {
    pub members: Vec<PlanCandidate>,
}

impl PlanGroup {
    /// Live bytes the destination carries: the union of the members' slices.
    pub fn live_bytes(&self) -> i64 {
        self.union().values().sum()
    }

    pub fn reclaimable_bytes(&self) -> i64 {
        self.members.iter().map(|m| m.reclaimable_bytes).sum()
    }

    fn union(&self) -> std::collections::BTreeMap<i64, i64> {
        let mut all = std::collections::BTreeMap::new();
        for m in &self.members {
            all.extend(m.live.iter().map(|(k, v)| (*k, *v)));
        }
        all
    }

    /// The runs of `extra` and of the members join: of each stage set they
    /// hold slices of, the union is one unbroken run. A destination holds at
    /// most one unbroken range of a stage set (item 122), so two sources
    /// whose runs do not join are not paired.
    fn joins(&self, extra: &PlanCandidate) -> bool {
        let mut sets: std::collections::BTreeMap<i64, std::collections::BTreeSet<i64>> =
            Default::default();
        for m in self.members.iter().chain(std::iter::once(extra)) {
            for (set, number) in m.numbers.values() {
                sets.entry(*set).or_default().insert(*number);
            }
        }
        sets.values().all(|n| {
            n.iter()
                .next_back()
                .zip(n.iter().next())
                .is_none_or(|(last, first)| (last - first + 1) as usize == n.len())
        })
    }

    fn live_bytes_with(&self, extra: &PlanCandidate) -> i64 {
        let mut all = self.union();
        all.extend(extra.live.iter().map(|(k, v)| (*k, *v)));
        all.values().sum()
    }

    /// The member to rewrite in place: the one freeing the most, then by
    /// label. Its cartridge hosts the group.
    pub fn host(&self) -> &PlanCandidate {
        self.members
            .iter()
            .max_by(|a, b| {
                a.reclaimable_bytes
                    .cmp(&b.reclaimable_bytes)
                    .then_with(|| b.label.cmp(&a.label))
            })
            .expect("a group has a member")
    }
}

/// What the planner decided.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CompactionPlan {
    /// Largest reclaim first.
    pub groups: Vec<PlanGroup>,
    /// Candidates whose live data alone exceeds one destination tape.
    pub too_large: Vec<PlanCandidate>,
}

/// Group `candidates` by what fits one destination of `budget_bytes`:
/// first-fit over the candidates in descending reclaim (ties by label), a
/// slice held by two members counted once. A candidate that does not fit a
/// tape on its own is set aside. Groups are returned largest reclaim first
/// (ties by their first member's label), so the plan is deterministic.
pub(crate) fn plan_compaction(
    mut candidates: Vec<PlanCandidate>,
    budget_bytes: u64,
) -> CompactionPlan {
    candidates.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| a.label.cmp(&b.label))
    });
    let budget = i64::try_from(budget_bytes).unwrap_or(i64::MAX);
    let mut plan = CompactionPlan::default();
    for cand in candidates {
        let alone: i64 = cand.live.values().sum();
        if alone > budget {
            plan.too_large.push(cand);
            continue;
        }
        match plan
            .groups
            .iter_mut()
            .find(|g| g.live_bytes_with(&cand) <= budget && g.joins(&cand))
        {
            Some(group) => group.members.push(cand),
            None => plan.groups.push(PlanGroup {
                members: vec![cand],
            }),
        }
    }
    plan.groups.sort_by(|a, b| {
        b.reclaimable_bytes()
            .cmp(&a.reclaimable_bytes())
            .then_with(|| a.members[0].label.cmp(&b.members[0].label))
    });
    plan
}

/// The destination tape the planner packs against: `generation` (or the
/// drive's own) at the drive's fill ceiling, less its reserve before the
/// early warning (`enospc_buffer`) —
/// `collection plan`'s budget. With no drive configured the generation is
/// required and the defaults apply.
fn planner_budget(config: &Config, generation: Option<&str>) -> Result<crate::config::TapeBudget> {
    use crate::error::TapectlError;
    match config.backends.lto.as_slice() {
        [] => {
            let Some(text) = generation else {
                return Err(TapectlError::Other(
                    "report compaction-candidates --plan: no drive is configured, so there is no \
                     generation to plan destination tapes for — pass --generation LTO-N"
                        .into(),
                ));
            };
            let generation = crate::media::parse_generation_or_error(text)?;
            Ok(crate::config::TapeBudget::new(
                format!("one {generation} tape"),
                generation.native_capacity_bytes(),
                crate::config::DEFAULT_FILL_CEILING,
                crate::staging::parse_size_to_bytes("50M")?.max(0) as u64,
                false,
            ))
        }
        [one] => one.planning_tape_budget(generation),
        many => {
            let Some(text) = generation else {
                return Err(TapectlError::Other(
                    "report compaction-candidates --plan: several drives are configured; pass \
                     --generation LTO-N to say which destination tape to plan for"
                        .into(),
                ));
            };
            let wanted = crate::media::parse_generation_or_error(text)?;
            let backend = many
                .iter()
                .find(|b| {
                    b.native_generation()
                        .is_ok_and(|g| crate::media::Generation::can_write(g, wanted))
                })
                .unwrap_or(&many[0]);
            backend.planning_tape_budget(generation)
        }
    }
}

/// The flagged volumes as planner candidates.
fn plan_candidates(conn: &Connection, config: &Config) -> Result<Vec<PlanCandidate>> {
    let threshold = config.compaction.utilization_threshold;
    let mut out = Vec::new();
    for row in compaction_candidate_rows(conn)?
        .into_iter()
        .filter(|r| r.is_candidate(threshold))
    {
        // The live slices `compact-read` would stage: the slices a completed
        // write or a range of a snapshot neither reclaimable nor purged holds.
        let mut stmt = conn.prepare(
            "SELECT sl.id, sl.encrypted_bytes, sts.id, sl.slice_number
             FROM volumes v
             JOIN writes w ON w.volume_id = v.id AND w.status IN ('completed', 'range')
             JOIN stage_sets sts ON sts.id = w.stage_set_id
             JOIN snapshots s ON s.id = sts.snapshot_id
             JOIN stage_slices sl ON sl.stage_set_id = sts.id
                  AND (w.status = 'completed'
                       OR EXISTS (SELECT 1 FROM write_positions wp
                                   WHERE wp.write_id = w.id AND wp.stage_slice_id = sl.id
                                     AND wp.status = 'written'))
             WHERE v.label = ?1 AND s.status NOT IN ('reclaimable', 'purged')",
        )?;
        let held = stmt
            .query_map([&row.label], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let live = held.iter().map(|(id, bytes, ..)| (*id, *bytes)).collect();
        let numbers = held
            .iter()
            .map(|(id, _, set, number)| (*id, (*set, *number)))
            .collect();
        out.push(PlanCandidate {
            label: row.label,
            live,
            reclaimable_bytes: row.reclaimable_bytes,
            numbers,
        });
    }
    Ok(out)
}

/// `report compaction-candidates --plan`.
fn report_compaction_plan(
    conn: &Connection,
    config: &Config,
    generation: Option<&str>,
    json_output: bool,
) -> Result<()> {
    let budget = planner_budget(config, generation)?;
    let plan = plan_compaction(plan_candidates(conn, config)?, budget.bytes);
    if json_output {
        crate::render::print_json(&compaction_plan_json(&plan, &budget));
    } else {
        for line in compaction_plan_lines(&plan, &budget) {
            println!("{line}");
        }
    }
    Ok(())
}

fn compaction_plan_json(
    plan: &CompactionPlan,
    budget: &crate::config::TapeBudget,
) -> serde_json::Value {
    let member = |m: &PlanCandidate| {
        serde_json::json!({
            "volume": m.label,
            "live_bytes": m.live.values().sum::<i64>(),
            "reclaimable_bytes": m.reclaimable_bytes,
        })
    };
    serde_json::json!({
        "destination": {
            "subject": budget.subject,
            "capacity_bytes": budget.capacity_bytes,
            "fill_ceiling": budget.fill_ceiling,
            "reserve_bytes": budget.reserve_bytes,
            "budget_bytes": budget.bytes,
        },
        "groups": plan.groups.iter().map(|g| serde_json::json!({
            "volumes": g.members.iter().map(|m| m.label.clone()).collect::<Vec<_>>(),
            "members": g.members.iter().map(member).collect::<Vec<_>>(),
            "live_bytes": g.live_bytes(),
            "reclaimable_bytes": g.reclaimable_bytes(),
            "fill": g.live_bytes() as f64 / budget.bytes.max(1) as f64,
            "host": g.host().label,
        })).collect::<Vec<_>>(),
        "too_large": plan.too_large.iter().map(member).collect::<Vec<_>>(),
    })
}

fn compaction_plan_lines(plan: &CompactionPlan, budget: &crate::config::TapeBudget) -> Vec<String> {
    use crate::util::format_bytes_binary as fmt;
    let mut lines = vec![format!("compaction plan — {}", budget.describe())];
    if plan.groups.is_empty() && plan.too_large.is_empty() {
        lines.push("  no compaction candidates to group".to_string());
        return lines;
    }
    for (i, g) in plan.groups.iter().enumerate() {
        let labels: Vec<&str> = g.members.iter().map(|m| m.label.as_str()).collect();
        lines.push(format!(
            "  group {}: {} — live {} ({:.0}% of one tape), frees {} of reclaimable data",
            i + 1,
            labels.join(", "),
            fmt(g.live_bytes()),
            100.0 * g.live_bytes() as f64 / budget.bytes.max(1) as f64,
            fmt(g.reclaimable_bytes()),
        ));
        let host = g.host();
        if g.members.len() == 1 {
            lines.push(format!(
                "    in place: tapectl volume rewrite {} --label <NEW>",
                host.label
            ));
        } else {
            let others: Vec<&str> = g
                .members
                .iter()
                .filter(|m| m.label != host.label)
                .map(|m| m.label.as_str())
                .collect();
            lines.push(format!(
                "    onto {}'s cartridge: tapectl volume compact-read {} (each, its tape \
                 loaded), then with {} loaded: tapectl volume rewrite {} --label <NEW> \
                 --with-staged, then tapectl volume compact-finish {}",
                host.label,
                others.join(" / "),
                host.label,
                host.label,
                others.join(" / "),
            ));
        }
    }
    for m in &plan.too_large {
        lines.push(format!(
            "  {} does not fit one {} tape on its own (live {}); compact it in place with \
             `tapectl volume rewrite {} --label <NEW>` or onto a larger generation (--generation)",
            m.label,
            budget
                .subject
                .trim_start_matches("one ")
                .trim_end_matches(" tape"),
            fmt(m.live.values().sum()),
            m.label,
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    //! `report dirty` (issue #36/H10): the old stub reported snapshot AGE,
    //! not dirtiness, and its `unit` filter was ignored (parameter named
    //! `_unit_filter`). These tests exercise the real classify()-backed
    //! scan and confirm the filter now actually narrows the result.
    use super::*;
    use rusqlite::params;

    /// Issue #142: `report verify-status` showed only the aggregate — "1
    /// failed" with no way to learn which. `latest_failed_session` is the
    /// query behind the new detail, tested directly rather than through the
    /// println arms so the assertion is on the data, not on formatting.
    mod verify_status_detail {
        use super::*;

        /// Seed one volume with one slice cursor row at `position`, plus a
        /// verification session with `outcome` and, when failing, one
        /// `verification_results` row pointing at that cursor.
        fn seed(conn: &rusqlite::Connection, label: &str, position: &str, outcome: &str) -> i64 {
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![format!("t-{label}")],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, status)
                 VALUES (?1, ?1, ?2, 'active')",
                params![format!("u-{label}"), tid],
            )
            .unwrap();
            let uid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (?1, 1, 'current', '/tmp', 1, 10)",
                params![uid],
            )
            .unwrap();
            let snap = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 1)",
                params![snap],
            )
            .unwrap();
            let ss = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_slices
                    (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                     sha256_plain, sha256_encrypted)
                 VALUES (?1, 1, 10, 10, 'aa', 'bb')",
                params![ss],
            )
            .unwrap();
            let slice = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000, 'sealed')",
                params![label],
            )
            .unwrap();
            let vol = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss, snap, vol],
            )
            .unwrap();
            let write_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                 VALUES (?1, ?2, ?3, 'written')",
                params![write_id, slice, position],
            )
            .unwrap();
            let wp = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO verification_sessions
                    (volume_id, verify_type, outcome, completed_at, slices_checked,
                     slices_passed, slices_failed)
                 VALUES (?1, 'full', ?2, datetime('now'), 1, 0, 1)",
                params![vol, outcome],
            )
            .unwrap();
            let session = conn.last_insert_rowid();
            if outcome == "failed" {
                conn.execute(
                    "INSERT INTO verification_results
                        (session_id, write_position_id, stage_slice_id, result, notes)
                     VALUES (?1, ?2, ?3, 'failed_checksum', 'content_hash_mismatch: ...')",
                    params![session, wp, slice],
                )
                .unwrap();
            }
            session
        }

        #[test]
        fn the_most_recent_failed_session_names_its_failing_positions() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "VOL-A", "7", "failed");

            let failure = latest_failed_session(&conn, None).unwrap().unwrap();
            assert_eq!(failure.label, "VOL-A");
            assert_eq!(failure.failures.len(), 1);
            assert_eq!(failure.failures[0].position, "7");
            assert_eq!(failure.failures[0].result, "failed_checksum");

            // `--json` attaches them to the failed session, its `completed`
            // in RFC 3339 and the failure's stored time compared alike
            // (ADR-0012 item 212): a mismatch would drop the detail silently.
            let rows = verify_status_rows(&conn, None).unwrap();
            let json = verify_status_json(&rows, Some(&failure), &[]);
            let failed: Vec<&serde_json::Value> = json
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r.get("failing_positions").is_some())
                .collect();
            assert_eq!(failed.len(), 1, "{json}");
            assert_eq!(failed[0]["volume"], "VOL-A", "{json}");
            assert_eq!(failed[0]["failing_positions"][0]["position"], "7", "{json}");
            assert!(
                failed[0]["completed"].as_str().unwrap().ends_with('Z'),
                "{json}"
            );
        }

        #[test]
        fn a_clean_history_has_no_failure_to_report() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "VOL-OK", "7", "passed");
            assert!(latest_failed_session(&conn, None).unwrap().is_none());
        }

        /// The `--volume` filter narrows the detail the same way it narrows
        /// the table above it — otherwise a filtered report would print one
        /// volume's rows and another volume's failure under them.
        #[test]
        fn the_volume_filter_narrows_the_detail_too() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "VOL-A", "7", "failed");
            seed(&conn, "VOL-B", "9", "failed");

            let a = latest_failed_session(&conn, Some("VOL-A"))
                .unwrap()
                .unwrap();
            assert_eq!(a.label, "VOL-A");
            assert_eq!(a.failures[0].position, "7");

            assert!(latest_failed_session(&conn, Some("VOL-NONE"))
                .unwrap()
                .is_none());
        }

        /// A failure with no recordable detail (every mismatch at a metadata
        /// position) still reports as a failure — with an empty list, which
        /// the text arm renders as an explicit "no per-slice detail" line
        /// rather than silence.
        #[test]
        fn a_failure_with_no_recorded_rows_still_reports_the_session() {
            let conn = crate::db::open_memory().unwrap();
            let session = seed(&conn, "VOL-M", "7", "failed");
            conn.execute(
                "DELETE FROM verification_results WHERE session_id = ?1",
                params![session],
            )
            .unwrap();

            let failure = latest_failed_session(&conn, None).unwrap().unwrap();
            assert_eq!(failure.label, "VOL-M");
            assert!(failure.failures.is_empty());
        }
    }

    /// Issue #293: `report verify-status` was driven FROM
    /// `verification_sessions` with an INNER JOIN, so a volume with zero
    /// sessions produced zero rows — invisible in the one report whose
    /// entire subject is verification recency — and the results sorted
    /// `completed_at DESC`, newest evidence first, the opposite of the
    /// documented contract (`docs/operator-guide.md`: "verification
    /// recency, oldest first"). These tests exercise `verify_status_rows`
    /// and `verify_status_row_json` directly, the same split
    /// `dirty_rows`/`report_dirty` use, so the assertion is on the data,
    /// not on println formatting.
    ///
    /// Every fixture below seeds ONE verified AND ONE never-verified
    /// volume — a fixture with only verified volumes cannot distinguish
    /// this fix from the bug it fixes.
    mod verify_status_never_verified {
        use super::*;

        /// Issue #387: a volume sealed by a quick confirm has a `quick
        /// passed` row and nothing else, so the report names it in a block
        /// of its own — and says nothing when every sealed volume has had a
        /// full readback.
        #[test]
        fn a_sealed_volume_with_no_full_readback_is_named() {
            assert_eq!(no_full_verify_text(&[]), None);
            let text = no_full_verify_text(&["L6-0002".into(), "L6-0003".into()]).unwrap();
            assert!(text.contains("no full readback"), "{text}");
            assert!(text.contains("tapectl volume verify <label>"), "{text}");
            assert!(text.contains("\n    L6-0002\n    L6-0003"), "{text}");
        }

        /// #293's acceptance says a never-verified volume must be MARKED as
        /// such. The other tests in this module prove it is a ROW; this one
        /// proves it is a marked row, which is the half an operator reads.
        #[test]
        fn the_text_line_marks_never_verified_and_never_mislabels_a_verified_one() {
            let never: VerifyStatusRow = (
                "ZZZ-NEVER".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            let done: VerifyStatusRow = (
                "AAA-VERIFIED".to_string(),
                Some("full".to_string()),
                Some("passed".to_string()),
                Some("2020-01-01T00:00:00Z".to_string()),
                Some(3),
                Some(3),
                Some(0),
                Some("2019-12-31T14:00:00Z".to_string()),
                None,
                None,
            );

            assert_eq!(
                verify_status_row_text(&never),
                "  ZZZ-NEVER: never verified (write check: not recorded)",
                "a volume with no sessions must SAY so, not appear with blank \
                 columns the reader has to interpret"
            );

            // The positive control: without it the assertion above would
            // also pass for a renderer that labelled everything "never
            // verified", which is the same silence in the other direction.
            let t = verify_status_row_text(&done);
            assert!(
                !t.contains("never verified"),
                "a verified volume must not be labelled never verified: {t}"
            );
            for needle in ["AAA-VERIFIED", "full", "passed", "2020-01-01 00:00 UTC"] {
                assert!(
                    t.contains(needle),
                    "the verified line must carry its evidence ({needle}): {t}"
                );
            }
        }

        /// Issue #392: `volume info` printed a verify's start and this report
        /// its completion, unlabelled, so one verify showed two different
        /// times. Both are printed here, each named.
        #[test]
        fn the_text_line_names_the_start_and_the_completion() {
            let conn = crate::db::open_memory().unwrap();
            seed_verified(&conn, "VOL-T", "2026-10-01 18:06:17");
            conn.execute(
                "UPDATE verification_sessions SET started_at = '2026-10-01 08:14:57'",
                [],
            )
            .unwrap();
            let rows = verify_status_rows(&conn, Some("VOL-T")).unwrap();
            let t = verify_status_row_text(&rows[0]);
            // In UTC in the text and RFC 3339 in the JSON (ADR-0012 item 212).
            assert!(
                t.contains("started 2026-10-01 08:14 UTC")
                    && t.contains("completed 2026-10-01 18:06 UTC"),
                "both times, each labelled: {t}"
            );
            let json = verify_status_row_json(&rows[0]);
            assert_eq!(json["started"], "2026-10-01T08:14:57Z");
            assert_eq!(json["completed"], "2026-10-01T18:06:17Z");
        }

        /// #388 (ADR-0012 item 165): every row says whether the drive
        /// checked the volume's write with LBP, verified or not, and
        /// `--json` carries `write_lbp` and its note. A volume with no
        /// record (written before tapectl 1.7.2) reads "not recorded",
        /// never "no LBP".
        #[test]
        fn every_row_carries_the_volumes_write_check() {
            let conn = crate::db::open_memory().unwrap();
            seed_verified(&conn, "V-ON", "2026-10-20 00:00:00");
            seed_verified(&conn, "V-OLD", "2026-10-21 00:00:00");
            seed_never_verified(&conn, "N-OFF");
            seed_never_verified(&conn, "N-MIX");
            let note = "no SCSI generic node is bound to /dev/nst0 (is the sg module loaded?)";
            for (label, lbp, why) in [
                ("V-ON", Some("on"), None),
                ("N-OFF", Some("off"), Some(note)),
                ("N-MIX", Some("mixed"), Some(note)),
            ] {
                conn.execute(
                    "UPDATE volumes SET write_lbp = ?2, write_lbp_note = ?3 WHERE label = ?1",
                    params![label, lbp, why],
                )
                .unwrap();
            }
            let rows = verify_status_rows(&conn, None).unwrap();
            let text = |label: &str| {
                let row = rows.iter().find(|r| r.0 == label).expect(label);
                (verify_status_row_text(row), verify_status_row_json(row))
            };

            let (t, j) = text("V-ON");
            assert!(
                t.ends_with("checked/passed/failed); write check: LBP"),
                "{t}"
            );
            assert_eq!(j["write_lbp"], "on");
            assert!(j["write_lbp_note"].is_null(), "{j}");

            let (t, j) = text("V-OLD");
            assert!(t.ends_with("; write check: not recorded"), "{t}");
            assert!(!t.contains("no LBP"), "not recorded is never off: {t}");
            assert!(
                j["write_lbp"].is_null() && j["write_lbp_note"].is_null(),
                "{j}"
            );

            let (t, j) = text("N-OFF");
            assert_eq!(
                t,
                format!("  N-OFF: never verified (write check: no LBP ({note}))")
            );
            assert_eq!(j["write_lbp"], "off");
            assert_eq!(j["write_lbp_note"], note);

            let (t, j) = text("N-MIX");
            assert_eq!(
                t,
                format!("  N-MIX: never verified (write check: LBP on part ({note}))")
            );
            assert_eq!(j["write_lbp"], "mixed");
            assert_eq!(j["write_lbp_note"], note);

            // A verified row says why too, after its counts; an off with no
            // note recorded says so rather than nothing.
            conn.execute(
                "UPDATE volumes SET write_lbp = 'off', write_lbp_note = ?1 WHERE label = 'V-ON'",
                params![note],
            )
            .unwrap();
            let rows = verify_status_rows(&conn, Some("V-ON")).unwrap();
            let t = verify_status_row_text(&rows[0]);
            assert!(
                t.ends_with(&format!(
                    "checked/passed/failed); write check: no LBP ({note})"
                )),
                "{t}"
            );
            conn.execute(
                "UPDATE volumes SET write_lbp_note = NULL WHERE label = 'V-ON'",
                [],
            )
            .unwrap();
            let rows = verify_status_rows(&conn, Some("V-ON")).unwrap();
            let t = verify_status_row_text(&rows[0]);
            assert!(
                t.ends_with("; write check: no LBP (no reason recorded)"),
                "{t}"
            );
        }

        /// A volume with one completed, passed full verification session,
        /// started when it completed.
        fn seed_verified(conn: &rusqlite::Connection, label: &str, completed_at: &str) {
            seed_verified_dated(conn, label, completed_at, completed_at);
        }

        /// [`seed_verified`] with the session's start given apart: a
        /// continued readback's `started_at` is its oldest checkpoint.
        fn seed_verified_dated(
            conn: &rusqlite::Connection,
            label: &str,
            started_at: &str,
            completed_at: &str,
        ) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000, 'sealed')",
                params![label],
            )
            .unwrap();
            let vol = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO verification_sessions
                    (volume_id, verify_type, outcome, started_at, completed_at, slices_checked,
                     slices_passed, slices_failed)
                 VALUES (?1, 'full', 'passed', ?2, ?3, 3, 3, 0)",
                params![vol, started_at, completed_at],
            )
            .unwrap();
        }

        /// ADR-0012 2026-10-07 item 30: "oldest evidence first" dates a full
        /// readback by its START. AAA-CONT's continued verify completed in
        /// 2026, after ZZZ-FRESH's, but it started — by its oldest
        /// checkpoint — in 2020, so some of its files were last read then
        /// and it is the older evidence. Labels sort the other way, so the
        /// order can only come from the start.
        #[test]
        fn a_continued_full_readback_sorts_by_its_oldest_checkpoint() {
            let conn = crate::db::open_memory().unwrap();
            seed_verified_dated(
                &conn,
                "ZZZ-CONT",
                "2020-01-01 00:00:00",
                "2026-10-01 00:00:00",
            );
            seed_verified(&conn, "AAA-FRESH", "2023-06-01 00:00:00");
            let rows = verify_status_rows(&conn, None).unwrap();
            assert_eq!(
                rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
                vec!["ZZZ-CONT", "AAA-FRESH"],
                "the readback that started in 2020 is the older evidence"
            );
        }

        /// A volume with no `verification_sessions` row at all — never
        /// verified.
        fn seed_never_verified(conn: &rusqlite::Connection, label: &str) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000, 'sealed')",
                params![label],
            )
            .unwrap();
        }

        #[test]
        fn a_never_verified_volume_appears_and_sorts_ahead_of_a_verified_one() {
            let conn = crate::db::open_memory().unwrap();
            // Label chosen to sort AFTER the verified volume alphabetically,
            // so a passing test proves the order comes from evidence age
            // (never-verified first), not from an accidental label sort.
            seed_verified(&conn, "AAA-VERIFIED", "2020-01-01T00:00:00Z");
            seed_never_verified(&conn, "ZZZ-NEVER");

            let rows = verify_status_rows(&conn, None).unwrap();
            assert_eq!(rows.len(), 2, "both volumes must appear");
            assert_eq!(
                rows[0].0, "ZZZ-NEVER",
                "the never-verified volume must sort first despite its label"
            );
            assert!(
                rows[0].2.is_none(),
                "a never-verified row must carry no outcome"
            );
            assert!(
                rows[0].3.is_none(),
                "a never-verified row must carry no completed_at"
            );
            assert_eq!(rows[1].0, "AAA-VERIFIED");
            assert_eq!(rows[1].2.as_deref(), Some("passed"));
            assert_eq!(rows[1].3.as_deref(), Some("2020-01-01T00:00:00Z"));
        }

        #[test]
        fn several_never_verified_volumes_tie_break_on_label() {
            let conn = crate::db::open_memory().unwrap();
            seed_never_verified(&conn, "VOL-B");
            seed_never_verified(&conn, "VOL-A");

            let rows = verify_status_rows(&conn, None).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
                vec!["VOL-A", "VOL-B"],
                "a report an operator reads twice must not reorder itself"
            );
        }

        /// Half 2 of issue #293 in isolation from half 1: among volumes
        /// that all HAVE evidence, the ordering must be oldest-`completed_at`
        /// first, not newest-first (the original `ORDER BY completed_at
        /// DESC` bug) and not merely alphabetical (which the label
        /// tie-break alone would satisfy by accident). Labels are chosen so
        /// alphabetical order disagrees with date order: if either wrong
        /// ordering slipped back in, this fails where the never-verified
        /// fixtures above cannot, since those only ever pin one volume's
        /// position relative to a NULL.
        #[test]
        fn among_verified_volumes_the_oldest_evidence_sorts_first() {
            let conn = crate::db::open_memory().unwrap();
            seed_verified(&conn, "ZZZ-NEW", "2023-06-01T00:00:00Z");
            seed_verified(&conn, "AAA-OLD", "2020-01-01T00:00:00Z");

            let rows = verify_status_rows(&conn, None).unwrap();
            assert_eq!(
                rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
                vec!["AAA-OLD", "ZZZ-NEW"],
                "the 2020 session must sort ahead of the 2023 one, despite \
                 its label sorting after"
            );
        }

        /// `--volume` on a never-verified volume must find it — driving FROM
        /// volumes fixes this for free, since the row exists whether or not
        /// a session does.
        #[test]
        fn the_volume_filter_finds_a_never_verified_volume_by_label() {
            let conn = crate::db::open_memory().unwrap();
            seed_verified(&conn, "VOL-OK", "2020-01-01T00:00:00Z");
            seed_never_verified(&conn, "VOL-BLANK");

            let rows = verify_status_rows(&conn, Some("VOL-BLANK")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0, "VOL-BLANK");
            assert!(rows[0].2.is_none());
        }

        /// Issue #336: a session-less volume that holds nothing to verify
        /// is not listed as "never verified" -- erased, retired and plain
        /// initialized. Positive controls: a sealed one, an
        /// imported `active` one, a quarantined sealed one (verify is what
        /// clears quarantine) and an `initialized` one whose seal is
        /// recorded all still appear; an erased volume WITH a session keeps
        /// its history row; and `--volume` finds an erased one by name.
        #[test]
        fn never_verified_lists_only_volumes_holding_bytes_to_verify() {
            let conn = crate::db::open_memory().unwrap();
            let seed = |label: &str, status: &str, sealed: bool, cond: &str| {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status, observed_condition, sealed_at)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000, ?2, ?3,
                             CASE WHEN ?4 THEN datetime('now') END)",
                    params![label, status, cond, sealed],
                )
                .unwrap();
            };
            for status in ["erased", "retired", "initialized"] {
                seed(&format!("GONE-{status}"), status, false, "ok");
            }
            seed("GONE-erased-sealed", "erased", true, "ok");
            seed("KEEP-sealed", "sealed", false, "ok");
            seed("KEEP-active", "active", false, "ok");
            seed("KEEP-quarantined", "sealed", false, "quarantined");
            seed("KEEP-init-sealed", "initialized", true, "ok");
            seed_verified(&conn, "KEEP-verified", "2020-01-01T00:00:00Z");
            conn.execute(
                "UPDATE volumes SET status = 'erased' WHERE label = 'KEEP-verified'",
                [],
            )
            .unwrap();

            let rows = verify_status_rows(&conn, None).unwrap();
            let mut labels: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
            labels.sort_unstable();
            assert_eq!(
                labels,
                vec![
                    "KEEP-active",
                    "KEEP-init-sealed",
                    "KEEP-quarantined",
                    "KEEP-sealed",
                    "KEEP-verified"
                ]
            );

            let named = verify_status_rows(&conn, Some("GONE-erased")).unwrap();
            assert_eq!(named.len(), 1, "--volume shows the volume it names");
        }

        #[test]
        fn the_json_row_carries_never_verified_explicitly() {
            let conn = crate::db::open_memory().unwrap();
            seed_verified(&conn, "VOL-OK", "2020-01-01T00:00:00Z");
            seed_never_verified(&conn, "VOL-BLANK");

            let rows = verify_status_rows(&conn, None).unwrap();
            let json: Vec<serde_json::Value> = rows.iter().map(verify_status_row_json).collect();
            assert_eq!(json.len(), 2, "the top level stays an array of both rows");

            let never = json
                .iter()
                .find(|v| v["volume"] == "VOL-BLANK")
                .expect("never-verified volume must be present in the json array");
            assert_eq!(never["never_verified"], serde_json::json!(true));
            assert_eq!(never["outcome"], serde_json::Value::Null);
            assert_eq!(never["completed"], serde_json::Value::Null);

            let verified = json
                .iter()
                .find(|v| v["volume"] == "VOL-OK")
                .expect("verified volume must be present in the json array");
            assert_eq!(verified["never_verified"], serde_json::json!(false));
            assert_eq!(verified["outcome"], serde_json::json!("passed"));
            assert_eq!(
                verified["completed"],
                serde_json::json!("2020-01-01T00:00:00Z")
            );
        }
    }

    /// #125's remaining half: the fact `audit` reports must also be visible
    /// where an operator looks when planning a restore. Built on the same
    /// fixture shape as `audit`'s own escrow tests and asserting the same
    /// verdict, so the two surfaces are pinned to each other rather than
    /// merely written to agree.
    #[test]
    fn report_copies_names_volumes_the_escrow_key_cannot_recover() {
        const ESCROW: &str = "age1escrowescrowescrow";
        let build = |fingerprints: Option<&str>, escrow_registered: bool| {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            if escrow_registered {
                crate::db::queries::insert_escrow_key(&conn, tid, "escrow", ESCROW, ESCROW, None)
                    .unwrap();
            }
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-esc', 'escunit', ?1, 'mtime_size', 1, 'active')",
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
            let ss_id = conn.last_insert_rowid();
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
                params![ss_id, snap_id, vol_id],
            )
            .unwrap();
            conn
        };

        // Staged without the escrow recipient — named.
        let conn = build(Some(r#"["age1alice","age1operator"]"#), true);
        assert_eq!(
            escrow_gaps_by_unit(&conn, None).unwrap().get("escunit"),
            Some(&vec!["ESCVOL".to_string()])
        );

        // Escrow among the recipients — silent.
        let conn = build(Some(&format!(r#"["age1alice","{ESCROW}"]"#)), true);
        assert!(escrow_gaps_by_unit(&conn, None).unwrap().is_empty());

        // Fail closed: no recorded list is reported, not presumed covered.
        let conn = build(None, true);
        assert_eq!(
            escrow_gaps_by_unit(&conn, None).unwrap().get("escunit"),
            Some(&vec!["ESCVOL".to_string()])
        );

        // No escrow registered at all: nothing to compare against, so no
        // claim is made in either direction.
        let conn = build(Some(r#"["age1alice"]"#), false);
        assert!(escrow_gaps_by_unit(&conn, None).unwrap().is_empty());
    }
    use tempfile::TempDir;

    /// Issue #73 / ADR-0006: the three advisory surfaces that print a
    /// copies/locations pair must all see a recorded warehouse deposit.
    /// A unit whose second copy is a deposit is NOT at fire risk and is
    /// NOT single-location, and saying otherwise sends the operator to
    /// buy a tape they do not need.
    mod warehouse_deposits_count {
        use super::*;

        #[test]
        fn copies_rows_counts_the_deposit() {
            let (conn, _unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            let rows = copies_rows(&conn, Some("photos")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, 2, "copies must include the warehouse deposit");
            assert_eq!(rows[0].2, 2, "locations must include the warehouse");
        }

        #[test]
        fn fire_risk_rows_counts_the_deposit() {
            let (conn, _unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            // min_copies = 3 keeps the unit in the at-risk set either way,
            // so the assertion is about the COUNT, not about membership.
            // The fixture unit has no dotfile and no archive set, so the
            // resolved threshold IS the default (issue #106).
            let mut config = Config::default();
            config.defaults.min_copies = 3;
            let rows = fire_risk_rows(&conn, &config).unwrap();
            let row = rows
                .iter()
                .find(|r| r.unit == "photos")
                .expect("photos listed");
            assert_eq!(row.copies, 2, "copies must include the warehouse deposit");
            assert_eq!(row.locations, 2, "locations must include the warehouse");
        }

        /// Issue #106, the defect itself: an archive set demanding MORE
        /// copies than the global default must put the unit at risk. Before
        /// this, fire-risk applied `defaults.min_copies` (then named `min_copies_for_tape_only`) to
        /// every unit while `audit` resolved per unit — so the two commands
        /// answered the same question differently, and the one an operator
        /// glances at was the wrong one.
        #[test]
        fn fire_risk_uses_the_units_archive_set_threshold_not_the_global_default() {
            let (conn, unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            // The unit has 2 copies. Global default says 2 = fine; the
            // archive set it belongs to demands 3.
            conn.execute(
                "INSERT INTO archive_sets (name, min_copies) VALUES ('strict', 3)",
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
            config.defaults.min_copies = 2;

            let rows = fire_risk_rows(&conn, &config).unwrap();
            let row = rows
                .iter()
                .find(|r| r.unit == "photos")
                .expect("the archive set demands 3 copies and the unit has 2 — it is at risk");
            assert_eq!(
                row.copy_floor,
                Some(3),
                "the reported threshold must be the RESOLVED one, not the global default"
            );
            assert_eq!(row.risk, FireRisk::BelowMinimum);

            // ADR-0012 item 208, OQ5: the JSON key carrying that threshold
            // is the copy floor's name, not the `min_copies` setting's.
            let json = fire_risk_json(&rows);
            let unit = json["units"]
                .as_array()
                .unwrap()
                .iter()
                .find(|u| u["unit"] == "photos")
                .expect("photos in the JSON");
            assert_eq!(unit["copy_floor"], 3, "{json}");
            assert!(unit.get("min_copies").is_none(), "{json}");
        }

        /// The other direction, so the test above cannot pass by simply
        /// reporting everything: an archive set demanding FEWER copies than
        /// the global default must take the unit OUT of the at-risk set.
        #[test]
        fn fire_risk_respects_an_archive_set_that_is_laxer_than_the_default() {
            let (conn, unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            conn.execute(
                "INSERT INTO archive_sets (name, min_copies) VALUES ('lax', 1)",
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
            config.defaults.min_copies = 5;

            let rows = fire_risk_rows(&conn, &config).unwrap();
            assert!(
                !rows.iter().any(|r| r.unit == "photos"),
                "a unit meeting its own archive set's min_copies=1 is not at risk, \
                 whatever the global default says: {rows:?}"
            );
        }

        /// A unit whose policy will not resolve must be LISTED, not skipped.
        /// Skipping reproduces the silent-pass class #59 removed from
        /// `audit`: the tool cannot tell whether the unit is covered, which
        /// is strictly worse than knowing it is not.
        #[test]
        fn fire_risk_lists_a_unit_whose_policy_will_not_resolve() {
            let (conn, unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            // A dangling archive_set_id makes `policy::resolve` fail (#105).
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "UPDATE units SET archive_set_id = 9999 WHERE id = ?1",
                params![unit_id],
            )
            .unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

            let rows = fire_risk_rows(&conn, &Config::default()).unwrap();
            let row = rows
                .iter()
                .find(|r| r.unit == "photos")
                .expect("an unresolvable unit must not vanish from the risk report");
            assert!(matches!(row.risk, FireRisk::PolicyUnresolvable(_)));
            assert_eq!(
                row.copy_floor, None,
                "no threshold is known, and reporting one would be a guess"
            );
        }

        #[test]
        fn fire_risk_drops_a_unit_whose_second_copy_is_a_deposit() {
            let (conn, _unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            let mut config = Config::default();
            config.defaults.min_copies = 2;
            let rows = fire_risk_rows(&conn, &config).unwrap();
            assert!(
                !rows.iter().any(|r| r.unit == "photos"),
                "a unit with a tape copy AND a warehouse deposit meets min_copies=2: {rows:?}"
            );
        }

        #[test]
        fn tape_only_rows_counts_the_deposit() {
            let (conn, _unit_id, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("tape_only");
            let rows = tape_only_rows(&conn, Some("photos")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, 2, "copies must include the warehouse deposit");
            assert_eq!(rows[0].2, 2, "locations must include the warehouse");
        }
    }

    /// Two active units under one temp root: one left clean after its
    /// snapshot, one mutated (a new file) after its snapshot — full
    /// migrations + a real `snapshot_create`, so this exercises the exact
    /// `fingerprint::classify` path `dirty_rows` calls, not a hand-rolled
    /// substitute.
    fn setup_two_units(root: &TempDir) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();

        let clean_dir = root.path().join("clean_unit");
        let dirty_dir = root.path().join("dirty_unit");
        std::fs::create_dir_all(&clean_dir).unwrap();
        std::fs::create_dir_all(&dirty_dir).unwrap();
        std::fs::write(clean_dir.join("f.txt"), b"hello").unwrap();
        std::fs::write(dirty_dir.join("f.txt"), b"hello").unwrap();

        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
             VALUES ('u-clean', 'clean_unit', ?1, ?2, 'mtime_size', 1, 'active')",
            params![tid, clean_dir.to_string_lossy().to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
             VALUES ('u-dirty', 'dirty_unit', ?1, ?2, 'mtime_size', 1, 'active')",
            params![tid, dirty_dir.to_string_lossy().to_string()],
        )
        .unwrap();

        crate::staging::snapshot_create(&conn, "clean_unit", &Config::default()).unwrap();
        crate::staging::snapshot_create(&conn, "dirty_unit", &Config::default()).unwrap();
        // Both written: a snapshot still `created` reads Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        // Mutate dirty_unit's directory after its snapshot was taken.
        std::fs::write(dirty_dir.join("g.txt"), b"new file").unwrap();

        conn
    }

    #[test]
    fn dirty_rows_reports_clean_and_dirty_units_separately() {
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);

        let rows = dirty_rows(&conn, None, &[]).unwrap();
        assert_eq!(rows.len(), 2);

        let clean = rows.iter().find(|r| r.name == "clean_unit").unwrap();
        assert_eq!(clean.state, "clean");
        assert!(clean.added.is_empty() && clean.removed.is_empty() && clean.modified.is_empty());

        let dirty = rows.iter().find(|r| r.name == "dirty_unit").unwrap();
        assert_eq!(dirty.state, "dirty");
        assert_eq!(dirty.added, vec!["g.txt".to_string()]);
    }

    #[test]
    fn dirty_rows_honors_the_unit_filter() {
        // The bug this fixes: the old parameter was named `_unit_filter`
        // and never consulted, so `--unit` silently did nothing.
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);

        let rows = dirty_rows(&conn, Some("dirty_unit"), &[]).unwrap();
        assert_eq!(rows.len(), 1, "--unit must narrow to exactly one unit");
        assert_eq!(rows[0].name, "dirty_unit");
        assert_eq!(rows[0].state, "dirty");

        let rows = dirty_rows(&conn, Some("clean_unit"), &[]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "clean_unit");
        assert_eq!(rows[0].state, "clean");
    }

    /// ADR-0012 items 212 and 220: a `--unit` naming no unit is an error in
    /// every report that takes one, never an empty report (`report copies
    /// --unit nope` printed nothing and exited 0). A unit that exists but
    /// matches nothing (here: not tape-only) is still an empty report.
    #[test]
    fn every_report_refuses_a_unit_that_does_not_exist() {
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);
        let config = Config::default();
        let unit = Some("nope".to_string());
        for command in [
            ReportCommands::Copies { unit: unit.clone() },
            ReportCommands::TapeOnly { unit: unit.clone() },
            ReportCommands::Dirty { unit: unit.clone() },
            ReportCommands::Age { unit: unit.clone() },
        ] {
            for json in [false, true] {
                let err = run(&conn, &config, &command, json)
                    .expect_err(&format!("{command:?} --json={json} must refuse"));
                assert!(
                    matches!(err, crate::error::TapectlError::UnitNotFound(ref n) if n == "nope"),
                    "{command:?}: {err}"
                );
            }
        }
        // Positive control: a unit that exists runs, even where nothing matches.
        let known = Some("clean_unit".to_string());
        for command in [
            ReportCommands::Copies {
                unit: known.clone(),
            },
            ReportCommands::TapeOnly {
                unit: known.clone(),
            },
            ReportCommands::Dirty {
                unit: known.clone(),
            },
            ReportCommands::Age {
                unit: known.clone(),
            },
        ] {
            run(&conn, &config, &command, true).unwrap_or_else(|e| panic!("{command:?}: {e}"));
        }
    }

    /// ADR-0012 items 208 and 212 (OQ5): the JSON says `never_archived`,
    /// never "new"; the row keeps "new", which `status` sorts by.
    #[test]
    fn dirty_json_names_a_never_archived_unit_so() {
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);
        let mut rows = dirty_rows(&conn, None, &[]).unwrap();
        rows[0].state = "new";
        let json = dirty_json(&rows);
        assert_eq!(json[0]["state"], "never_archived", "{json}");
        assert_eq!(rows[0].state, "new", "the row keeps its value");
        let states: Vec<&str> = json
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["state"].as_str().unwrap())
            .collect();
        assert!(!states.contains(&"new"), "{json}");
        assert!(
            states.contains(&"clean") || states.contains(&"dirty"),
            "{json}"
        );
    }

    /// ADR-0012 item 212: a `--volume` naming no volume is an error (exit 2,
    /// `VolumeNotFound`), never an empty report, in both reports that take
    /// one; a volume that exists but has nothing recorded still runs.
    #[test]
    fn verify_status_and_health_refuse_a_volume_that_does_not_exist() {
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status)
             VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 1000, 'initialized')",
            [],
        )
        .unwrap();
        let config = Config::default();
        let nope = Some("nope".to_string());
        for command in [
            ReportCommands::VerifyStatus {
                volume: nope.clone(),
            },
            ReportCommands::Health {
                volume: nope.clone(),
            },
        ] {
            for json in [false, true] {
                let err = run(&conn, &config, &command, json)
                    .expect_err(&format!("{command:?} --json={json} must refuse"));
                assert!(
                    matches!(err, crate::error::TapectlError::VolumeNotFound(ref l) if l == "nope"),
                    "{command:?}: {err}"
                );
            }
        }
        let known = Some("L6-0001".to_string());
        for command in [
            ReportCommands::VerifyStatus {
                volume: known.clone(),
            },
            ReportCommands::Health {
                volume: known.clone(),
            },
        ] {
            for json in [false, true] {
                run(&conn, &config, &command, json).unwrap_or_else(|e| panic!("{command:?}: {e}"));
            }
        }
    }

    /// ADR-0012 item 212: `report capacity --per-volume` and `report age`
    /// are render-kit tables: borderless, one header case, the written
    /// figure binary and the capacity decimal, times in UTC.
    #[test]
    fn capacity_and_age_are_borderless_tables() {
        let t = capacity_table(
            &[(
                "L6-0001".to_string(),
                2_500_000_000_000,
                1_073_741_824,
                "sealed".to_string(),
            )],
            None,
        );
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["Volume", "Status", "Used"],
            "{t}"
        );
        assert!(
            lines[1].contains("1.0 GiB") && lines[1].contains("2.50 TB"),
            "{t}"
        );
        let t = age_table(
            &[(
                "photos".to_string(),
                3,
                "current".to_string(),
                "2026-11-04 10:30:59".to_string(),
            )],
            None,
        );
        assert!(t.lines().next().unwrap().starts_with("Unit"), "{t}");
        assert!(
            t.contains("v3") && t.contains("2026-11-04 10:30 UTC"),
            "{t}"
        );
        assert!(!t.contains('|') && !t.contains('+'), "{t}");
    }

    #[test]
    fn report_dirty_runs_end_to_end_in_both_output_modes() {
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);
        report_dirty(&conn, None, false, &[]).expect("plain output must succeed");
        report_dirty(&conn, Some("clean_unit"), true, &[]).expect("json output must succeed");
    }

    /// Issue #89 / ADR-0004: `copies_rows` must re-qualify eligibility at
    /// USE time via the shared `policy::coverage::eligible` predicate, the
    /// same rule the gates (`unit mark-tape-only`, `snapshot
    /// mark-reclaimable`) apply — see that function's doc comment and
    /// `report_fire_risk`'s inline comment for why the predicate has to
    /// live inside a `CASE` here rather than a join condition (this query
    /// LEFT JOINs volumes and must keep a zero-copy unit visible).
    mod adr0004_copy_eligibility {
        use super::*;

        /// tenant + unit (no `current_path` — this scan never touches
        /// disk) + one 'current' snapshot + one 'staged' stage_set
        /// completed-written to two volumes: `{name}-SEALED` (always
        /// `sealed`) and `{name}-OTHER` (status = `second_volume_status`).
        /// Mirrors
        /// `unit::command_tests::adr0004_copy_eligibility::setup_unit_with_two_volumes`
        /// and `audit::tests::setup_unit_with_two_volumes` — duplicated
        /// rather than shared, consistent with this crate's existing
        /// per-file test-fixture convention.
        fn setup_unit_with_two_volumes(name: &str, second_volume_status: &str) -> Connection {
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

            conn
        }

        fn assert_copies_rows_excludes_status(status: &str) {
            let name = format!("rep-{status}");
            let conn = setup_unit_with_two_volumes(&name, status);
            let rows = copies_rows(&conn, Some(&name)).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, 1, "a {status} second volume must not count");
        }

        #[test]
        fn copies_rows_excludes_a_quarantined_volume() {
            assert_copies_rows_excludes_status("quarantined");
        }

        #[test]
        fn copies_rows_excludes_a_retired_volume() {
            assert_copies_rows_excludes_status("retired");
        }

        #[test]
        fn copies_rows_excludes_an_erased_volume() {
            assert_copies_rows_excludes_status("erased");
        }

        #[test]
        fn copies_rows_counts_two_sealed_volumes_as_two() {
            let conn = setup_unit_with_two_volumes("rep-both-sealed", "sealed");
            let rows = copies_rows(&conn, Some("rep-both-sealed")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].1, 2,
                "two sealed volumes must both count -- the guard must not false-positive"
            );
        }

        #[test]
        fn copies_rows_volume_label_list_excludes_a_non_sealed_volume() {
            // The GROUP_CONCAT column must agree with the copies count it
            // sits next to -- a report line claiming "1 copy" must not
            // then list two volume labels as if both still counted.
            let conn = setup_unit_with_two_volumes("rep-label-list", "quarantined");
            let rows = copies_rows(&conn, Some("rep-label-list")).unwrap();
            assert_eq!(rows.len(), 1);
            let volumes = rows[0].3.as_deref().unwrap_or("");
            assert!(
                volumes.contains("rep-label-list-SEALED"),
                "the sealed volume must still be listed: {volumes}"
            );
            assert!(
                !volumes.contains("rep-label-list-OTHER"),
                "the quarantined volume must not be listed: {volumes}"
            );
        }

        /// Issue #236 finding 2: the label promises "tapes holding ANY
        /// version", but the query used to filter that list through
        /// `eligible` (sealed-only) -- the SAME narrower predicate `copies`
        /// itself already uses, not the wider `in_service` question the
        /// escrow line three lines below asks of the SAME volume. An `active`
        /// volume (a tape `volume import` describes: `in_service` but not
        /// `eligible`) genuinely holds a version and must appear, listed in
        /// the additive `volumes_not_eligible` sibling (6th field) rather
        /// than baked into `volumes` itself as a `*` marker -- a raw fact
        /// carries no display annotation (the finding-5 rule) -- and not be
        /// silently dropped the way a `quarantined`/`retired`/`erased`
        /// volume correctly still is
        /// (`copies_rows_volume_label_list_excludes_a_non_sealed_volume`
        /// above pins that those stay excluded under `in_service` too).
        #[test]
        fn copies_rows_volume_label_list_includes_an_active_volume_marked_not_eligible() {
            let conn = setup_unit_with_two_volumes("rep-active", "active");
            let rows = copies_rows(&conn, Some("rep-active")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].1, 1,
                "an `active` second volume must not count as a copy"
            );
            let volumes = rows[0].3.as_deref().unwrap_or("");
            assert!(
                volumes.contains("rep-active-SEALED"),
                "the sealed volume must still be listed: {volumes}"
            );
            assert!(
                volumes.contains("rep-active-OTHER"),
                "the `active` volume must be listed too: {volumes}"
            );
            assert!(
                !volumes.contains('*'),
                "the raw `volumes` fact must carry no display marker: {volumes}"
            );
            let not_eligible = rows[0].5.as_deref().unwrap_or("");
            assert_eq!(
                not_eligible, "rep-active-OTHER",
                "the ineligible subset is named separately, not folded into `volumes`"
            );
        }

        /// The table renderer applies the `*` marker FROM the two clean
        /// lists `copies_rows` returns -- proven directly, since
        /// `report_copies`'s own printing is not otherwise assertable
        /// without capturing stdout.
        #[test]
        fn mark_ineligible_volumes_flags_only_the_named_subset() {
            assert_eq!(
                mark_ineligible_volumes("A,B,C", "B"),
                "A,B*,C",
                "only the named label gets the marker"
            );
            assert_eq!(
                mark_ineligible_volumes("A,B", ""),
                "A,B",
                "an empty ineligible list marks nothing"
            );
            assert_eq!(mark_ineligible_volumes("", ""), "");
        }

        #[test]
        fn report_copies_and_report_fire_risk_run_end_to_end_without_panicking() {
            // report_fire_risk shares the same CASE-in-aggregate fix but
            // has no extracted rows function to unit-test directly (it
            // filters units below min_copies rather than listing them
            // all) -- this at least exercises it end-to-end over a
            // fixture with a disqualified copy, so a regression that
            // makes the query itself invalid (bad SQL, wrong arity) is
            // still caught.
            let conn = setup_unit_with_two_volumes("rep-e2e", "quarantined");
            let config = Config::default();
            report_copies(&conn, Some("rep-e2e"), false).expect("plain output must succeed");
            report_copies(&conn, Some("rep-e2e"), true).expect("json output must succeed");
            report_fire_risk(&conn, &config, false).expect("fire-risk plain output must succeed");
            report_tape_only(&conn, Some("rep-e2e"), false)
                .expect("tape-only plain output must succeed");
        }
    }

    /// Issue #90: `report reclaimable` must run end-to-end in both
    /// output modes, and must not perturb `report compaction-candidates`
    /// -- the whole reason it is a sibling report rather than an
    /// extension of that one.
    mod supersedable {
        use super::*;
        use crate::policy::reclaimable::tests::setup;

        fn summary_for(conn: &Connection) -> serde_json::Value {
            let found = crate::policy::reclaimable::candidates(conn, &Config::default()).unwrap();
            reclaimable_summary(&found)
        }

        #[test]
        fn a_releasable_candidate_is_counted_and_summed() {
            let (conn, _unit) = setup("rep-sup-ok", 2, "sealed", "active");
            let s = summary_for(&conn);
            assert_eq!(s["reclaimable"], 1);
            // ADR-0012 item 209: the count is named for the command.
            assert!(s.get("supersedable").is_none(), "{s}");
            assert_eq!(s["releasable"], 1);
            assert_eq!(s["total_freeable_bytes"], 1000);
            let row = &s["candidates"][0];
            assert_eq!(row["unit"], "rep-sup-ok");
            assert_eq!(row["version"], 1);
            assert_eq!(row["superseding_version"], 2);
            assert_eq!(row["freeable_bytes"], 1000);
            assert_eq!(row["releasable"], true);
            assert!(row["blocked_reason"].is_null());

            report_reclaimable(&conn, &Config::default(), false).unwrap();
            report_reclaimable(&conn, &Config::default(), true).unwrap();
        }

        /// A blocked candidate carries the gate's own refusal text AND
        /// its byte figure (what clearing the blocker would buy), but
        /// must NOT be summed into the advertised total.
        #[test]
        fn a_blocked_candidate_reports_its_reason_and_bytes_but_is_not_summed() {
            let (conn, _unit) = setup("rep-sup-blocked", 2, "quarantined", "active");
            let s = summary_for(&conn);
            assert_eq!(s["reclaimable"], 1);
            assert_eq!(s["releasable"], 0);
            assert_eq!(
                s["total_freeable_bytes"], 0,
                "blocked bytes must never be advertised as available"
            );
            let row = &s["candidates"][0];
            assert_eq!(row["releasable"], false);
            assert_eq!(row["freeable_bytes"], 1000);
            assert!(
                row["blocked_reason"]
                    .as_str()
                    .unwrap()
                    .contains("has 1 copies, needs 2"),
                "{row}"
            );

            report_reclaimable(&conn, &Config::default(), false).unwrap();
            report_reclaimable(&conn, &Config::default(), true).unwrap();
        }

        #[test]
        fn empty_case_renders() {
            let (conn, _unit) = setup("rep-sup-single", 1, "sealed", "active");
            report_reclaimable(&conn, &Config::default(), false).unwrap();
        }

        #[test]
        fn compaction_candidates_still_runs_unchanged() {
            let (conn, _unit) = setup("rep-sup-compact", 2, "sealed", "active");
            report_compaction_candidates(&conn, &Config::default(), false).unwrap();
        }
    }

    /// Issue #352: `report summary` said "Pending: 4 stage set(s) awaiting
    /// write" for four stage sets each written twice (they stay `staged`
    /// until `stage clean` releases them), "Volumes: 2 active" for two
    /// SEALED volumes, and "Tenants: 3" for two tenants plus the operator.
    mod issue352_summary_says_what_it_counts {
        use super::*;

        fn add_unit(
            conn: &Connection,
            tenant_id: i64,
            name: &str,
            archive_set: Option<i64>,
        ) -> i64 {
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status, archive_set_id)
                 VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active', ?4)",
                params![format!("uuid-{name}"), name, tenant_id, archive_set],
            )
            .unwrap();
            conn.last_insert_rowid()
        }

        /// One `staged` stage set of a v1 snapshot in `snapshot_status`,
        /// completed-written to each of `volumes`.
        fn add_staged_set(conn: &Connection, unit_id: i64, snapshot_status: &str, volumes: &[i64]) {
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', ?2, '/src')",
                params![unit_id, snapshot_status],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices, total_encrypted_size)
                 VALUES (?1, 'staged', 524288, 1, 2048)",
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

        fn add_volume(conn: &Connection, label: &str, status: &str) -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, bytes_written, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 1024, ?2)",
                params![label, status],
            )
            .unwrap();
            conn.last_insert_rowid()
        }

        /// The operator plus two tenants; two sealed volumes and a retired
        /// one; four staged sets:
        ///   - `docs`   written to both sealed volumes: 2 of 2 copies, owes none;
        ///   - `photos` written to one: 1 of 2, owes a copy;
        ///   - `music`  never written (snapshot still `created`): owes a copy;
        ///   - `vault`  written to both, but its archive set's `min_copies`
        ///     is 3 — the RESOLVED policy, not the default — so it owes one.
        fn fixture() -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('operator', 1, 'active')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
                [],
            )
            .unwrap();
            let alice = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('bob', 0, 'active')",
                [],
            )
            .unwrap();
            let bob = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO archive_sets (name, min_copies) VALUES ('triple', 3)",
                [],
            )
            .unwrap();
            let triple = conn.last_insert_rowid();

            let va = add_volume(&conn, "L6-A", "sealed");
            let vb = add_volume(&conn, "L6-B", "sealed");
            add_volume(&conn, "L6-OLD", "retired");

            let docs = add_unit(&conn, alice, "docs", None);
            add_staged_set(&conn, docs, "current", &[va, vb]);
            let photos = add_unit(&conn, alice, "photos", None);
            add_staged_set(&conn, photos, "current", &[va]);
            let music = add_unit(&conn, bob, "music", None);
            add_staged_set(&conn, music, "created", &[]);
            let vault = add_unit(&conn, bob, "vault", Some(triple));
            add_staged_set(&conn, vault, "current", &[va, vb]);
            conn
        }

        #[test]
        fn pending_rows_are_the_stage_sets_that_still_owe_a_copy() {
            let conn = fixture();
            let config = Config::default();
            let rows = crate::cli::stage::stage_set_rows(
                &conn,
                &config,
                crate::cli::stage::Shown::Status("staged"),
            )
            .unwrap();
            assert_eq!(rows.len(), 4, "every staged set is accounted for: {rows:?}");
            let owing: Vec<(&str, i64, Option<i64>)> = rows
                .iter()
                .filter(|r| r.owing)
                .map(|r| (r.unit.as_str(), r.copies, r.copy_floor))
                .collect();
            assert_eq!(
                owing,
                vec![
                    ("music", 0, Some(2)),
                    ("photos", 1, Some(2)),
                    ("vault", 2, Some(3)),
                ],
                "docs (2 of 2 copies) owes nothing; vault's archive set asks for 3"
            );
        }

        /// ADR-0012 2026-10-12 item 43: a tape-only unit's staged set owes
        /// copies up to the one tape-only rule's floor. `docs` holds 2 of
        /// its 2 — owing nothing while active (the fixture's test above,
        /// the positive control) — and owes a copy once tape-only at 3x.
        #[test]
        fn a_tape_only_units_stage_set_owes_up_to_the_multiplied_floor() {
            let conn = fixture();
            conn.execute(
                "UPDATE units SET status = 'tape_only' WHERE name = 'docs'",
                [],
            )
            .unwrap();
            let mut config = Config::default();
            config.compaction.tape_only_safety_multiplier = 3;
            let rows = crate::cli::stage::stage_set_rows(
                &conn,
                &config,
                crate::cli::stage::Shown::Status("staged"),
            )
            .unwrap();
            let docs = rows.iter().find(|r| r.unit == "docs").unwrap();
            assert_eq!((docs.copies, docs.copy_floor), (2, Some(6)));
            assert!(docs.owing);
            let photos = rows.iter().find(|r| r.unit == "photos").unwrap();
            assert_eq!(
                photos.copy_floor,
                Some(2),
                "an active unit is not multiplied"
            );
        }

        #[test]
        fn summary_text_says_what_each_count_counts() {
            let conn = fixture();
            let summary = summarize(&conn, &Config::default()).unwrap();
            assert_eq!(
                summary.text_lines(),
                vec![
                    "tapectl summary".to_string(),
                    "  Tenants:    2 (the operator not counted)".to_string(),
                    "  Units:      4 active".to_string(),
                    "  Snapshots:  4".to_string(),
                    // Issue #363: `initialized` (provisioned, nothing
                    // written yet) is not counted either, and now says so.
                    "  Volumes:    2 holding data (unwritten, retired, erased and \
                     quarantined not counted)"
                        .to_string(),
                    "  Writes:     5 completed".to_string(),
                    "  Total data: 2.0 KiB on tape".to_string(),
                    "  Staging:    4 stage set(s) held, 3 still owe a copy (`tapectl stage \
                     list --owing` lists them)"
                        .to_string(),
                ]
            );
        }

        /// The session the issue was found in: every staged set already
        /// has its copies. Nothing is pending; the sets are only waiting
        /// to be released.
        #[test]
        fn fully_copied_stage_sets_are_not_reported_as_owing() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            let va = add_volume(&conn, "L6-A", "sealed");
            let vb = add_volume(&conn, "L6-B", "sealed");
            for name in ["a", "b", "c", "d"] {
                let unit = add_unit(&conn, tid, name, None);
                add_staged_set(&conn, unit, "current", &[va, vb]);
            }

            let summary = summarize(&conn, &Config::default()).unwrap();
            assert_eq!(
                summary.text_lines().last().unwrap(),
                "  Staging:    4 stage set(s) held, none owe a copy of their own version \
                 (`tapectl stage clean` decides which can be released)"
            );
            assert!(crate::cli::stage::stage_set_rows(
                &conn,
                &Config::default(),
                crate::cli::stage::Shown::Status("staged")
            )
            .unwrap()
            .iter()
            .all(|r| !r.owing));
        }

        /// A held stage set's own version can have every copy while its
        /// UNIT still falls short on another current version — here v1,
        /// whose stage set is long released, lost a copy; v2 is staged with
        /// 2 of 2. `stage clean` scores the unit (the MIN across current
        /// versions) and keeps v2, so neither report may say it releases
        /// them: they name the command that decides, and promise nothing.
        #[test]
        fn a_version_with_its_copies_is_not_promised_a_release() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            let va = add_volume(&conn, "L6-A", "sealed");
            let vb = add_volume(&conn, "L6-B", "sealed");
            let unit = add_unit(&conn, tid, "photos", None);
            for (version, ss_status, volumes) in
                [(1, "cleaned", vec![va]), (2, "staged", vec![va, vb])]
            {
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, ?2, 'full', 'current', '/src')",
                    params![unit, version],
                )
                .unwrap();
                let snap = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices,
                                             total_encrypted_size)
                     VALUES (?1, ?2, 524288, 1, 2048)",
                    params![snap, ss_status],
                )
                .unwrap();
                let ss = conn.last_insert_rowid();
                for vol in volumes {
                    conn.execute(
                        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                         VALUES (?1, ?2, ?3, 'completed')",
                        params![ss, snap, vol],
                    )
                    .unwrap();
                }
            }

            let rows = crate::cli::stage::stage_set_rows(
                &conn,
                &Config::default(),
                crate::cli::stage::Shown::Status("staged"),
            )
            .unwrap();
            assert_eq!(rows.len(), 1, "only v2 is held: {rows:?}");
            assert!(!rows[0].owing, "v2 has 2 of 2 copies: {rows:?}");

            let staging_line = summarize(&conn, &Config::default())
                .unwrap()
                .text_lines()
                .pop()
                .unwrap();
            assert_eq!(
                staging_line,
                "  Staging:    1 stage set(s) held, none owe a copy of their own version \
                 (`tapectl stage clean` decides which can be released)"
            );
            assert_eq!(
                crate::cli::stage::held_but_not_owing_line(&rows).as_deref(),
                Some(
                    "1 more stage set has every copy its own version needs and is only held \
                     in staging (`tapectl stage clean` decides whether it can be released)"
                )
            );
        }
    }

    /// Issue #96: the volume-status drift. Five inventory/capacity queries
    /// and `report compaction-candidates` filtered `volumes.status IN
    /// ('active','full')` — a set no v2 write ever leaves behind, since
    /// `SealedPending::confirm` writes `sealed`
    /// (`docs/design/layout-session.md`: `blank -> initialized -> active ->
    /// sealed`). Against a v2-only catalog every one of them returned the
    /// empty set. These tests pin BOTH halves of the ruling: the
    /// inventory/capacity surfaces must count `sealed` AND keep imported
    /// `active`, while compaction must be `sealed`-only. (`full` left the
    /// schema in migration 032: nothing ever wrote it.)
    mod issue96_volume_status_drift {
        use super::*;

        /// One volume of `status` holding `bytes_written` of media, of which
        /// `live` bytes belong to a `current` snapshot and `reclaimable`
        /// bytes to a `reclaimable` one. Every write is `completed`, so the
        /// only thing standing between this volume and each query under test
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
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 1000, ?2, ?3)",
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
                 VALUES ('u-96r', 'u96r', ?1, 'mtime_size', 1, 'active')",
                params![tid],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            (conn, unit_id)
        }

        // --- Group A: compaction is sealed-only -------------------------

        #[test]
        fn compaction_rows_see_a_sealed_volume() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "SEAL01", "sealed", 1000, 100, 900);

            let rows = compaction_candidate_rows(&conn).unwrap();
            assert_eq!(
                rows.len(),
                1,
                "a sealed volume must be evaluated, got {rows:?}"
            );
            assert_eq!(
                rows[0],
                CompactionRow {
                    label: "SEAL01".into(),
                    live_bytes: 100,
                    reclaimable_bytes: 900,
                }
            );
            assert!(rows[0].is_candidate(0.50));
        }

        /// Issue #353: the ratio is slice data only. `bytes_written` (here
        /// 1000, mostly fixed metadata) is not the denominator, and a volume
        /// with nothing reclaimable is never flagged — `report
        /// compaction-candidates` and `audit` share this rule.
        #[test]
        fn compaction_rows_measure_archive_data_not_bytes_written() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "FRESH2", "sealed", 1000, 100, 0);

            let rows = compaction_candidate_rows(&conn).unwrap();
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].data_bytes(), 100);
            assert!((rows[0].utilization() - 1.0).abs() < f64::EPSILON);
            assert!(
                !rows[0].is_candidate(0.99),
                "no reclaimable data means nothing to compact, at any threshold"
            );
        }

        /// T5.3 (ADR-0012 item 288 over item 133): a volume holding a
        /// `range` is a compaction row like its neighbour, so `audit` flags it
        /// and the planner (`plan_candidates`, built from these rows) groups
        /// it. A range counts the slices it holds (`written` positions): the
        /// one seeded here holds none, so its row is as it was.
        #[test]
        fn compaction_rows_include_a_volume_holding_a_range() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "SPAN01", "sealed", 1000, 100, 900);
            seed_written_volume(&conn, unit, "WHOLE01", "sealed", 1000, 100, 900);
            let labels = |conn: &Connection| -> Vec<String> {
                compaction_candidate_rows(conn)
                    .unwrap()
                    .into_iter()
                    .map(|r| r.label)
                    .collect()
            };
            assert_eq!(labels(&conn), ["SPAN01", "WHOLE01"], "positive control");

            // A range of another live set on SPAN01.
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 99, 'full', 'staged', '/src')",
                params![unit],
            )
            .unwrap();
            let snap = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snap],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT last_insert_rowid(), ?1, id, 'range' FROM volumes WHERE label = 'SPAN01'",
                params![snap],
            )
            .unwrap();

            assert_eq!(labels(&conn), ["SPAN01", "WHOLE01"]);
            let config = Config::default();
            assert_eq!(
                plan_candidates(&conn, &config)
                    .unwrap()
                    .into_iter()
                    .map(|c| c.label)
                    .collect::<Vec<_>>(),
                ["SPAN01", "WHOLE01"],
                "the planner takes a range volume"
            );
        }

        #[test]
        fn compaction_rows_exclude_a_retired_volume() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "RET01", "retired", 1000, 100, 900);

            assert!(compaction_candidate_rows(&conn).unwrap().is_empty());
        }

        // --- Group B: inventory counts sealed AND legacy full -----------

        #[test]
        fn summary_counts_a_sealed_volume() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "SEAL02", "sealed", 1000, 100, 900);

            assert_eq!(in_service_volume_count(&conn).unwrap(), 1);
        }

        /// The regression an `eligible`-everywhere fix would introduce: an
        /// imported `active` volume is not a copy, but its physical media
        /// exists, so dropping it would silently under-report inventory.
        #[test]
        fn summary_still_counts_an_imported_active_volume() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "IMP01", "active", 1000, 100, 900);

            assert_eq!(in_service_volume_count(&conn).unwrap(), 1);
        }

        #[test]
        fn summary_excludes_retired_and_erased_volumes() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "RET02", "retired", 1000, 100, 0);
            seed_written_volume(&conn, unit, "ERA01", "erased", 1000, 100, 0);

            assert_eq!(in_service_volume_count(&conn).unwrap(), 0);
        }

        /// The summary prints the count and the byte total on one line,
        /// so they must describe the same population (issue #96). An
        /// unfiltered sum would report the retired volume's bytes beside a
        /// count of 1, which reads as "one volume holding 3000 bytes".
        #[test]
        fn summary_bytes_and_count_describe_the_same_volumes() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "SEAL05", "sealed", 1000, 100, 900);
            seed_written_volume(&conn, unit, "RET03", "retired", 2000, 100, 0);

            assert_eq!(in_service_volume_count(&conn).unwrap(), 1);
            assert_eq!(
                in_service_bytes_written(&conn).unwrap(),
                1000,
                "the retired volume's bytes must not be summed into an in-service total"
            );
        }

        #[test]
        fn capacity_totals_include_sealed_and_imported_active() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "SEAL03", "sealed", 400, 400, 0);
            seed_written_volume(&conn, unit, "IMP02", "active", 600, 600, 0);
            seed_written_volume(&conn, unit, "RET03", "retired", 9999, 100, 0);

            let (cap, written, count) = capacity_totals(&conn).unwrap();
            assert_eq!(count, 2, "sealed + active count; retired does not");
            assert_eq!(cap, 2000);
            assert_eq!(written, 1000);
        }

        /// Site 745 keeps `initialized` — a provisioned-but-unwritten tape is
        /// deliberately visible in the per-volume listing.
        #[test]
        fn per_volume_rows_list_sealed_active_and_initialized_but_not_retired() {
            let (conn, unit) = setup();
            seed_written_volume(&conn, unit, "SEAL04", "sealed", 400, 400, 0);
            seed_written_volume(&conn, unit, "IMP03", "active", 600, 600, 0);
            seed_written_volume(&conn, unit, "INIT01", "initialized", 0, 0, 0);
            seed_written_volume(&conn, unit, "RET04", "retired", 100, 100, 0);

            let labels: Vec<String> = per_volume_capacity_rows(&conn)
                .unwrap()
                .into_iter()
                .map(|(l, _, _, _)| l)
                .collect();
            assert_eq!(labels, vec!["IMP03", "INIT01", "SEAL04"]);
        }
    }

    /// Issue #120: `report health` used to read only `total_corrected`,
    /// which some drives (a real HP LTO-6, see
    /// `docs/lto6-session-journal-2026-09-10.md`) leave at 0 while their ECC
    /// activity trends under `raw_log`'s other parameters instead. These
    /// exercise the rendered line directly, without a database.
    mod health_line_rendering {
        use super::*;

        /// Verbatim from the journal's "report health reports corrected=0
        /// while the drive reports 875" excerpt — same text used in
        /// `src/tape/health.rs`'s own fixture for the same bug — followed by
        /// the same drive's all-zero page 0x03
        /// (`tests/fixtures/sg_logs/hp_lto6_page_0x03.txt`'s values): the
        /// trending figures sum both pages, and since issue #322 a raw_log
        /// carrying only one of them derives `-`, not half a sum.
        const BUSY_PAGE_02: &str = "\
=== page 0x02 ===
Write error counter page [0x2]
  Errors corrected without substantial delay   = 875
  Total errors corrected                       = 0
  Total times correction algorithm processed   = 305674
  Total uncorrected errors                     = 0
=== page 0x03 ===
Read error counter page  [0x3]
  Errors corrected without substantial delay = 0
  Total times correction algorithm processed = 0
  Total uncorrected errors = 0
";

        #[test]
        fn shows_derived_fields_against_the_real_hp_lto6_fixture() {
            let line = health_line(
                "LTO6-0001",
                Some("write"),
                "2026-09-10 01:00:00",
                Some(0), // total_corrected: faithful to "Total errors corrected" = 0
                Some(0),
                Some(0),
                Some(BUSY_PAGE_02),
            );
            assert_eq!(
                line,
                "  LTO6-0001 write: 2026-09-10 01:00 UTC — uncorrected=0 corrected_total=0 \
                 corrected_no_delay=875 ecc_invocations=305674 alerts=0"
            );
        }

        /// Pre-#120 row: `raw_log` is `NULL` (older schema state) and
        /// `tape_alerts` is `NULL` (pre-#107 row) — both render as
        /// not-recorded, `n/a` and `-` respectively, never as a fabricated 0.
        #[test]
        fn renders_na_and_dash_when_nothing_to_derive_from() {
            let line = health_line(
                "LTO6-0001",
                Some("verify"),
                "2026-01-01 00:00:00",
                Some(2),
                Some(0),
                None,
                None,
            );
            assert_eq!(
                line,
                "  LTO6-0001 verify: 2026-01-01 00:00 UTC — uncorrected=0 corrected_total=2 \
                 corrected_no_delay=n/a ecc_invocations=n/a alerts=-"
            );
        }

        /// An empty (but non-NULL) `raw_log` — e.g. a collection that failed
        /// every page — is treated the same as `NULL`, not as a page with no
        /// markers that happens to parse to zero.
        #[test]
        fn empty_raw_log_string_is_also_na() {
            let line = health_line(
                "LTO6-0001",
                Some("write"),
                "2026-01-01 00:00:00",
                Some(0),
                Some(0),
                Some(0),
                Some("   \n"),
            );
            assert!(line.contains("corrected_no_delay=n/a"));
            assert!(line.contains("ecc_invocations=n/a"));
        }

        /// Issue #317's rule for every stored counter: a NULL
        /// `total_uncorrected`/`total_corrected` renders `-`, not 0.
        #[test]
        fn null_error_counters_render_as_dash_not_zero() {
            let line = health_line(
                "LTO6-0001",
                Some("verify"),
                "2026-01-01 00:00:00",
                None,
                None,
                None,
                None,
            );
            assert!(line.contains(" uncorrected=- corrected_total=- "), "{line}");
        }

        #[test]
        fn tape_alert_note_is_still_appended() {
            let line = health_line(
                "LTO6-0001",
                Some("verify"),
                "2026-09-10 02:00:00",
                Some(0),
                Some(0),
                Some(2),
                None,
            );
            assert!(line.contains("alerts=2"));
            assert!(line.contains("TAPE ALERT"));
        }
    }

    /// Issue #317, end to end: a sweep → the production writer → the
    /// `report health` query → both renderings. A sweep whose page 0x00
    /// omits 0x2e renders `alerts=-` and JSON `null`; the mhvtl fixture,
    /// which reads 0x2e ok with nothing raised, renders `alerts=0` and `0`.
    mod health_unrecorded_alerts {
        use super::*;
        use crate::tape::log_pages::{sweep, tests::FixtureSource};

        fn record_sweep_of(conn: &Connection, src: &mut FixtureSource) {
            let (counters, raw_log) = sweep(src).health(None).expect("a health reading");
            crate::tape::health::record(
                conn,
                None,
                None,
                None,
                crate::tape::health::Reading::Verify,
                &counters,
                &raw_log,
            )
            .unwrap();
        }

        fn rendered(conn: &Connection) -> (String, serde_json::Value) {
            let rows = health_rows(conn, None).unwrap();
            assert_eq!(rows.len(), 1);
            let r = &rows[0];
            let line = health_line(
                NO_VOLUME,
                r.operation.as_deref(),
                &r.logged_at,
                r.corrected,
                r.uncorrected,
                r.tape_alerts,
                r.raw_log.as_deref(),
            );
            (line, health_json(&rows)[0]["tape_alerts"].clone())
        }

        #[test]
        fn a_sweep_without_0x2e_reports_unknown_not_zero() {
            let conn = crate::db::open_memory().unwrap();
            let mut src = FixtureSource::default();
            src.bytes
                .insert(0x00, vec![0x00, 0x00, 0x00, 0x03, 0x00, 0x02, 0x03]);
            record_sweep_of(&conn, &mut src);
            let (line, json) = rendered(&conn);
            assert!(line.ends_with(" alerts=-"), "{line}");
            assert!(!line.contains("alerts=0"), "{line}");
            assert_eq!(json, serde_json::Value::Null);
        }

        /// Positive control: the same path with 0x2e read ok says 0.
        #[test]
        fn a_sweep_with_a_clean_0x2e_reports_zero() {
            let conn = crate::db::open_memory().unwrap();
            let mut src = FixtureSource::default();
            record_sweep_of(&conn, &mut src);
            assert_eq!(src.reads.get(&0x2e), Some(&1), "0x2e was read");
            let (line, json) = rendered(&conn);
            assert!(line.ends_with(" alerts=0"), "{line}");
            assert_eq!(json, serde_json::json!(0));
        }

        /// Issue #322, end to end: a sweep whose page 0x00 omits 0x03 →
        /// the production writer → `report health`. Every figure that sums
        /// both pages renders `-` and JSON `null` — stored and re-derived
        /// alike — never 0 and never 0x02's half; `bytes` (a max over both)
        /// is `null` too. `tape_alerts`, from 0x2e which WAS read, is 0.
        #[test]
        fn a_sweep_without_0x03_reports_every_summed_counter_unknown() {
            let conn = crate::db::open_memory().unwrap();
            let mut src = FixtureSource::default();
            src.bytes
                .insert(0x00, vec![0x00, 0x00, 0x00, 0x03, 0x00, 0x02, 0x2e]);
            // Live 0x02 values, so a partial sum would show as a number.
            src.text.insert(
                0x02,
                "Write error counter page  [0x2]\n  Errors corrected without substantial delay = 875\n  \
                 Total errors corrected = 3\n  Total times correction algorithm processed = 305674\n  \
                 Total bytes processed = 4096\n  Total uncorrected errors = 1\n"
                    .to_string(),
            );
            record_sweep_of(&conn, &mut src);
            assert_eq!(src.reads.get(&0x03), None, "0x03 was never read");
            let (line, _) = rendered(&conn);
            assert!(
                line.contains(
                    " uncorrected=- corrected_total=- corrected_no_delay=- ecc_invocations=- alerts=0"
                ),
                "{line}"
            );
            let rows = health_rows(&conn, None).unwrap();
            let json = &health_json(&rows)[0];
            for key in [
                "bytes",
                "corrected",
                "uncorrected",
                "corrected_no_delay",
                "ecc_invocations",
            ] {
                assert_eq!(json[key], serde_json::Value::Null, "{key}: {json}");
            }
            assert_eq!(json["tape_alerts"], serde_json::json!(0));
        }

        /// Positive control: both pages read, the same path renders numbers.
        #[test]
        fn a_sweep_with_both_error_pages_reports_every_counter() {
            let conn = crate::db::open_memory().unwrap();
            let mut src = FixtureSource::default();
            record_sweep_of(&conn, &mut src);
            let (line, _) = rendered(&conn);
            assert!(
                line.contains(
                    " uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0"
                ),
                "{line}"
            );
            let rows = health_rows(&conn, None).unwrap();
            assert_eq!(health_json(&rows)[0]["bytes"], serde_json::json!(0));
        }
    }

    /// Issue #296 / ADR-0013 §3: `report health` after migration 021.
    mod health_attribution_rows {
        use super::*;

        /// Three readings, one per attribution state the report must render:
        ///
        /// - `V-FULL`: volume, contact, drive `SER-A`, cartridge `CART01`.
        /// - drive-only: NO volume, a contact with drive `SER-B` and no
        ///   cartridge (the reading an INNER JOIN to `volumes` dropped).
        /// - `V-OLD`: a pre-021 row — no contact, so neither drive nor
        ///   cartridge is recorded.
        ///
        /// `logged_at` is explicit so the ORDER BY is deterministic.
        pub(crate) fn seed(conn: &Connection) {
            conn.execute_batch(
                "INSERT INTO volumes (id, label, backend_type, backend_name, media_type, capacity_bytes, status)
                    VALUES (1, 'V-FULL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed'),
                           (2, 'V-OLD',  'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
                 INSERT INTO cartridges (id, barcode, media_type, nominal_capacity)
                    VALUES (10, 'CART01', 'LTO-6', 2500000000000);
                 INSERT INTO drives (id, serial) VALUES (20, 'SER-A'), (21, 'SER-B');
                 INSERT INTO cartridge_contacts (id, cartridge_id, volume_id, drive_id, operation, device)
                    VALUES (30, 10, 1, 20, 'volume write', '/dev/nst0'),
                           (31, NULL, NULL, 21, 'volume identify', '/dev/nst0');
                 INSERT INTO health_logs (volume_id, contact_id, logged_at, operation, total_uncorrected, tape_alerts)
                    VALUES (1, 30, '2026-09-22 03:00:00', 'write', 1, 0),
                           (NULL, 31, '2026-09-22 02:00:00', 'verify', 0, NULL),
                           (2, NULL, '2026-09-22 01:00:00', 'write', 0, NULL);",
            )
            .unwrap();
        }

        #[test]
        fn a_drive_only_reading_appears_and_attribution_comes_through_the_contact() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn);
            let rows = health_rows(&conn, None).unwrap();
            let got: Vec<(Option<&str>, Option<&str>, Option<&str>)> = rows
                .iter()
                .map(|r| {
                    (
                        r.volume.as_deref(),
                        r.drive_serial.as_deref(),
                        r.cartridge_barcode.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                got,
                vec![
                    (Some("V-FULL"), Some("SER-A"), Some("CART01")),
                    // The row an INNER JOIN to `volumes` silently dropped.
                    (None, Some("SER-B"), None),
                    (Some("V-OLD"), None, None),
                ]
            );
        }

        /// The filter still narrows to one volume — and so, by definition,
        /// excludes the drive-only reading. Positive control: unfiltered
        /// there are three.
        #[test]
        fn a_volume_filter_narrows_to_that_volume() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn);
            assert_eq!(health_rows(&conn, None).unwrap().len(), 3);
            let rows = health_rows(&conn, Some("V-FULL")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].volume.as_deref(), Some("V-FULL"));
        }

        /// The human line names the drive and cartridge, and renders "not
        /// recorded" as `-`, never as a guess.
        #[test]
        fn the_line_suffix_renders_unknown_as_a_dash() {
            assert_eq!(
                health_attribution(Some("SER-A"), Some("CART01")),
                " drive=SER-A cartridge=CART01"
            );
            assert_eq!(health_attribution(None, None), " drive=- cartridge=-");
        }
    }

    /// Issue #340: the first non-zero TapeAlert must be seen.
    mod tape_alert_sightings {
        use super::*;

        /// The real HP LTO-6 decode of page 0x2E (no medium loaded):
        /// every one of the 64 flags, all zero.
        const HP_LTO6_PAGE_2E: &str =
            include_str!("../../tests/fixtures/sg_logs/hp_lto6_sg0_nomedia/page_0x2e.decoded.txt");

        /// The same decode with two flags raised — 20 (Cleaning required)
        /// and 36 (Drive temperature) — the shape the gate seeds.
        fn two_raised() -> String {
            let text = HP_LTO6_PAGE_2E
                .replacen("  Cleaning required: 0", "  Cleaning required: 1", 1)
                .replacen("  Drive temperature: 0", "  Drive temperature: 1", 1);
            assert_eq!(
                text.matches(": 1").count(),
                2,
                "positive control: both substitutions landed"
            );
            text
        }

        /// One `log_page_journal` 0x2E row for a contact, ok=1, with the
        /// given decode. Every NOT NULL column supplied.
        fn journal_2e(conn: &Connection, id: i64, contact_id: i64, at: &str, decoded: &str) {
            conn.execute(
                "INSERT INTO log_page_journal
                     (id, captured_at, contact_id, device_sg, trigger, page_code, ok,
                      tool_argv, raw, decoded, tapectl_version)
                 VALUES (?1, ?2, ?3, '/dev/sg0', 'volume write', 46, 1,
                         '[\"sg_logs\"]', X'2E000140', ?4, 'test')",
                rusqlite::params![id, at, contact_id, decoded],
            )
            .unwrap();
        }

        /// The flag number is the line's ordinal, and the two places
        /// sg_logs spells the parameter code itself agree with that —
        /// pinned against the real drive's decode, not a synthetic one.
        #[test]
        fn flag_numbers_are_ordinals_and_match_the_codes_sg_logs_spells_out() {
            let lines = tape_alert_flag_lines(HP_LTO6_PAGE_2E);
            assert_eq!(lines.len(), 64, "SSC-3 TapeAlert has 64 flags");
            assert_eq!(lines[0].0, 1);
            assert_eq!(lines[0].1, "Read warning");
            assert_eq!(lines[19], (20, "Cleaning required".to_string(), false));
            assert_eq!(lines[35], (36, "Drive temperature".to_string(), false));
            // sg_logs writes the code into these names: 0x28 = 40, 0x3d = 61.
            assert_eq!(lines[39], (40, "Obsolete (28h)".to_string(), false));
            assert_eq!(
                lines[60],
                (61, "Reserved parameter code 0x3d, flag".to_string(), false)
            );
            assert_eq!(lines[63].0, 64);
            assert!(
                lines.iter().all(|(_, _, raised)| !raised),
                "the fixture is all-zero, as every real read has been"
            );
            assert!(raised_tape_alert_flags(HP_LTO6_PAGE_2E).is_empty());
        }

        #[test]
        fn raised_flags_come_back_numbered_and_named() {
            assert_eq!(
                raised_tape_alert_flags(&two_raised()),
                vec![
                    (20, "Cleaning required".to_string()),
                    (36, "Drive temperature".to_string()),
                ]
            );
            // Not a 0x2E decode at all: nothing, not a false sighting.
            assert!(raised_tape_alert_flags("    HP        Ultrium 6-SCSI    J5PZ\n").is_empty());
            assert!(raised_tape_alert_flags("").is_empty());
        }

        /// A contact whose journal shows two flags: the line carries the
        /// contact id, the command verbatim, the read's timestamp, the
        /// drive serial, the cartridge barcode and both flag numbers.
        #[test]
        fn a_raised_flag_in_the_journal_is_a_sighting_with_every_identifier() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            journal_2e(&conn, 40, 30, "2026-09-22 03:00:05", &two_raised());
            conn.execute(
                "UPDATE health_logs SET tape_alerts = 2 WHERE contact_id = 30",
                [],
            )
            .unwrap();

            let sightings = tape_alert_sightings(&conn).unwrap();
            assert_eq!(
                sightings,
                vec![TapeAlertSighting {
                    contact_id: Some(30),
                    operation: Some("volume write".into()),
                    at: "2026-09-22 03:00:05".into(),
                    drive_serial: Some("SER-A".into()),
                    cartridge_barcode: Some("CART01".into()),
                    flags: vec![
                        (20, "Cleaning required".into()),
                        (36, "Drive temperature".into())
                    ],
                    recorded_count: Some(2),
                    source: TapeAlertSource::Journal { row_id: 40 },
                    codes_from_bytes: false,
                }]
            );
            let block = tape_alert_block(&sightings);
            assert_eq!(block.len(), 2, "one sighting line, one read-to-clear note");
            // Issue #303: the line ends with what each class of flag asks —
            // here a drive flag (36) and a cleaning flag (20), worst first.
            assert_eq!(
                block[0],
                "!! TAPE ALERT contact=30 op=\"volume write\" at=2026-09-22 03:00:05 \
                 drive=SER-A cartridge=CART01 flags=20,36 (Cleaning required; Drive temperature) \
                 source=log_page_journal#40 => THE DRIVE is failing: stop writing; every tape \
                 written since is suspect | clean the drive: nothing is wrong with the data"
            );
            assert!(
                block[1].contains("read-to-clear") && block[1].contains("NEXT contact"),
                "the note says how to answer read-to-clear from the journal: {}",
                block[1]
            );
        }

        /// All zero — the state of every tape so far: no line. With a
        /// positive control that there WAS a 0x2E decode and a
        /// `tape_alerts = 0` row to look at, so "no sighting" is "looked,
        /// none raised", not "searched nothing".
        #[test]
        fn all_zero_flags_print_nothing() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            journal_2e(&conn, 41, 30, "2026-09-22 03:00:05", HP_LTO6_PAGE_2E);
            let n_2e: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM log_page_journal WHERE page_code = 46 AND ok = 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n_2e, 1, "positive control: a 0x2E decode is on record");
            let zero: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM health_logs WHERE tape_alerts = 0",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                zero, 1,
                "positive control: a recorded-and-clean reading is on record"
            );

            let sightings = tape_alert_sightings(&conn).unwrap();
            assert!(sightings.is_empty(), "{sightings:?}");
            assert!(tape_alert_block(&sightings).is_empty());
        }

        /// A `health_logs` row with `tape_alerts > 0` and no journal 0x2E
        /// row for its contact (pre-023, or a skipped insert): still
        /// surfaced, flags named from `raw_log`'s 0x2E section, attribution
        /// through the contact — here the drive-only one, so `cartridge=-`.
        #[test]
        fn a_health_row_without_a_journal_row_is_surfaced_from_raw_log() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            let raw_log = format!(
                "    HP        Ultrium 6-SCSI    J5PZ\n=== page 0x02 ===\nnothing here: 5\n\
                 === page 0x2e ===\n{}\n",
                HP_LTO6_PAGE_2E.replacen("  Hard error: 0", "  Hard error: 1", 1)
            );
            conn.execute(
                "UPDATE health_logs SET tape_alerts = 1, raw_log = ?1 WHERE contact_id = 31",
                [&raw_log],
            )
            .unwrap();

            let sightings = tape_alert_sightings(&conn).unwrap();
            assert_eq!(sightings.len(), 1, "{sightings:?}");
            let s = &sightings[0];
            assert_eq!(s.contact_id, Some(31));
            assert_eq!(s.operation.as_deref(), Some("volume identify"));
            assert_eq!(s.at, "2026-09-22 02:00:00");
            assert_eq!(s.drive_serial.as_deref(), Some("SER-B"));
            assert_eq!(s.cartridge_barcode, None);
            assert_eq!(s.flags, vec![(3, "Hard error".to_string())]);
            assert_eq!(s.recorded_count, Some(1));
            assert!(matches!(s.source, TapeAlertSource::HealthLog { .. }));
            let line = tape_alert_line(s);
            assert!(
                line.starts_with(
                    "!! TAPE ALERT contact=31 op=\"volume identify\" at=2026-09-22 02:00:00 \
                     drive=SER-B cartridge=- flags=3 (Hard error) source=health_logs#"
                ),
                "{line}"
            );
            assert!(!line.contains("DISAGREES"), "{line}");
        }

        /// One `log_page_journal` 0x2E row carrying real page BYTES (not the
        /// header-only stand-in [`journal_2e`] stores) beside its decode.
        fn journal_2e_bytes(
            conn: &Connection,
            id: i64,
            contact_id: i64,
            at: &str,
            raw: &[u8],
            decoded: &str,
        ) {
            conn.execute(
                "INSERT INTO log_page_journal
                     (id, captured_at, contact_id, device_sg, trigger, page_code, ok,
                      tool_argv, raw, decoded, tapectl_version)
                 VALUES (?1, ?2, ?3, '/dev/sg0', 'volume write', 46, 1,
                         '[\"sg_logs\"]', ?4, ?5, 'test')",
                rusqlite::params![id, at, contact_id, raw, decoded],
            )
            .unwrap();
        }

        /// Issue #303: a flag's number is its PARAMETER CODE, read from the
        /// journalled bytes. A drive that returns only the raised parameter
        /// (flag 20, Cleaning required) decodes to ONE line, which the
        /// line-order reading numbers 1 ("Read warning"'s number). From the
        /// bytes it is 20, and its verdict is cleaning.
        #[test]
        fn a_sighting_takes_each_flags_code_from_the_journalled_bytes() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            let raw = [0x2e, 0x00, 0x00, 0x05, 0x00, 0x14, 0x60, 0x01, 0x01];
            let decoded = "Tape alert page (ssc-3) [0x2e]\n  Cleaning required: 1\n";
            journal_2e_bytes(&conn, 43, 30, "2026-09-22 03:00:05", &raw, decoded);

            let sightings = tape_alert_sightings(&conn).unwrap();
            assert_eq!(sightings.len(), 1, "{sightings:?}");
            assert_eq!(
                sightings[0].flags,
                vec![(20, "Cleaning required".to_string())]
            );
            assert!(sightings[0].codes_from_bytes);
            let line = tape_alert_line(&sightings[0]);
            assert!(line.contains("flags=20 (Cleaning required)"), "{line}");
            assert!(
                line.ends_with("=> clean the drive: nothing is wrong with the data"),
                "{line}"
            );
        }

        /// A medium flag and a drive flag on one contact: both verdicts are
        /// named, the drive's first — "check the drive/medium" is gone.
        #[test]
        fn a_medium_flag_and_a_drive_flag_name_both_verdicts() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            // The real HP 0x2E bytes with flags 19 (Nearing media life) and
            // 38 (Predictive failure) raised.
            let mut raw = include_bytes!(
                "../../tests/fixtures/sg_logs/hp_lto6_sg0_fuji_ew7vwmvkf6/page_0x2e.bin"
            )
            .to_vec();
            for code in [19usize, 38] {
                raw[4 + (code - 1) * 5 + 4] = 1;
            }
            let decoded = HP_LTO6_PAGE_2E
                .replacen("  Nearing media life: 0", "  Nearing media life: 1", 1)
                .replacen("  Predictive failure: 0", "  Predictive failure: 1", 1);
            journal_2e_bytes(&conn, 44, 30, "2026-09-22 03:00:05", &raw, &decoded);

            let sightings = tape_alert_sightings(&conn).unwrap();
            assert_eq!(
                sightings[0].flags,
                vec![
                    (19, "Nearing media life".to_string()),
                    (38, "Predictive failure".to_string())
                ]
            );
            let line = tape_alert_line(&sightings[0]);
            assert!(
                line.ends_with(
                    "=> THE DRIVE is failing: stop writing; every tape written since is \
                     suspect | THE CARTRIDGE is failing: copy its data to another cartridge, \
                     then retire it"
                ),
                "{line}"
            );
        }

        /// `report health --json` carries every sighting, additively, with
        /// each flag's code, name and class.
        #[test]
        fn report_health_json_carries_the_tape_alerts_raised() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            let raw = [0x2e, 0x00, 0x00, 0x05, 0x00, 0x14, 0x60, 0x01, 0x01];
            journal_2e_bytes(
                &conn,
                45,
                30,
                "2026-09-22 03:00:05",
                &raw,
                "Tape alert page (ssc-3) [0x2e]\n  Cleaning required: 1\n",
            );
            let v = report_health_json(&conn, &[], 2.0, None).unwrap();
            let raised = v["tape_alerts_raised"].as_array().expect("an array");
            assert_eq!(raised.len(), 1, "{v}");
            assert_eq!(raised[0]["contact_id"], 30);
            assert_eq!(raised[0]["codes_from"], "bytes");
            assert_eq!(
                raised[0]["flags"],
                serde_json::json!([{"code": 20, "name": "Cleaning required", "class": "cleaning"}])
            );
            // Every existing key is still there.
            assert!(v.get("readings").is_some() && v.get("read_error_trends").is_some());
        }

        /// The journal and the capturing parser disagree on the count: the
        /// line says so (ADR-0013 §7 — a summary that cannot be told apart
        /// from the observation is how a parser bug hides).
        #[test]
        fn a_count_that_disagrees_with_the_decode_is_said_on_the_line() {
            let conn = crate::db::open_memory().unwrap();
            super::health_attribution_rows::seed(&conn);
            journal_2e(&conn, 42, 30, "2026-09-22 03:00:05", &two_raised());
            // tape_alerts stays 0 from the seed: the parser saw none.
            let sightings = tape_alert_sightings(&conn).unwrap();
            assert_eq!(sightings.len(), 1);
            assert_eq!(sightings[0].recorded_count, Some(0));
            let line = tape_alert_line(&sightings[0]);
            assert!(
                line.contains("health_logs.tape_alerts=0 DISAGREES"),
                "{line}"
            );
        }
    }

    // ---- issue #185: the move a reader can actually read ----

    /// #185 made move events carry location NAMES on both sides (ADR-0012).
    /// This pins that the default output shows them, which it did not: the
    /// renderer dropped both values, so the fix was observable only through
    /// `--json`.
    #[test]
    fn a_move_event_renders_both_location_names() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "cartridge",
            Some("A001L6"),
            "moved",
            Some("location"),
            Some("home"),
            Some("bank"),
        );
        assert_eq!(
            line, "2026-09-16 12:00 UTC cartridge/A001L6 moved.location: home \u{2192} bank",
            "a reader must be able to see what the location changed from, \
             which is the whole point of ADR-0012's names-on-both-sides rule"
        );
    }

    /// A cartridge that was in no location before the move: the old side is
    /// NULL and must read as a real transition, not as a missing word.
    #[test]
    fn an_unlocated_move_renders_none_on_the_old_side() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "volume",
            Some("VOL-A"),
            "moved",
            Some("location"),
            None,
            Some("vault"),
        );
        assert!(
            line.ends_with("moved.location: (none) \u{2192} vault"),
            "got: {line}"
        );
    }

    /// An event carrying neither value (a creation, a deletion) renders
    /// exactly as it always did — the new clause appears only where there is
    /// something to say.
    #[test]
    fn an_event_with_no_values_renders_unchanged() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "volume",
            Some("VOL-A"),
            "created",
            None,
            None,
            None,
        );
        assert_eq!(line, "2026-09-16 12:00 UTC volume/VOL-A created");
    }

    // ---- issue #236 finding 4: a bare payload (no `field`) is not a
    // transition, and must never render an arrow to "(none)" ----

    /// The exact shape `binding::mount_and_record` logs for `displaced`:
    /// `field = None`, `old_value = Some(label)`, `new_value = None`. The
    /// pre-#236 renderer applied the transition arrow unconditionally,
    /// producing "displaced: L6-0004 → (none)" -- false: the cartridge did
    /// not go to nothing, it now holds the new volume. With no `field`,
    /// this is a payload, not a "before" half, and must render as a plain
    /// suffix.
    #[test]
    fn a_displaced_event_with_no_field_never_renders_an_arrow_to_none() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "cartridge",
            Some("A001L6"),
            "displaced",
            None,
            Some("L6-0004"),
            None,
        );
        assert_eq!(
            line, "2026-09-16 12:00 UTC cartridge/A001L6 displaced: L6-0004",
            "a fieldless old_value is a payload, not a transition's dangling \
             other half: {line}"
        );
        assert!(
            !line.contains("(none)"),
            "must never assert the cartridge went to nothing: {line}"
        );
    }

    /// The exact shape `write::abort_write`/`write::resume` log for
    /// `write_aborted`: `field = None`, `old_value = None`, `new_value =
    /// Some(prose)`.
    #[test]
    fn a_write_aborted_event_with_no_field_renders_the_reason_alone() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "volume",
            Some("L6-0004"),
            "write_aborted",
            None,
            None,
            Some("operator abandoned the unfinished write session (`volume abort`)"),
        );
        assert_eq!(
            line,
            "2026-09-16 12:00 UTC volume/L6-0004 write_aborted: operator abandoned the \
             unfinished write session (`volume abort`)"
        );
        assert!(!line.contains("(none)"), "{line}");
        assert!(
            !line.contains('\u{2192}'),
            "no field means no transition: {line}"
        );
    }

    /// The exact shape `quarantine::log_quarantine` logs for `write_quarantined`:
    /// `field = None`, `old_value = None`, `new_value = Some(reason)`.
    #[test]
    fn a_write_quarantined_event_with_no_field_renders_the_reason_alone() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "volume",
            Some("L6-0004"),
            "write_quarantined",
            None,
            None,
            Some("checksum mismatch at position 12"),
        );
        assert_eq!(
            line,
            "2026-09-16 12:00 UTC volume/L6-0004 write_quarantined: checksum mismatch at \
             position 12"
        );
        assert!(
            !line.contains('\u{2192}'),
            "no field means no transition: {line}"
        );
    }

    /// A genuine field CHANGE (`field = Some`) with only the new side known
    /// (a first-time-set field) is a real transition and must keep the
    /// arrow, with "(none)" on the absent old side -- unlike the fieldless
    /// cases above. This is `log_field_change`'s own shape and must not
    /// regress.
    #[test]
    fn a_field_change_with_no_prior_value_still_renders_the_arrow() {
        let line = event_line(
            "2026-09-16 12:00:00",
            "unit",
            Some("photos"),
            "tagged",
            Some("status"),
            None,
            Some("active"),
        );
        assert_eq!(
            line, "2026-09-16 12:00 UTC unit/photos tagged.status: (none) \u{2192} active",
            "a NAMED field change with an absent old side is a real transition: {line}"
        );
    }

    /// Issue #421: `report health` shows each cartridge's corrected read
    /// errors per GiB verify over verify, and marks the one rising past the
    /// factor — only that one.
    #[test]
    fn report_health_shows_the_read_error_trend_and_flags_a_rising_one() {
        use crate::tape::read_errors::{tests::seed_verifies, DEFAULT_RISE_FACTOR};
        let conn = crate::db::open_memory().unwrap();
        assert!(
            read_error_trend_block(&conn, DEFAULT_RISE_FACTOR)
                .unwrap()
                .is_empty(),
            "no verify recorded: no block"
        );
        seed_verifies(&conn, "C-RISE", &[1, 2, 5]);
        seed_verifies(&conn, "C-FLAT", &[2, 3]);
        let block = read_error_trend_block(&conn, DEFAULT_RISE_FACTOR)
            .unwrap()
            .join("\n");
        assert!(
            block.contains(
                "  C-FLAT: 2.000 -> 3.000 corrected/GiB over 2 verifies (uncorrected 0, 0)"
            ),
            "{block}"
        );
        assert!(
            block.contains("  C-RISE: 1.000 -> 2.000 -> 5.000 corrected/GiB over 3 verifies"),
            "{block}"
        );
        assert_eq!(block.matches("RISING").count(), 1, "{block}");
        assert!(
            block.contains("RISING — corrected read errors per GiB rose from 2.000 to 5.000"),
            "{block}"
        );
    }

    /// `report health --json` carries the read-error trend block the text
    /// output has (issue #421): one entry per cartridge, its verifies oldest
    /// first, and `rising` set only where the newest rate passed the
    /// factor. The readings are under `readings`, each exactly as before.
    #[test]
    fn report_health_json_carries_the_read_error_trends() {
        use crate::tape::read_errors::{tests::seed_verifies, DEFAULT_RISE_FACTOR};
        let conn = crate::db::open_memory().unwrap();
        let empty = report_health_json(&conn, &[], DEFAULT_RISE_FACTOR, None).unwrap();
        assert_eq!(empty["readings"], serde_json::json!([]));
        assert_eq!(empty["read_error_trends"], serde_json::json!([]));

        seed_verifies(&conn, "C-RISE", &[1, 2, 5]);
        seed_verifies(&conn, "C-FLAT", &[2, 3]);
        let rows = health_rows(&conn, None).unwrap();
        let v = report_health_json(&conn, &rows, DEFAULT_RISE_FACTOR, None).unwrap();
        assert_eq!(v["readings"], health_json(&rows), "readings unchanged");
        assert_eq!(v["read_error_rise_factor"], DEFAULT_RISE_FACTOR);
        assert_eq!(
            v["read_error_rise_floor_per_gib"],
            crate::tape::read_errors::RISE_FLOOR_PER_GIB
        );
        let trends = v["read_error_trends"].as_array().unwrap();
        let by = |c: &str| {
            trends
                .iter()
                .find(|t| t["cartridge"] == c)
                .unwrap_or_else(|| panic!("{c} in {trends:?}"))
        };
        let rise = by("C-RISE");
        let rates: Vec<f64> = rise["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["corrected_per_gib"].as_f64().unwrap())
            .collect();
        assert_eq!(rates, vec![1.0, 2.0, 5.0]);
        assert_eq!(rise["rising"]["previous"], 2.0);
        assert_eq!(rise["rising"]["newest"], 5.0);
        assert!(rise["rising"]["message"]
            .as_str()
            .unwrap()
            .starts_with("corrected read errors per GiB rose from 2.000 to 5.000"));
        assert_eq!(by("C-FLAT")["rising"], serde_json::Value::Null);
        assert_eq!(by("C-FLAT")["points"][0]["uncorrected"], 0);
    }

    /// Issue #439: the feed ratio `volume write` records as an event is shown
    /// by `volume info` and `report health`. Rows are seeded with the
    /// writer's own serializer (`Assessment::details_json`), so these are
    /// drift checks against `tape::feed_ratio`, not against this reader's
    /// assumptions.
    mod feed_ratio_report {
        use super::*;
        use crate::db::events;
        use crate::tape::feed_ratio::{
            Assessment, FeedRatio, Suppression, EVENT_ACTION, EVENT_FIELD,
        };

        const GB: u64 = 1_000_000_000;

        fn volume(conn: &Connection, label: &str) -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [label],
            )
            .unwrap();
            conn.last_insert_rowid()
        }

        /// Record a write's ratio as `assess_and_record` does, then stamp
        /// the event's time (the column's default is now, second-resolution).
        fn record(
            conn: &Connection,
            vid: i64,
            label: &str,
            native_mb: u64,
            suppressed: Option<Suppression>,
            at: &str,
        ) {
            let a = Assessment {
                ratio: FeedRatio::new(native_mb, GB).unwrap(),
                suppressed,
            };
            let id = events::log_event(
                conn,
                "volume",
                vid,
                Some(label),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some(&format!("{:.4}", a.ratio.ratio())),
                Some(&a.details_json(7)),
                None,
            )
            .unwrap();
            conn.execute(
                "UPDATE events SET timestamp = ?1 WHERE id = ?2",
                rusqlite::params![at, id],
            )
            .unwrap();
        }

        fn seeded() -> Connection {
            let conn = crate::db::open_memory().unwrap();
            let ok = volume(&conn, "V-OK");
            let bad = volume(&conn, "V-BAD");
            let virt = volume(&conn, "V-VIRT");
            let _none = volume(&conn, "V-NONE");
            // 1_004 MB native for 1 GB sent: 1.004. 1_505 MB: 1.505.
            record(&conn, ok, "V-OK", 1_004, None, "2026-10-14 09:00:00");
            record(&conn, bad, "V-BAD", 1_505, None, "2026-10-14 10:00:00");
            // A virtual drive: 16x, warning suppressed.
            record(
                &conn,
                virt,
                "V-VIRT",
                16_000,
                Some(Suppression::CapacityOverride),
                "2026-10-14 11:00:00",
            );
            conn
        }

        #[test]
        fn the_reader_gives_each_write_its_ratio_verdict_and_reason() {
            let conn = seeded();
            let rows = feed_ratio_rows(&conn, None).unwrap();
            let by = |l: &str| rows.iter().find(|r| r.volume == l).unwrap();
            assert_eq!(rows.len(), 3, "V-NONE recorded none: {rows:?}");
            // Newest first.
            assert_eq!(
                rows.iter().map(|r| r.volume.as_str()).collect::<Vec<_>>(),
                ["V-VIRT", "V-BAD", "V-OK"]
            );

            let ok = by("V-OK");
            assert_eq!(ok.ratio, 1.004);
            assert_eq!(ok.threshold, 1.05);
            assert_eq!(ok.verdict, FeedVerdict::Streamed);
            assert_eq!(ok.at, "2026-10-14 09:00:00");
            assert_eq!(ok.native_bop_to_eod_mb, Some(1_004));
            assert_eq!(ok.data_bytes, Some(GB));
            assert_eq!(ok.suppressed, None);

            let bad = by("V-BAD");
            assert_eq!(bad.ratio, 1.505);
            assert_eq!(bad.verdict, FeedVerdict::AboveThreshold);

            // Above the threshold and warned-about by nobody: shown, never
            // called a starved drive.
            let virt = by("V-VIRT");
            assert_eq!(virt.verdict, FeedVerdict::AboveThresholdSuppressed);
            assert_eq!(virt.suppressed.as_deref(), Some("capacity_override"));
        }

        #[test]
        fn the_reader_narrows_to_one_label() {
            let conn = seeded();
            let rows = feed_ratio_rows(&conn, Some("V-BAD")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].volume, "V-BAD");
            assert!(feed_ratio_rows(&conn, Some("V-NONE")).unwrap().is_empty());
            assert!(feed_ratio_rows(&conn, Some("NOSUCH")).unwrap().is_empty());
        }

        /// A suppressed row that is not above the threshold is simply
        /// streamed; and a row is judged by the threshold IT carries, not by
        /// the constant in force now (the writer records it so history is
        /// not rewritten).
        #[test]
        fn a_row_is_judged_by_its_own_threshold_and_suppression_only_matters_above_it() {
            let conn = crate::db::open_memory().unwrap();
            let a = volume(&conn, "V-A");
            let b = volume(&conn, "V-B");
            record(
                &conn,
                a,
                "V-A",
                1_000,
                Some(Suppression::CapacityOverride),
                "2026-10-14 09:00:00",
            );
            // 1.2 is above today's 1.05 but was judged against 1.5.
            events::log_event(
                &conn,
                "volume",
                b,
                Some("V-B"),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some("1.2000"),
                Some(r#"{"ratio":1.2,"threshold":1.5,"warned":false}"#),
                None,
            )
            .unwrap();
            let rows = feed_ratio_rows(&conn, None).unwrap();
            let by = |l: &str| rows.iter().find(|r| r.volume == l).unwrap();
            assert_eq!(by("V-A").verdict, FeedVerdict::Streamed);
            assert_eq!(by("V-A").suppressed.as_deref(), Some("capacity_override"));
            assert_eq!(by("V-B").verdict, FeedVerdict::Streamed);
            assert_eq!(by("V-B").threshold, 1.5);
            assert!(by("V-B").verdict_text().contains("within 1.50"));
        }

        /// Only `write_feed_ratio` events of a VOLUME are read: the sibling
        /// capacity event, another entity's event with the same id, and a row
        /// with no ratio in it are not feed ratios. (Positive control: the
        /// seeded volume's own row is still returned.)
        #[test]
        fn the_reader_reads_only_volume_feed_ratio_events_with_a_ratio_in_them() {
            let conn = crate::db::open_memory().unwrap();
            let v = volume(&conn, "V-ONE");
            let none = volume(&conn, "V-TWO");
            record(&conn, v, "V-ONE", 1_000, None, "2026-10-14 09:00:00");
            crate::tape::feed_ratio::record_capacity_used(
                &conn,
                None,
                v,
                "V-ONE",
                GB,
                2_500_000_000_000,
                0.97,
            );
            // Same action and id, wrong entity type.
            events::log_event(
                &conn,
                "cartridge",
                none,
                Some("C"),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some("9.0000"),
                None,
                None,
            )
            .unwrap();
            // A volume's row with nothing readable in it.
            events::log_event(
                &conn,
                "volume",
                none,
                Some("V-TWO"),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some("not a number"),
                Some("{"),
                None,
            )
            .unwrap();
            let rows = feed_ratio_rows(&conn, None).unwrap();
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].volume, "V-ONE");
            assert_eq!(rows[0].ratio, 1.0);
        }

        #[test]
        fn report_health_lists_uneven_feeds_first_and_names_the_threshold() {
            let conn = seeded();
            let block = feed_ratio_block(&feed_ratio_rows(&conn, None).unwrap());
            assert_eq!(block.len(), 4, "{block:#?}");
            assert!(block[0].starts_with("Write feed ratio"), "{block:#?}");
            // The write above the threshold leads and is the only flagged
            // one, although the virtual drive's is newer and larger. It
            // recorded no repositions and no corrections, so it names no
            // cause (ADR-0012 item 170): never the host.
            assert!(
                block[1].starts_with(
                    "  !! V-BAD: 1.5050 (above 1.05, no cause named: no repositions and no \
                     correction jump on record)"
                ),
                "{block:#?}"
            );
            assert!(
                !block[1].contains("A quiet host while the tape runs"),
                "{block:#?}"
            );
            assert!(block[1].ends_with(", 2026-10-14 10:00 UTC"), "{block:#?}");
            assert!(
                block[2].starts_with("     V-VIRT: 16.0000 (above 1.05, not judged: warning suppressed (capacity_override)"),
                "{block:#?}"
            );
            assert!(
                block[3].starts_with("     V-OK: 1.0040 (streamed, within 1.05)"),
                "{block:#?}"
            );
            assert_eq!(block.iter().filter(|l| l.contains("!!")).count(), 1);
            assert!(
                feed_ratio_block(&[]).is_empty(),
                "nothing recorded, no block"
            );
        }

        #[test]
        fn report_health_json_carries_the_feed_ratios_and_honours_volume() {
            let conn = seeded();
            let empty = crate::db::open_memory().unwrap();
            let none = report_health_json(&empty, &[], 2.0, None).unwrap();
            assert_eq!(none["feed_ratios"], serde_json::json!([]));

            let v = report_health_json(&conn, &[], 2.0, None).unwrap();
            let rows = v["feed_ratios"].as_array().expect("an array");
            assert_eq!(rows.len(), 3, "{v}");
            assert_eq!(
                rows[1],
                serde_json::json!({
                    "volume": "V-BAD",
                    "at": "2026-10-14T10:00:00Z",
                    "ratio": 1.505,
                    "threshold": 1.05,
                    "verdict": "above_threshold",
                    "suppressed": null,
                    "native_bop_to_eod_mb": 1505,
                    "data_bytes": GB,
                    "cause": "unattributed",
                })
            );
            assert_eq!(rows[0]["verdict"], "above_threshold_suppressed");
            assert_eq!(rows[0]["suppressed"], "capacity_override");
            assert_eq!(rows[2]["verdict"], "streamed");
            // Every existing key is still there.
            for k in ["readings", "read_error_trends", "tape_alerts_raised"] {
                assert!(v.get(k).is_some(), "{k} in {v}");
            }

            let one = report_health_json(&conn, &[], 2.0, Some("V-OK")).unwrap();
            assert_eq!(one["feed_ratios"].as_array().unwrap().len(), 1);
            assert_eq!(one["feed_ratios"][0]["volume"], "V-OK");
        }

        #[test]
        fn volume_info_lines_one_per_write_and_say_when_a_written_volume_has_none() {
            let conn = seeded();
            let bad = feed_ratio_rows(&conn, Some("V-BAD")).unwrap();
            let text = render_feed_ratio_lines(&bad, true);
            assert_eq!(text.lines().count(), 1, "{text}");
            assert!(
                text.starts_with("  Feed ratio:  1.5050 (above 1.05, no cause named"),
                "{text}"
            );
            assert!(text.ends_with(", recorded 2026-10-14 10:00:00\n"), "{text}");
            let ok = feed_ratio_rows(&conn, Some("V-OK")).unwrap();
            assert_eq!(
                render_feed_ratio_lines(&ok, true),
                "  Feed ratio:  1.0040 (streamed, within 1.05), recorded 2026-10-14 09:00:00\n"
            );

            // A second write continues under the label.
            let mut two = ok.clone();
            two.extend(bad);
            let text = render_feed_ratio_lines(&two, true);
            let lines: Vec<&str> = text.lines().collect();
            assert!(lines[0].starts_with("  Feed ratio:  1.0040"), "{text}");
            assert!(lines[1].starts_with("               1.5050"), "{text}");

            // Written, nothing recorded: said. Never written: nothing to say.
            let said = render_feed_ratio_lines(&[], true);
            assert!(
                said.starts_with("  Feed ratio:  not recorded") && said.contains("page 0x0c"),
                "{said}"
            );
            assert_eq!(render_feed_ratio_lines(&[], false), "");
            assert!(!said.to_lowercase().contains("receipt"), "{said}");
        }

        /// A 1.505 write's event with the drive's evidence, as
        /// `assess_and_record` writes it.
        fn record_with(
            conn: &Connection,
            label: &str,
            evidence: crate::tape::feed_ratio::Evidence,
        ) {
            let vid = volume(conn, label);
            let a = Assessment {
                ratio: FeedRatio::new(1_505, GB).unwrap(),
                suppressed: None,
            };
            events::log_event(
                conn,
                "volume",
                vid,
                Some(label),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some("1.5050"),
                Some(&a.details_json_with_evidence(7, &evidence)),
                None,
            )
            .unwrap();
        }

        /// ADR-0012 item 170 in `volume info` and `report health`: the host
        /// is named only when the drive reported repositions; a correction
        /// jump with none names the drive or the cartridge; neither names
        /// nothing. The corrections are shown beside the repositions, and
        /// `--json` carries them and the cause.
        #[test]
        fn the_cause_follows_the_recorded_evidence() {
            use crate::tape::feed_ratio::{Cause, Corrections, Evidence};
            let conn = crate::db::open_memory().unwrap();
            let corrections = |count| {
                Some(Corrections {
                    count,
                    data_bytes: GB,
                    baseline_contact_id: Some(6),
                })
            };
            record_with(
                &conn,
                "V-HOST",
                Evidence {
                    repositions_per_100mb: Some(3),
                    corrections: corrections(99_027),
                },
            );
            record_with(
                &conn,
                "V-DRIVE",
                Evidence {
                    repositions_per_100mb: Some(0),
                    corrections: corrections(99_027),
                },
            );
            record_with(
                &conn,
                "V-QUIET",
                Evidence {
                    repositions_per_100mb: Some(0),
                    corrections: corrections(5),
                },
            );
            let rows = feed_ratio_rows(&conn, None).unwrap();
            let by = |l: &str| rows.iter().find(|r| r.volume == l).unwrap().clone();

            let host = by("V-HOST");
            assert_eq!(host.cause, Some(Cause::Repositions));
            assert!(
                host.verdict_text().contains("the drive was fed unevenly"),
                "{}",
                host.verdict_text()
            );
            let drive = by("V-DRIVE");
            assert_eq!(drive.cause, Some(Cause::Corrections));
            assert_eq!(
                drive.verdict_text(),
                "above 1.05: the drive corrected heavily, not the host — run a cleaning \
                 cartridge, and check the medium if it recurs"
            );
            assert_eq!(drive.corrections, Some(99_027));
            assert_eq!(drive.corrections_threshold_per_gib, Some(100.0));
            assert_eq!(
                render_feed_ratio_lines(std::slice::from_ref(&drive), true),
                format!(
                    "  Feed ratio:  1.5050 ({}), repositions per 100 MB: 0, page 0x02 \
                     corrections: 99027 (106329.4 per GiB), recorded {}\n",
                    drive.verdict_text(),
                    drive.at
                )
            );
            let quiet = by("V-QUIET");
            assert_eq!(quiet.cause, Some(Cause::Unattributed));
            assert!(quiet.verdict_text().contains("no cause named"));

            let block = feed_ratio_block(&rows);
            assert!(
                block.iter().any(|l| l
                    .starts_with("  !! V-DRIVE: 1.5050 (above 1.05: the drive corrected")
                    && l.contains(", page 0x02 corrections: 99027 (106329.4 per GiB), ")),
                "{block:#?}"
            );

            let v = serde_json::to_value(&drive).unwrap();
            assert_eq!(v["cause"], "corrections");
            assert_eq!(v["corrections"], 99_027);
            assert_eq!(
                format!("{:.1}", v["corrections_per_gib"].as_f64().unwrap()),
                "106329.4"
            );
            assert_eq!(v["corrections_threshold_per_gib"], 100.0);
            // A streamed row names no cause, whatever its figures.
            assert!(serde_json::to_value(&FeedRatioRow {
                verdict: FeedVerdict::Streamed,
                cause: None,
                ..drive
            })
            .unwrap()
            .get("cause")
            .is_none());
        }

        /// The cause is judged against the corrections threshold the write
        /// recorded, not today's constant, as the ratio is (a row judged
        /// against 200 per GiB is not a jump at 150).
        #[test]
        fn the_cause_is_judged_by_the_rows_own_corrections_threshold() {
            let conn = crate::db::open_memory().unwrap();
            let vid = volume(&conn, "V-T");
            events::log_event(
                &conn,
                "volume",
                vid,
                Some("V-T"),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some("1.2000"),
                Some(
                    r#"{"ratio":1.2,"threshold":1.05,"repositions_per_100mb":0,
                        "corrections":150,"corrections_per_gib":150.0,
                        "corrections_threshold_per_gib":200.0}"#,
                ),
                None,
            )
            .unwrap();
            let rows = feed_ratio_rows(&conn, None).unwrap();
            assert_eq!(
                rows[0].cause,
                Some(crate::tape::feed_ratio::Cause::Unattributed),
                "150 is within the row's 200; today's 100 would call it a jump"
            );
        }

        /// `report events` shows a `write_feed_ratio` event's corrections
        /// beside its repositions, from the stored details; nothing for a
        /// row that recorded none.
        #[test]
        fn the_events_line_carries_the_corrections_clause() {
            assert_eq!(
                corrections_clause_of(Some(
                    r#"{"corrections":99027,"corrections_per_gib":4947.7}"#
                )),
                ", page 0x02 corrections: 99027 (4947.7 per GiB)"
            );
            assert_eq!(corrections_clause_of(Some(r#"{"ratio":1.5}"#)), "");
            assert_eq!(corrections_clause_of(Some("{")), "");
            assert_eq!(corrections_clause_of(None), "");
        }
    }

    /// Issue #488: the drive's repositions per 100 MB beside each write's
    /// feed ratio — from the event's own `details` when the write recorded
    /// it, else decoded from the page 0x34 its contact's sweep journalled.
    mod feed_ratio_repositions {
        use super::*;
        use crate::db::events;
        use crate::tape::feed_ratio::{Assessment, FeedRatio, EVENT_ACTION, EVENT_FIELD};
        use crate::tape::log_pages::{self, HpPerformance, JournalRow};

        const NOMEDIA_0X34: &[u8] =
            include_bytes!("../../tests/fixtures/sg_logs/hp_lto6_sg0_nomedia/page_0x34.bin");

        /// A volume, a contact on a drive of `vendor`, and that contact's
        /// journalled page 0x34 (the real capture: 5 repositions per 100 MB)
        /// unless `journal` is false. Returns `(volume id, contact id)`.
        fn written(conn: &Connection, label: &str, vendor: &str, journal: bool) -> (i64, i64) {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [label],
            )
            .unwrap();
            let vid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO drives (serial, vendor, model) VALUES (?1, ?2, 'Ultrium 6-SCSI')",
                rusqlite::params![format!("S-{label}"), vendor],
            )
            .unwrap();
            let drive = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_contacts (operation, device, drive_id)
                 VALUES ('volume write', '/dev/null', ?1)",
                [drive],
            )
            .unwrap();
            let cid = conn.last_insert_rowid();
            if journal {
                log_pages::insert(
                    conn,
                    &JournalRow {
                        captured_at: "2026-10-14 08:59:00".into(),
                        contact_id: Some(cid),
                        device_sg: "/dev/sg0".into(),
                        device_tape: None,
                        trigger: "volume write".into(),
                        page_code: 0x34,
                        subpage_code: 0,
                        ok: true,
                        error: None,
                        tool_argv: "[\"sg_logs\"]".into(),
                        tool_version: None,
                        raw: rusqlite::types::Value::Blob(NOMEDIA_0X34.to_vec()),
                        decoded: None,
                        tapectl_version: crate::build_info::VERSION,
                    },
                )
                .unwrap();
            }
            (vid, cid)
        }

        fn event(conn: &Connection, vid: i64, label: &str, details: &str) {
            events::log_event(
                conn,
                "volume",
                vid,
                Some(label),
                EVENT_ACTION,
                Some(EVENT_FIELD),
                None,
                Some("1.0040"),
                Some(details),
                None,
            )
            .unwrap();
        }

        fn ratio() -> Assessment {
            Assessment {
                ratio: FeedRatio::new(1_004, 1_000_000_000).unwrap(),
                suppressed: None,
            }
        }

        #[test]
        fn an_event_written_before_488_reads_its_repositions_from_the_journal() {
            let conn = crate::db::open_memory().unwrap();
            let (vid, cid) = written(&conn, "V-OLD", "HP", true);
            // The shape `assess_and_record` wrote before #488: no key.
            event(&conn, vid, "V-OLD", &ratio().details_json(cid));
            let rows = feed_ratio_rows(&conn, Some("V-OLD")).unwrap();
            assert_eq!(rows[0].repositions_per_100mb, Some(5));
            assert_eq!(rows[0].repositions_from, Some(RepositionsFrom::Journal));
            let line = render_feed_ratio_lines(&rows, true);
            assert!(
                line.contains("(streamed, within 1.05), repositions per 100 MB: 5, recorded "),
                "{line}"
            );
            let v = serde_json::to_value(&rows[0]).unwrap();
            assert_eq!(v["repositions_per_100mb"], 5);
            assert_eq!(v["repositions_from"], "journal");
        }

        #[test]
        fn an_event_that_recorded_its_repositions_is_read_as_recorded() {
            let conn = crate::db::open_memory().unwrap();
            let (vid, cid) = written(&conn, "V-NEW", "HP", true);
            let wear = HpPerformance {
                repositions_per_100mb: Some(9),
                ..HpPerformance::default()
            };
            event(
                &conn,
                vid,
                "V-NEW",
                &ratio().details_json_with_wear(cid, Some(&wear)),
            );
            let rows = feed_ratio_rows(&conn, Some("V-NEW")).unwrap();
            // The event's own figure, not the journal's 5.
            assert_eq!(rows[0].repositions_per_100mb, Some(9));
            assert_eq!(rows[0].repositions_from, Some(RepositionsFrom::Event));
            let block = feed_ratio_block(&rows);
            assert!(
                block[1].contains("1.0040 (streamed, within 1.05), repositions per 100 MB: 9, "),
                "{block:?}"
            );
        }

        /// No figure — another vendor's drive, or an HP drive whose sweep
        /// journalled no page 0x34 — and the line and the JSON read exactly
        /// as before #488.
        #[test]
        fn without_a_figure_the_line_and_the_json_are_unchanged() {
            let conn = crate::db::open_memory().unwrap();
            for (label, vendor, journal) in [("V-IBM", "IBM", true), ("V-NOPAGE", "HP", false)] {
                let (vid, cid) = written(&conn, label, vendor, journal);
                event(&conn, vid, label, &ratio().details_json(cid));
                let rows = feed_ratio_rows(&conn, Some(label)).unwrap();
                assert_eq!(rows[0].repositions_per_100mb, None, "{label}");
                let line = render_feed_ratio_lines(&rows, true);
                assert!(
                    line.starts_with("  Feed ratio:  1.0040 (streamed, within 1.05), recorded "),
                    "{line}"
                );
                let v = serde_json::to_value(&rows[0]).unwrap();
                assert!(v.get("repositions_per_100mb").is_none(), "{v}");
                assert!(v.get("repositions_from").is_none(), "{v}");
            }
        }
    }

    /// Issue #483: `report compaction-candidates --plan` groups the flagged
    /// volumes by what fits one destination tape, largest reclaim first.
    mod compaction_plan {
        use super::*;
        use crate::config::TapeBudget;
        use std::collections::BTreeMap;

        fn cand(label: &str, live: &[(i64, i64)], reclaimable_bytes: i64) -> PlanCandidate {
            PlanCandidate {
                label: label.to_string(),
                live: live.iter().copied().collect::<BTreeMap<_, _>>(),
                reclaimable_bytes,
                numbers: Default::default(),
            }
        }

        /// `cand` whose slices are numbered: `(slice id, bytes, stage set,
        /// slice number)`.
        fn numbered(
            label: &str,
            live: &[(i64, i64, i64, i64)],
            reclaimable_bytes: i64,
        ) -> PlanCandidate {
            PlanCandidate {
                label: label.to_string(),
                live: live.iter().map(|&(id, bytes, ..)| (id, bytes)).collect(),
                reclaimable_bytes,
                numbers: live.iter().map(|&(id, _, set, n)| (id, (set, n))).collect(),
            }
        }

        /// T5.3: two sources are paired onto one destination only when their
        /// runs of a staging join into one unbroken run (item 122). Runs 1-2
        /// and 3-3 join; 1-2 and 4-4 do not, and are planned apart. A source
        /// holding a different staging joins anything.
        #[test]
        fn sources_are_paired_only_when_their_runs_of_a_staging_join() {
            let a = numbered("A", &[(1, 10, 7, 1), (2, 10, 7, 2)], 50);
            let joins = numbered("B", &[(3, 10, 7, 3)], 40);
            let apart = numbered("C", &[(5, 10, 7, 5)], 30);
            let other = numbered("D", &[(9, 10, 8, 1)], 20);
            let plan = plan_compaction(vec![a.clone(), joins, apart, other], 1000);
            assert_eq!(labels(&plan), [vec!["A", "B", "D"], vec!["C"]]);
            // Positive control: unnumbered candidates are not checked.
            let plan = plan_compaction(vec![a, cand("C", &[(5, 10)], 30)], 1000);
            assert_eq!(labels(&plan), [vec!["A", "C"]]);
        }

        fn labels(plan: &CompactionPlan) -> Vec<Vec<&str>> {
            plan.groups
                .iter()
                .map(|g| g.members.iter().map(|m| m.label.as_str()).collect())
                .collect()
        }

        #[test]
        fn candidates_whose_live_data_fits_one_tape_share_a_group_largest_reclaim_first() {
            // A 100-byte tape. By reclaim: A 50, B 40, C 10, D 5.
            let plan = plan_compaction(
                vec![
                    cand("D", &[(4, 30)], 5),
                    cand("C", &[(3, 50)], 10),
                    cand("B", &[(2, 30)], 40),
                    cand("A", &[(1, 60)], 50),
                ],
                100,
            );
            // A (60) + B (30) = 90 fit; C would make 140; C (50) + D (30) = 80.
            assert_eq!(labels(&plan), [vec!["A", "B"], vec!["C", "D"]]);
            assert_eq!(plan.groups[0].live_bytes(), 90);
            assert_eq!(plan.groups[0].reclaimable_bytes(), 90);
            assert_eq!(plan.groups[1].reclaimable_bytes(), 15);
            assert!(plan.too_large.is_empty());
            // No group is over the tape.
            assert!(plan.groups.iter().all(|g| g.live_bytes() <= 100));
        }

        #[test]
        fn a_slice_two_candidates_hold_is_carried_once() {
            // Both carry slice 1 (a version copied to two tapes): 40 + 20 and
            // 40 + 30 sum to 130 but the destination carries 90.
            let plan = plan_compaction(
                vec![
                    cand("A", &[(1, 40), (2, 20)], 9),
                    cand("B", &[(1, 40), (3, 30)], 8),
                ],
                100,
            );
            assert_eq!(labels(&plan), [vec!["A", "B"]]);
            assert_eq!(plan.groups[0].live_bytes(), 90);
        }

        #[test]
        fn a_candidate_larger_than_a_tape_is_set_aside_not_dropped() {
            let plan = plan_compaction(
                vec![cand("BIG", &[(1, 150)], 99), cand("SMALL", &[(2, 10)], 1)],
                100,
            );
            assert_eq!(labels(&plan), [vec!["SMALL"]]);
            assert_eq!(plan.too_large.len(), 1);
            assert_eq!(plan.too_large[0].label, "BIG");
        }

        #[test]
        fn equal_reclaim_is_ordered_by_label_so_the_plan_is_deterministic() {
            let one = plan_compaction(
                vec![cand("B", &[(2, 60)], 7), cand("A", &[(1, 60)], 7)],
                100,
            );
            let other = plan_compaction(
                vec![cand("A", &[(1, 60)], 7), cand("B", &[(2, 60)], 7)],
                100,
            );
            assert_eq!(labels(&one), [vec!["A"], vec!["B"]]);
            assert_eq!(one, other);
        }

        #[test]
        fn the_host_of_a_group_is_the_member_freeing_the_most() {
            let plan = plan_compaction(
                vec![cand("A", &[(1, 10)], 3), cand("B", &[(2, 10)], 8)],
                100,
            );
            assert_eq!(plan.groups[0].host().label, "B");
        }

        /// From a catalog: only volumes flagged under the threshold are
        /// candidates, their live slices come from the catalog, and the
        /// rendering names the command for a group of one and for a group
        /// of several.
        #[test]
        fn the_plan_comes_from_the_catalog_and_names_the_commands() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            let mut n = 0;
            let mut volume = |label: &str, live: i64, reclaimable: i64| {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    params![label],
                )
                .unwrap();
                let vol_id = conn.last_insert_rowid();
                for (snap_status, bytes) in [("current", live), ("reclaimable", reclaimable)] {
                    if bytes == 0 {
                        continue;
                    }
                    n += 1;
                    conn.execute(
                        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                         VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
                        params![format!("{label}-{snap_status}"), tid],
                    )
                    .unwrap();
                    let unit_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                         VALUES (?1, 1, 'full', ?2, '/src')",
                        params![unit_id, snap_status],
                    )
                    .unwrap();
                    let snap_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                         VALUES (?1, 'cleaned', 524288)",
                        params![snap_id],
                    )
                    .unwrap();
                    let ss = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                                   encrypted_bytes, sha256_plain, sha256_encrypted)
                         VALUES (?1, 1, ?2, ?2, ?3, ?3)",
                        params![ss, bytes, format!("h{n}")],
                    )
                    .unwrap();
                    conn.execute(
                        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                         VALUES (?1, ?2, ?3, 'completed')",
                        params![ss, snap_id, vol_id],
                    )
                    .unwrap();
                }
            };
            // 1.3 TB live of 2.9 TB; 0.9 TB live of 1.0 TB (not flagged at
            // 0.50); 0.1 TB live of 1.0 TB; 0.2 TB live of 0.7 TB.
            volume("L6-0001", 1_300_000_000_000, 1_600_000_000_000);
            volume("L6-0002", 900_000_000_000, 100_000_000_000);
            volume("L6-0003", 100_000_000_000, 900_000_000_000);
            volume("L6-0004", 200_000_000_000, 500_000_000_000);

            let mut config = Config::default();
            config.compaction.utilization_threshold = 0.50;
            let budget = planner_budget(&config, Some("LTO-6")).unwrap();
            assert_eq!(budget.capacity_bytes, 2_500_000_000_000);
            let plan = plan_compaction(plan_candidates(&conn, &config).unwrap(), budget.bytes);
            // L6-0001 (reclaim 1.6 TB), L6-0003 (0.9), L6-0004 (0.5); L6-0002
            // is above the threshold. 1.3 + 0.1 + 0.2 = 1.6 TB fits one
            // 2.42 TB tape: one group of three.
            assert_eq!(labels(&plan), [vec!["L6-0001", "L6-0003", "L6-0004"]]);

            let lines = compaction_plan_lines(&plan, &budget).join("\n");
            assert!(
                lines.contains("group 1: L6-0001, L6-0003, L6-0004"),
                "{lines}"
            );
            assert!(
                lines.contains("tapectl volume compact-read L6-0003 / L6-0004")
                    && lines.contains("tapectl volume rewrite L6-0001 --label <NEW> --with-staged"),
                "the group is hosted on the volume freeing the most: {lines}"
            );

            // LTO-5 tapes (1.46 TB budget): 1.3 + 0.1 fit, 0.2 more do not.
            let lto5 = planner_budget(&config, Some("LTO-5")).unwrap();
            assert_eq!(lto5.capacity_bytes, 1_500_000_000_000);
            let plan = plan_compaction(plan_candidates(&conn, &config).unwrap(), lto5.bytes);
            assert_eq!(
                labels(&plan),
                [vec!["L6-0001", "L6-0003"], vec!["L6-0004"]],
                "{:?}",
                labels(&plan)
            );
            let lines = compaction_plan_lines(&plan, &lto5).join("\n");
            assert!(
                lines.contains("in place: tapectl volume rewrite"),
                "{lines}"
            );

            let json = compaction_plan_json(&plan, &lto5);
            assert_eq!(json["destination"]["capacity_bytes"], 1_500_000_000_000u64);
            assert!(json["groups"][0]["host"].is_string());
        }

        #[test]
        fn without_a_drive_the_generation_is_required() {
            let config = Config::default();
            assert!(planner_budget(&config, None)
                .unwrap_err()
                .to_string()
                .contains("--generation"));
            let b = planner_budget(&config, Some("LTO-7")).unwrap();
            assert_eq!(b.capacity_bytes, 6_000_000_000_000);
            assert!(TapeBudget::new("x".into(), 100, 0.5, 10, false).bytes == 40);
        }
    }

    /// #478: whole copies and ranges counted apart, and the tapes holding a
    /// range named with their runs (item 93's layout: SPAN-1 holds slices
    /// 1-2, SPAN-2 the version whole, SPAN-3 slices 3-6).
    mod ranges {
        use super::*;
        use crate::policy::coverage::tests::SpanCatalog;

        fn item_93() -> SpanCatalog {
            let c = SpanCatalog::new();
            let snap = c.version(1, "current");
            let set = c.stage_set(snap, 6);
            let t1 = c.volume("SPAN-1", None);
            let t2 = c.volume("SPAN-2", None);
            let t3 = c.volume("SPAN-3", None);
            c.range(set, t1, 1, 2, 6);
            c.whole(set, 6, t2);
            c.range(set, t3, 3, 6, 6);
            c
        }

        #[test]
        fn summary_counts_whole_copies_and_ranges_apart() {
            let c = item_93();
            let summary = summarize(&c.conn, &Config::default()).unwrap();
            assert_eq!((summary.writes, summary.ranges), (1, 2));
            assert!(
                summary.text_lines().contains(
                    &"  Writes:     1 completed (each a version whole), 2 range(s) (part of \
                      a version across tapes)"
                        .to_string()
                ),
                "{:?}",
                summary.text_lines()
            );
            let json = summary.json();
            assert_eq!(
                (json["writes"].as_i64(), json["ranges"].as_i64()),
                (Some(1), Some(2))
            );

            // Positive control: with no range, the line reads as before.
            c.conn
                .execute("DELETE FROM write_positions WHERE write_id IN (SELECT id FROM writes WHERE status = 'range')", [])
                .unwrap();
            c.conn
                .execute("DELETE FROM writes WHERE status = 'range'", [])
                .unwrap();
            let summary = summarize(&c.conn, &Config::default()).unwrap();
            assert!(summary
                .text_lines()
                .contains(&"  Writes:     1 completed".to_string()));
        }

        #[test]
        fn report_copies_lists_range_holders_with_their_runs() {
            let c = item_93();
            let rows = copies_rows(&c.conn, Some("span")).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, 2, "item 93's layout is two copies");
            assert_eq!(
                rows[0].3.as_deref(),
                Some("SPAN-1,SPAN-2,SPAN-3"),
                "the tapes holding any part of the version"
            );
            let held = range_holdings_by_unit(&c.conn, Some("span")).unwrap();
            assert_eq!(
                held["span"]
                    .iter()
                    .map(RangeHolding::describe)
                    .collect::<Vec<_>>(),
                [
                    "SPAN-1 holds v1 slices 1-2 of 6",
                    "SPAN-3 holds v1 slices 3-6 of 6"
                ]
            );
            assert_eq!(
                held,
                range_holdings_by_unit(&c.conn, None).unwrap(),
                "the unit filter only narrows"
            );
            assert!(range_holdings_by_unit(&c.conn, Some("other"))
                .unwrap()
                .is_empty());
        }

        /// LC-2 (#613): `report copies` lists every unit `audit`, `report
        /// needs` and `report fire-risk` judge, a `missing` one among them
        /// (its source is gone and the tapes are what is left), with its
        /// copies and the tapes holding a range of it.
        #[test]
        fn report_copies_lists_a_missing_unit_as_audit_judges_it() {
            let c = item_93();
            c.conn
                .execute(
                    "UPDATE units SET status = 'missing' WHERE name = 'span'",
                    [],
                )
                .unwrap();
            let rows = copies_rows(&c.conn, None).unwrap();
            let span = rows
                .iter()
                .find(|r| r.0 == "span")
                .unwrap_or_else(|| panic!("a missing unit is listed: {rows:?}"));
            assert_eq!(span.1, 2, "its copies are counted as for any unit");
            assert_eq!(span.3.as_deref(), Some("SPAN-1,SPAN-2,SPAN-3"));
            let held = range_holdings_by_unit(&c.conn, Some("span")).unwrap();
            assert_eq!(held["span"].len(), 2, "{held:?}");
            // Every status `audit` judges is listed.
            for status in crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING {
                c.conn
                    .execute(
                        "UPDATE units SET status = ?1 WHERE name = 'span'",
                        params![status],
                    )
                    .unwrap();
                assert_eq!(
                    copies_rows(&c.conn, Some("span")).unwrap().len(),
                    1,
                    "{status}"
                );
            }
        }
    }

    /// #409 (ADR-0012 item 91; coordinator fork X28): `report failed-stages`.
    mod failed_stages {
        use super::*;

        /// One unit `photos` (v1), its stage attempts as `(status,
        /// staged_at, origin, created_at)`; returns the catalog and the ids.
        fn attempts(rows: &[(&str, Option<&str>, &str, &str)]) -> (Connection, Vec<i64>) {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 't', 0, 'active');
                 INSERT INTO units (id, uuid, name, tenant_id, status)
                     VALUES (1, 'u', 'photos', 1, 'active');
                 INSERT INTO snapshots (id, unit_id, version, snapshot_type, status, source_path)
                     VALUES (1, 1, 1, 'full', 'created', '/src');",
            )
            .unwrap();
            let ids = rows
                .iter()
                .map(|(status, staged_at, origin, created_at)| {
                    conn.execute(
                        "INSERT INTO stage_sets (snapshot_id, status, slice_size, staged_at,
                                                 origin, created_at)
                         VALUES (1, ?1, 524288, ?2, ?3, ?4)",
                        params![status, staged_at, origin, created_at],
                    )
                    .unwrap();
                    conn.last_insert_rowid()
                })
                .collect();
            (conn, ids)
        }

        fn phase(conn: &Connection, set: i64, seq: i64, started: &str, ms: i64, outcome: &str) {
            conn.execute(
                "INSERT INTO phase_timings (session, operation, stage_set_id, seq, phase,
                                            started_at, duration_ms, outcome)
                 VALUES ('s', 'stage create', ?1, ?2, 'tar', ?3, ?4, ?5)",
                params![set, seq, started, ms, outcome],
            )
            .unwrap();
        }

        /// A failure recorded by its phases (2.5 hours), one released by
        /// `stage clean` known by tar's report (1 hour), one that stopped
        /// before recording anything (unknown, not in the total). A staged
        /// set released later, one still staging and a rebuilt row are no
        /// failures.
        fn world() -> (Connection, Vec<i64>) {
            let (conn, ids) = attempts(&[
                ("failed", None, "staged", "2026-10-01 10:00:00"),
                ("cleaned", None, "staged", "2026-10-02 09:00:00"),
                ("failed", None, "staged", "2026-10-03 08:00:00"),
                (
                    "cleaned",
                    Some("2026-10-04 12:00:00"),
                    "staged",
                    "2026-10-04 08:00:00",
                ),
                ("staging", None, "staged", "2026-10-05 08:00:00"),
                ("cleaned", None, "rebuilt", "2026-10-06 08:00:00"),
            ]);
            phase(&conn, ids[0], 1, "2026-10-01 10:00:00", 3_600_000, "ok");
            phase(&conn, ids[0], 2, "2026-10-01 11:00:00", 5_400_000, "failed");
            conn.execute(
                "INSERT INTO tar_create_reports (stage_set_id, captured_at, outcome, tar_command,
                                                 tapectl_version)
                 VALUES (?1, '2026-10-02 10:00:00', 'files_changed', 'tar -c', '1.7.0')",
                params![ids[1]],
            )
            .unwrap();
            (conn, ids)
        }

        #[test]
        fn failed_stages_are_listed_with_the_hours_each_lost() {
            let (conn, ids) = world();
            let rows = failed_stage_rows(&conn).unwrap();
            assert_eq!(
                rows.iter().map(|r| r.stage_set_id).collect::<Vec<_>>(),
                ids[..3]
            );
            assert_eq!(rows[0].failed.as_deref(), Some("2026-10-01 12:30:00"));
            assert_eq!(rows[0].hours_lost, Some(2.5));
            assert_eq!(rows[1].failed.as_deref(), Some("2026-10-02 10:00:00"));
            assert_eq!(rows[1].hours_lost, Some(1.0));
            assert_eq!((rows[2].failed.as_ref(), rows[2].hours_lost), (None, None));

            assert_eq!(
                failed_stages_lines(&rows),
                [
                    "failed stages (3):".to_string(),
                    format!(
                        "  photos v1 (stage set {}): started 2026-10-01 10:00 UTC, failed \
                         2026-10-01 12:30 UTC: 2.5 hours lost",
                        ids[0]
                    ),
                    format!(
                        "  photos v1 (stage set {}): started 2026-10-02 09:00 UTC, failed \
                         2026-10-02 10:00 UTC: 1.0 hours lost",
                        ids[1]
                    ),
                    format!(
                        "  photos v1 (stage set {}): started 2026-10-03 08:00 UTC, no end \
                         recorded (the process stopped before it could record one): hours \
                         lost unknown",
                        ids[2]
                    ),
                    "total: 3.5 hours lost, not counting 1 stage with no end recorded".to_string(),
                ]
            );

            let json = failed_stages_json(&rows);
            assert_eq!(json["count"], 3);
            assert_eq!(json["total_hours_lost"], 3.5);
            assert_eq!(json["without_recorded_end"], 1);
            let first = &json["failed_stages"][0];
            assert_eq!(first["unit"], "photos");
            assert_eq!(first["version"], 1);
            // RFC 3339 with `Z` in the JSON (ADR-0012 item 212).
            assert_eq!(first["started"], "2026-10-01T10:00:00Z");
            assert_eq!(first["failed"], "2026-10-01T12:30:00Z");
            assert!(json["failed_stages"][2]["failed"].is_null());
            assert_eq!(first["hours_lost"], 2.5);
            assert!(json["failed_stages"][2]["hours_lost"].is_null());
        }

        #[test]
        fn no_failed_stage_says_so() {
            let (conn, _) = attempts(&[(
                "cleaned",
                Some("2026-10-04 12:00:00"),
                "staged",
                "2026-10-04 08:00:00",
            )]);
            let rows = failed_stage_rows(&conn).unwrap();
            assert!(rows.is_empty());
            assert_eq!(failed_stages_lines(&rows), ["no failed stages recorded"]);
            assert_eq!(failed_stages_json(&rows)["total_hours_lost"], 0.0);
        }
    }

    /// `report needs` (#493, ADR-0012 item 160): each unit's target, copies
    /// and shortfall per location, and item 158's group with `--location`.
    mod needs {
        use super::*;
        use crate::policy::coverage::tests::setup_unit_with_deposit;

        /// `photos` (a tape at `home` and its deposit at `glacier`: 2 copies,
        /// the default floor, no target) and `docs` (never archived: 0 copies,
        /// short of its floor, no target), with `offsite` registered too.
        fn fixture() -> Connection {
            let (conn, _unit, _vol) = setup_unit_with_deposit("active");
            conn.execute_batch(
                "INSERT INTO locations (name, kind) VALUES ('offsite', 'shelf');
                 INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-docs', 'docs', 1, 'mtime_size', 1, 'active');",
            )
            .unwrap();
            conn
        }

        /// `photos` gets a dotfile map, frozen in the catalog (it has no path,
        /// so `policy::resolve` reads the frozen layer).
        fn give_photos_a_map(conn: &Connection, json: &str) {
            conn.execute(
                "UPDATE units SET copies_at_frozen = ?1 WHERE name = 'photos'",
                [json],
            )
            .unwrap();
        }

        fn names(rows: &[NeedsRow]) -> Vec<&str> {
            rows.iter().map(|r| r.unit.as_str()).collect()
        }

        /// With no map anywhere only a unit short of its floor is listed, and
        /// `--all` lists the rest.
        #[test]
        fn only_units_with_a_target_or_a_floor_shortfall_are_listed() {
            let conn = fixture();
            let config = Config::default();
            let rows = needs_rows(&conn, &config, None, false).unwrap();
            assert_eq!(names(&rows), ["docs"]);
            assert_eq!((rows[0].copies, rows[0].floor), (0, Some(2)));
            assert_eq!(
                names(&needs_rows(&conn, &config, None, true).unwrap()),
                ["docs", "photos"]
            );

            give_photos_a_map(&conn, r#"{"home":1,"offsite":1}"#);
            let rows = needs_rows(&conn, &config, None, false).unwrap();
            assert_eq!(names(&rows), ["docs", "photos"], "photos has a target");
            let at = |location: &str, target: i64, copies: i64| NeedsLocation {
                location: location.to_string(),
                target,
                copies,
            };
            assert_eq!(
                rows[1].locations,
                vec![at("glacier", 0, 1), at("home", 1, 1), at("offsite", 1, 0)],
                "every location, each with its target and copies"
            );
            assert_eq!(rows[1].floor, Some(2));
        }

        /// The text form, per location and at one location.
        #[test]
        fn the_text_form() {
            let conn = fixture();
            let config = Config::default();
            give_photos_a_map(&conn, r#"{"home":1,"offsite":2}"#);
            let rows = needs_rows(&conn, &config, None, false).unwrap();
            assert_eq!(
                needs_text_lines(&rows, None),
                [
                    "needs per location (2 units):",
                    "  docs (active): 0 of 2 copies, 2 short",
                    "    glacier: no target, 0 copies",
                    "    home: no target, 0 copies",
                    "    offsite: no target, 0 copies",
                    "  photos (active): 2 of 3 copies, 1 short",
                    "    glacier: no target, 1 copy",
                    "    home: target 1, 1 copy",
                    "    offsite: target 2, 0 copies, 2 short",
                ]
            );

            let rows = needs_rows(&conn, &config, Some("offsite"), false).unwrap();
            assert_eq!(
                needs_text_lines(&rows, Some("offsite")),
                [
                    "needs at offsite (2 units):",
                    "  docs (active): no target, 0 copies here; 0 of 2 copies, 2 short \
                     — group 2: short of its copy floor, no target and no copy here",
                    "  photos (active): target 2, 0 copies here, 2 short; 2 of 3 copies, \
                     1 short — group 1: its target here is unmet",
                ]
            );

            assert_eq!(
                needs_text_lines(&[], None),
                ["needs: no unit has a copy target or is short of its copy floor"]
            );
        }

        /// `--location X`: item 158's groups. A target met at X is listed with
        /// no group; a unit with no target at X that meets its floor is not
        /// listed unless `--all`.
        #[test]
        fn location_gives_each_unit_its_group_there() {
            let conn = fixture();
            let config = Config::default();
            give_photos_a_map(&conn, r#"{"home":1,"offsite":1}"#);
            let groups = |x: &str, all: bool| -> Vec<(String, Option<u8>)> {
                needs_rows(&conn, &config, Some(x), all)
                    .unwrap()
                    .into_iter()
                    .map(|r| (r.unit, r.need.and_then(|n| n.group())))
                    .collect()
            };
            assert_eq!(
                groups("offsite", false),
                [
                    ("docs".to_string(), Some(2)),
                    ("photos".to_string(), Some(1))
                ]
            );
            assert_eq!(
                groups("home", false),
                [("docs".to_string(), Some(2)), ("photos".to_string(), None)],
                "photos' target at home is met"
            );
            assert_eq!(groups("glacier", false), [("docs".to_string(), Some(2))]);
            assert_eq!(
                groups("glacier", true),
                [("docs".to_string(), Some(2)), ("photos".to_string(), None)]
            );
        }

        /// The `--json` shape.
        #[test]
        fn the_json_form() {
            let conn = fixture();
            let config = Config::default();
            give_photos_a_map(&conn, r#"{"offsite":1}"#);
            let rows = needs_rows(&conn, &config, Some("offsite"), false).unwrap();
            let json = needs_json(&rows, Some("offsite"));
            assert_eq!(json["location"], "offsite");
            let photos = &json["units"][1];
            assert_eq!(
                *photos,
                serde_json::json!({
                    "unit": "photos", "status": "active", "copies": 2, "copy_floor": 2,
                    "copy_floor_short": 0, "multiplier": 1,
                    "locations": [
                        {"location": "offsite", "target": 1, "copies": 0, "short": 1}
                    ],
                    "group": 1, "policy_unresolvable": null,
                })
            );
            assert_eq!(json["units"][0]["group"], 2);
            assert_eq!(json["units"][0]["copy_floor_short"], 2);
            // OQ5: the copy floor's one name; the old key is gone.
            assert!(json["units"][0].get("floor").is_none());

            let rows = needs_rows(&conn, &config, None, false).unwrap();
            let json = needs_json(&rows, None);
            assert_eq!(json["location"], serde_json::Value::Null);
            assert_eq!(json["units"][1]["group"], serde_json::Value::Null);
            assert_eq!(json["units"][1]["locations"].as_array().unwrap().len(), 3);
        }

        /// A tape-only unit's targets and floor are multiplied (2 by default).
        #[test]
        fn a_tape_only_units_targets_are_multiplied() {
            let conn = fixture();
            conn.execute(
                "UPDATE units SET status = 'tape_only' WHERE name = 'photos'",
                [],
            )
            .unwrap();
            give_photos_a_map(&conn, r#"{"home":1}"#);
            let rows = needs_rows(&conn, &Config::default(), Some("home"), false).unwrap();
            let photos = rows.iter().find(|r| r.unit == "photos").unwrap();
            assert_eq!((photos.floor, photos.multiplier), (Some(4), 2));
            assert_eq!(photos.locations[0].target, 2);
            assert_eq!(photos.locations[0].short(), 1);
            assert_eq!(photos.need.unwrap().group(), Some(1));
        }

        /// An unregistered `--location` is refused by name; a unit whose
        /// policy will not resolve is always listed, with the reason.
        #[test]
        fn an_unknown_location_is_refused_and_an_unresolvable_policy_listed() {
            let conn = fixture();
            let config = Config::default();
            let err = needs_rows(&conn, &config, Some("nowhere"), false).unwrap_err();
            assert_eq!(
                err.to_string(),
                "location \"nowhere\" not found (known locations: glacier, home, offsite)"
            );

            give_photos_a_map(&conn, "not json");
            let rows = needs_rows(&conn, &config, None, false).unwrap();
            let photos = rows.iter().find(|r| r.unit == "photos").unwrap();
            assert_eq!(photos.floor, None);
            assert!(
                photos
                    .unresolvable
                    .as_deref()
                    .unwrap()
                    .contains("unparseable frozen copies_at"),
                "{photos:?}"
            );
            assert!(needs_text_lines(&rows, None)
                .iter()
                .any(|l| l.starts_with("  photos (active): 2 copies — POLICY UNRESOLVABLE")));
        }

        /// Through the dispatcher, both output modes.
        #[test]
        fn report_needs_runs_end_to_end() {
            let conn = fixture();
            let config = Config::default();
            for json in [false, true] {
                run(
                    &conn,
                    &config,
                    &ReportCommands::Needs {
                        location: Some("offsite".to_string()),
                        all: true,
                    },
                    json,
                )
                .unwrap();
            }
        }
    }

    /// #529: a newest snapshot never staged is its own state in `report dirty`.
    #[test]
    fn dirty_rows_names_a_newest_snapshot_never_staged() {
        let root = TempDir::new().unwrap();
        let conn = setup_two_units(&root);
        conn.execute(
            "UPDATE snapshots SET status = 'current'
              WHERE unit_id = (SELECT id FROM units WHERE name = 'clean_unit')",
            [],
        )
        .unwrap();
        let file = root.path().join("clean_unit").join("f.txt");
        std::fs::write(&file, b"hello again, longer").unwrap();
        crate::staging::snapshot_create(&conn, "clean_unit", &Config::default()).unwrap();

        let rows = dirty_rows(&conn, Some("clean_unit"), &[]).unwrap();
        assert_eq!(rows[0].state, "unstaged");
        assert_eq!(dirty_json(&rows)[0]["state"], "unstaged");
    }
}
