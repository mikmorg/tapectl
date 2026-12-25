use clap::Subcommand;
use rusqlite::{params, Connection};
use serde::Serialize;

use crate::cli::Globals;
use crate::config::{Config, TapectlPaths};
use crate::db::queries;
use crate::error::{Result, TapectlError};
use crate::staging;

/// `snapshot create --help`'s examples (ADR-0012 items 211 and 225).
const CREATE_EXAMPLES: &str = "\
Examples:
  Snapshot two units by name:
    tapectl snapshot create photos-2024 taxes
  Snapshot every unit that is pending (never archived, or dirty):
    tapectl snapshot create --all-pending";

#[derive(Subcommand, Debug)]
pub enum SnapshotCommands {
    /// Record what each unit holds now: a new version when its content changed
    ///
    /// Walks each unit's directory and hashes its files; a unit unchanged
    /// since its newest version is reported and gets none. Each unit is
    /// walked and reported on its own: one that fails does not stop the
    /// others. Under --json, an array of one object per unit, printed only
    /// when every unit was snapshotted. --all-pending takes every active unit
    /// that is pending (never archived, or dirty), in name order, and ends
    /// with a total.
    ///
    /// Exit status: 0 = every unit snapshotted (or unchanged), or nothing
    /// pending; 2 = a unit failed, each named, the others snapshotted.
    #[command(after_long_help = CREATE_EXAMPLES)]
    Create {
        /// The units to snapshot
        #[arg(required_unless_present = "all_pending", value_name = "NAME")]
        name: Vec<String>,
        /// Snapshot every pending unit: never archived, or dirty
        ///
        /// Every active unit whose source has no snapshot or no longer
        /// matches its newest one, in name order, each as if named. The same
        /// scan `status` and `report dirty` count pending by. With nothing
        /// pending it says so and exits 0.
        #[arg(long, conflicts_with = "name")]
        all_pending: bool,
    },

    /// List the snapshots, newest version first
    List {
        /// Only this unit's snapshots
        #[arg(long)]
        unit: Option<String>,
        /// Only the snapshots of this status
        ///
        /// One of created, staged, current, reclaimable, purged.
        #[arg(long)]
        status: Option<String>,
    },

    /// Show the files added, removed and changed between two versions
    Diff {
        /// The unit
        name: String,
        /// The first version
        #[arg(long)]
        v1: i64,
        /// The second version
        #[arg(long)]
        v2: i64,
    },

    /// Delete a snapshot no tape holds
    ///
    /// Refused for a version on tape (a completed write or a range), for one
    /// a write session holds (running now, interrupted, or aborted with its
    /// seal recorded, which `volume resume` can still take up), for one a
    /// `stage create` is staging now, and for one with staged data unless
    /// --force.
    Delete {
        /// The unit
        name: String,
        /// The version to delete
        #[arg(long)]
        version: i64,
        /// Delete it though it is staged: its staged data goes too
        ///
        /// Never deletes a version on tape, nor one a write session holds.
        /// It asks before it deletes staged slices that may be the only copy
        /// of their data; `--yes` answers.
        #[arg(long)]
        force: bool,
    },

    /// Remove a reclaimable snapshot's catalog records
    Purge {
        /// The unit
        name: String,
        /// The version, which must be reclaimable
        #[arg(long)]
        version: i64,
    },

    /// Mark a superseded version reclaimable, so compaction may drop it
    ///
    /// Refused while the version superseding it is short of its copy floor
    /// or a copy target, unless confirmed (--force, --yes, or a terminal's
    /// prompt); a version no current version supersedes only with --force.
    MarkReclaimable {
        /// The unit
        name: String,
        /// The version to mark
        #[arg(long)]
        version: i64,
        /// Mark it though its successor is short, or nothing supersedes it
        ///
        /// Confirm in advance, as the global --yes does: mark the version
        /// even though the version superseding it is short of its copy floor
        /// (the larger of its policy's min_copies and the sum of its
        /// copies_at targets) or of a copy target at a location of its
        /// copies_at map (an archive set's required_locations counts as one
        /// copy at each name); for a tape-only unit, the multiplied floors.
        /// Without either flag a terminal asks, and a
        /// non-interactive run refuses, naming the shortfall. Only --force
        /// (not --yes, not a prompt) marks a version no current version
        /// supersedes — that releases the unit's only current version
        #[arg(long)]
        force: bool,
    },
}

#[derive(Serialize)]
struct SnapshotRow {
    id: i64,
    unit: String,
    version: i64,
    status: String,
    /// Table-only until CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b). Renamed to `file_count` to match `snapshot create
    /// --json`'s existing key for the same `file_count` column.
    #[serde(rename = "file_count")]
    files: Option<i64>,
    /// Table-only until CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b). Raw bytes; renamed to `total_size` to match
    /// `snapshot create --json`'s existing key for the same `total_size`
    /// column.
    #[serde(rename = "total_size")]
    size: Option<i64>,
    /// Table-only until CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b); RFC 3339 with `Z` in the JSON (ADR-0012 item 212).
    /// When the version was taken (`db::version_dates`): null for a version
    /// a rebuild made from a tape that does not say, never the rebuild's day.
    #[serde(
        rename = "created_at",
        serialize_with = "crate::render::json_time_opt_ser"
    )]
    created: Option<String>,
    /// `snapshots.created_at`, which for a rebuilt version is the day of the
    /// rebuild: what the table says beside "not recorded".
    #[serde(skip)]
    in_catalog: String,
}

/// `snapshot list --json` shape. `files`/`size`/`created` were table-only
/// until CTO decision 2026-09-11 (architecture review C2 follow-up, C2b).
fn snapshot_rows_to_json(rows: &[SnapshotRow]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap()
}

/// `snapshot list`'s table (ADR-0012 item 212): borderless, sizes human
/// (binary: a data size), times in UTC.
fn snapshot_table(rows: &[SnapshotRow], width: Option<usize>) -> String {
    crate::render::table_with(
        &[
            "id", "unit", "version", "status", "files", "size", "created",
        ],
        rows.iter()
            .map(|r| {
                vec![
                    r.id.to_string(),
                    r.unit.clone(),
                    format!("v{}", r.version),
                    r.status.clone(),
                    r.files.map(|n| n.to_string()).unwrap_or_default(),
                    r.size
                        .map(crate::util::format_bytes_binary)
                        .unwrap_or_default(),
                    crate::render::taken_time(r.created.as_deref(), &r.in_catalog),
                ]
            })
            .collect(),
        width,
    )
}

/// `snapshots.status`'s CHECK constraint
/// (`src/db/migrations/026_drop_unwritten_states.sql`, which dropped
/// `superseded` and `failed`: nothing ever wrote either, issue #362). Pinned
/// to the live schema by `snapshot_statuses_equal_the_live_check`.
const SNAPSHOT_STATUSES: &[&str] = &["created", "staged", "current", "reclaimable", "purged"];

/// `snapshot list --status` is a usage error when it names anything other
/// than one of `SNAPSHOT_STATUSES` (issue #171, ADR-0012).
fn validate_snapshot_status(value: &str) -> Result<()> {
    crate::config::validate_closed_set("--status", value, SNAPSHOT_STATUSES)
        .map_err(TapectlError::Other)
}

/// What one unit's `snapshot create` printed: its line and its JSON object.
struct Created {
    line: String,
    json: serde_json::Value,
}

/// `snapshot create` of one unit.
fn create_one(conn: &Connection, config: &Config, name: &str) -> Result<Created> {
    // ADR-0012 / issue #159: `snapshot_create_detailed` may report an
    // existing version instead of minting one — `outcome.minted` says which.
    // Success either way, not a refusal. `outcome.snapshot_id` names the row
    // (new or reused) to look up below regardless.
    let outcome = staging::snapshot_create_detailed(conn, name, config)?;

    let (total_size, file_count): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT total_size, file_count FROM snapshots WHERE id = ?1",
        params![outcome.snapshot_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    // #542: what this walk left out, minted or not (item 252: every snapshot
    // reports it), so a file on no tape is never silent. A run that mints
    // nothing reports its own walk, not the older version's stored list.
    let left_out = outcome.walk_left_out;

    let json = serde_json::json!({
        "snapshot_id": outcome.snapshot_id,
        "unit": name,
        "version": outcome.version,
        "total_size": total_size,
        "file_count": file_count,
        // Same shape whether minted or not (issue #159): one key, `true` on
        // the created path, `false` when an existing version was reported
        // instead — never two different JSON shapes for the same command.
        "minted": outcome.minted,
        "left_out": left_out.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
    });
    let mut line = if outcome.minted {
        format!(
            "snapshot created: {} v{} ({}, {})",
            name,
            outcome.version,
            crate::render::plural(file_count.unwrap_or(0), "file", "files"),
            crate::util::format_bytes_binary(total_size.unwrap_or(0)),
        )
    } else {
        format!(
            "unit \"{name}\" is unchanged since v{}; no snapshot created",
            outcome.version,
        )
    };
    line.push_str(&left_out_lines(&left_out));
    Ok(Created { line, json })
}

/// How many left-out things `snapshot create` names in its text before it
/// counts the rest; `--json` and the catalog carry them all.
const LEFT_OUT_LINES: usize = 20;

/// The lines naming what a version left out: the pattern or the socket
/// rule, the path, and for a folder what was under it (#542). Empty when
/// nothing was left out. Names are escaped as the index escapes them, so a
/// name with a newline stays on its line.
fn left_out_lines(rows: &[crate::db::snapshot_left_out::LeftOut]) -> String {
    use crate::db::snapshot_left_out::Reason;
    let mut out = String::new();
    for row in rows.iter().take(LEFT_OUT_LINES) {
        let why = match (row.reason, &row.pattern) {
            (Reason::Pattern, Some(p)) => format!("pattern {p}"),
            _ => "socket".to_string(),
        };
        let what = if row.folder {
            format!(
                "folder, {why}, {} under it, {}",
                crate::render::plural(row.files, "file", "files"),
                crate::util::format_bytes_binary(row.bytes)
            )
        } else if row.reason == Reason::Socket {
            why
        } else {
            format!("{why}, {}", crate::util::format_bytes_binary(row.bytes))
        };
        out.push_str(&format!(
            // The stored form is the escaped one (§1.5; item 297): printed as it is.
            "\n  left out: {} ({what})",
            row.path
        ));
    }
    if rows.len() > LEFT_OUT_LINES {
        out.push_str(&format!(
            "\n  and {} more left out; `--json` lists them all",
            rows.len() - LEFT_OUT_LINES
        ));
    }
    out
}

/// The error a `snapshot create` of `named` units ends with, `None` when
/// every unit was snapshotted. One unit named: its own error, exactly as
/// before. Several: one error naming each unit that failed and why; and
/// when a signal stopped the run before the units in `not_started`, a stop
/// (`Interrupted`) that names them and the command that snapshots them.
///
/// `done` is each unit that was snapshotted, by its line. The text output
/// printed those lines as each unit finished, so the error says they are
/// above; under `--json` nothing went to stdout (one document, item 212: the
/// error is it), so the error names them itself.
fn end_of_run(
    named: usize,
    mut failed: Vec<(&str, TapectlError)>,
    not_started: &[&str],
    done: &[String],
    json_output: bool,
) -> Option<TapectlError> {
    if failed.is_empty() && not_started.is_empty() {
        return None;
    }
    if named == 1 && not_started.is_empty() {
        return Some(failed.remove(0).1);
    }
    let mut failures = String::new();
    for (name, e) in &failed {
        failures.push_str(&format!("\n  {name}: {e}"));
    }
    let snapshotted = if !json_output {
        String::new()
    } else if done.is_empty() {
        "\nnone was snapshotted".to_string()
    } else {
        format!("\nsnapshotted:\n  {}", done.join("\n  "))
    };
    if !not_started.is_empty() {
        return Some(TapectlError::Interrupted(format!(
            "snapshot create stopped on a signal before {}; run `tapectl snapshot create {}` \
             to snapshot {}{}{failures}{snapshotted}",
            not_started.join(", "),
            not_started.join(" "),
            if not_started.len() == 1 { "it" } else { "them" },
            if failed.is_empty() { "" } else { ". Failed:" },
        )));
    }
    let head = if failed.len() == named {
        format!("all {named} units failed:")
    } else if json_output {
        format!(
            "{} of {named} failed:",
            crate::render::plural(failed.len() as i64, "unit", "units")
        )
    } else {
        format!(
            "{} of {named} failed (the others are reported above):",
            crate::render::plural(failed.len() as i64, "unit", "units")
        )
    };
    Some(TapectlError::Other(format!(
        "{head}{failures}{snapshotted}"
    )))
}

/// `snapshot create` of `names`, each judged and reported on its own (ADR-0012
/// item 210): the named form, and `--all-pending` once it has the list.
fn create_named(
    conn: &Connection,
    config: &Config,
    names: &[String],
    json_output: bool,
) -> Result<()> {
    let rows = create_named_rows(conn, config, names, json_output)?;
    if json_output {
        crate::render::print_json(&serde_json::Value::Array(rows));
    }
    Ok(())
}

/// [`create_named`] without its closing JSON document: the rows, for a caller
/// that has more to say in the same document (`--all-pending`, #539).
fn create_named_rows(
    conn: &Connection,
    config: &Config,
    names: &[String],
    json_output: bool,
) -> Result<Vec<serde_json::Value>> {
    for (i, n) in names.iter().enumerate() {
        if names[..i].contains(n) {
            return Err(TapectlError::Other(format!(
                "unit \"{n}\" is named twice; a unit is snapshotted once"
            )));
        }
    }
    // ADR-0012 item 210: several units, each judged and reported on
    // its own as it finishes; a unit that fails does not stop the
    // ones after it.
    let mut rows = Vec::with_capacity(names.len());
    let mut done: Vec<String> = Vec::with_capacity(names.len());
    let mut failed: Vec<(&str, TapectlError)> = Vec::new();
    let mut not_started: Vec<&str> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        // Issue #404: a signal stops the run between units, the
        // next unit's walk not started.
        if i > 0 && crate::signal::is_interrupted() {
            not_started = names[i..].iter().map(String::as_str).collect();
            break;
        }
        match create_one(conn, config, name) {
            Ok(created) => {
                if !json_output {
                    println!("{}", created.line);
                }
                rows.push(created.json);
                done.push(created.line);
            }
            Err(e) => failed.push((name, e)),
        }
    }
    // ADR-0012 item 212, one shape and one document: under --json an
    // array, one object per unit, whether one unit was named or
    // several (as `stage create` prints); and only when every unit
    // was snapshotted. On any failure the error is the one document
    // (JSON on stdout under --json), naming what was snapshotted.
    if let Some(err) = end_of_run(names.len(), failed, &not_started, &done, json_output) {
        return Err(err);
    }
    Ok(rows)
}

/// `snapshot create --all-pending` (ADR-0012 item 225): every active unit
/// that needs a snapshot (CONTEXT.md: never archived, or dirty), in name
/// order, snapshotted as `create_named` snapshots named units, then a total.
/// An unstaged unit (#529) is Pending too but has its snapshot: `snapshot
/// create` would mint nothing, so the run names it with the `stage create`
/// that it needs, and never says "nothing pending" while one exists.
///
/// Pending is decided by `report::dirty_rows`, the one scan `status` and
/// `report dirty` count it by (`fingerprint::classify` per active unit). A
/// unit that scan could not read (a dotfile it refuses) is not pending and
/// not snapshotted, and the run does not end clean (ADR-0012 item 249, #539):
/// it names each such unit on stderr, finishes the units it could scan, and
/// then exits non-zero, never saying "nothing pending" about a unit it did
/// not scan.
fn create_all_pending(conn: &Connection, config: &Config, json_output: bool) -> Result<()> {
    let mut pending: Vec<String> = Vec::new();
    let mut unstaged: Vec<String> = Vec::new();
    let mut not_scanned: Vec<(String, String)> = Vec::new();
    let (mut never_archived, mut dirty) = (0i64, 0i64);
    for row in crate::cli::report::dirty_rows(conn, None, &config.defaults.global_excludes)? {
        match row.state {
            "new" => never_archived += 1,
            "dirty" => dirty += 1,
            // Snapshotted already: it needs `stage create`, which the run
            // says instead of minting nothing for it.
            "unstaged" => {
                unstaged.push(row.name);
                continue;
            }
            "unreadable" => {
                let why = row.error.unwrap_or_else(|| "unreadable".to_string());
                eprintln!(
                    "warning: unit \"{}\" was not scanned, so it is not snapshotted: {why}",
                    row.name
                );
                not_scanned.push((row.name, why));
                continue;
            }
            _ => continue,
        }
        pending.push(row.name);
    }
    let skipped_error = |rows: &[serde_json::Value]| -> Option<TapectlError> {
        if not_scanned.is_empty() {
            return None;
        }
        let names: Vec<&str> = not_scanned.iter().map(|(n, _)| n.as_str()).collect();
        let error = TapectlError::Other(format!(
            "{} not scanned, so {} not snapshotted and may be pending: {}; \
             `tapectl report dirty` says why",
            crate::render::plural(names.len() as i64, "unit was", "units were"),
            if names.len() == 1 {
                "it was"
            } else {
                "they were"
            },
            names.join(", ")
        ));
        Some(TapectlError::with_json(
            serde_json::json!({
                "snapshotted": rows,
                "not_scanned": not_scanned
                    .iter()
                    .map(|(n, why)| serde_json::json!({"unit": n, "error": why}))
                    .collect::<Vec<_>>(),
            }),
            error,
        ))
    };
    let total_line = || {
        format!(
            "total: {} ({never_archived} never archived, {dirty} dirty)",
            crate::render::plural(pending.len() as i64, "pending unit", "pending units"),
        )
    };
    let unstaged_line = || {
        format!(
            "{} never staged: tapectl stage create {}",
            crate::render::plural(
                unstaged.len() as i64,
                "unit has a snapshot",
                "units have a snapshot"
            ),
            unstaged.join(" ")
        )
    };
    if pending.is_empty() {
        if let Some(err) = skipped_error(&[]) {
            return Err(err);
        }
        if json_output {
            crate::render::print_json(&serde_json::Value::Array(Vec::new()));
        } else if unstaged.is_empty() {
            println!("nothing pending: every active unit's source matches its newest snapshot");
        } else {
            println!("nothing to snapshot: {}", unstaged_line());
        }
        return Ok(());
    }
    let rows = create_named_rows(conn, config, &pending, json_output)?;
    if let Some(err) = skipped_error(&rows) {
        if !json_output {
            println!("{}", total_line());
        }
        return Err(err);
    }
    if json_output {
        crate::render::print_json(&serde_json::Value::Array(rows));
    } else {
        println!("{}", total_line());
        if !unstaged.is_empty() {
            println!("{}", unstaged_line());
        }
    }
    Ok(())
}

pub fn run(
    conn: &Connection,
    _paths: &TapectlPaths,
    config: &Config,
    command: &SnapshotCommands,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    match command {
        SnapshotCommands::Create {
            name: names,
            all_pending,
        } => {
            // Issue #241: the sha256 directory walk IS the work — the
            // only way to know whether content changed (and so whether a
            // new version would be minted) is to run it, so there is
            // nothing cheaper to offer as a preview.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "snapshot create",
                    "the directory walk and hash comparison that decide whether a new \
                     version would be minted ARE the command's own work.",
                ));
            }
            if *all_pending {
                create_all_pending(conn, config, json_output)?;
            } else {
                create_named(conn, config, names, json_output)?;
            }
        }

        SnapshotCommands::Diff { name, v1, v2 } => {
            snapshot_diff(conn, name, *v1, *v2, json_output)?;
        }

        SnapshotCommands::Delete {
            name,
            version,
            force,
        } => {
            // Issue #241: a dry run refuses exactly what the real delete
            // would refuse (on tape, a write session holding the staged
            // slices, staged data without --force): `delete_refusal` is the
            // checks `plan_delete` makes in its transaction, read here
            // without one, touching no row and no staged file.
            if dry_run {
                let only_copy =
                    crate::destructive::snapshot::delete_refusal(conn, name, *version, *force)?;
                if let Some(only_copy) = only_copy {
                    eprintln!("warning: {}", only_copy.sentence());
                }
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"unit": name, "version": version, "dry_run": true}),
                    );
                } else {
                    println!("would delete snapshot {name} v{version} (DRY RUN — no changes made)");
                }
                return Ok(());
            }
            snapshot_delete(conn, name, *version, *force, globals.yes, json_output)?;
        }

        SnapshotCommands::Purge { name, version } => {
            // Issue #241: a dry run refuses exactly what the real purge
            // would refuse: it asks the purge's own plan, which only reads.
            if dry_run {
                crate::destructive::snapshot::plan_purge(conn, name, *version)?;
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"unit": name, "version": version, "dry_run": true}),
                    );
                } else {
                    println!("would purge snapshot {name} v{version} (DRY RUN — no changes made)");
                }
                return Ok(());
            }
            snapshot_purge(conn, name, *version, json_output)?;
        }

        SnapshotCommands::MarkReclaimable {
            name,
            version,
            force,
        } => {
            // Issue #241: enforces policy preconditions including the
            // tape-only 2x copy multiplier (Milestone 6) — a gate a dry
            // run must reproduce exactly or it lies about what the real
            // run would refuse. Refuse rather than risk that divergence.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "snapshot mark-reclaimable",
                    "it enforces the resolved policy's coverage preconditions (including the \
                     tape-only 2x copy multiplier), a gate a preview would have to reproduce \
                     exactly or risk being wrong.",
                ));
            }
            // Issue #348: the global `--yes` is the same advance Tier-2
            // consent `--force` is here — `consent::confirm`'s
            // non-interactive refusal tells the operator to re-run with
            // `--yes`, which is only true if it arrives.
            snapshot_mark_reclaimable(conn, config, name, *version, *force, globals)?;
        }

        SnapshotCommands::List { unit, status } => {
            if let Some(st) = status {
                validate_snapshot_status(st)?;
            }
            // ADR-0012 item 212: an unknown --unit is an error, never an
            // empty list.
            if let Some(name) = unit {
                if crate::db::queries::get_unit_by_name(conn, name)?.is_none() {
                    return Err(TapectlError::UnitNotFound(name.clone()));
                }
            }
            let mut sql = format!(
                "SELECT s.id, u.name, s.version, s.status, s.file_count,
                        s.total_size, {}, s.created_at
                 FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE 1=1",
                crate::db::version_dates::taken_at_sql("s")
            );
            let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

            if let Some(unit_name) = unit {
                sql.push_str(" AND u.name = ?");
                param_values.push(Box::new(unit_name.clone()));
            }
            if let Some(st) = status {
                sql.push_str(" AND s.status = ?");
                param_values.push(Box::new(st.clone()));
            }
            sql.push_str(" ORDER BY u.name, s.version DESC");

            let params: Vec<&dyn rusqlite::types::ToSql> =
                param_values.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows: Vec<SnapshotRow> = stmt
                .query_map(params.as_slice(), |row| {
                    let size: Option<i64> = row.get(5)?;
                    Ok(SnapshotRow {
                        id: row.get(0)?,
                        unit: row.get(1)?,
                        version: row.get(2)?,
                        status: row.get(3)?,
                        files: row.get::<_, Option<i64>>(4)?,
                        size,
                        created: row.get(6)?,
                        in_catalog: row.get(7)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            if json_output {
                crate::render::print_json(&snapshot_rows_to_json(&rows));
            } else if rows.is_empty() {
                println!("no snapshots found");
            } else {
                println!("{}", snapshot_table(&rows, crate::render::terminal_width()));
            }
        }
    }
    Ok(())
}

/// Purge a reclaimable snapshot (remove its `files` rows, mark purged).
pub fn snapshot_purge(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    json_output: bool,
) -> Result<()> {
    let purge = crate::destructive::snapshot::plan_purge(conn, unit_name, version)?;
    crate::destructive::snapshot::apply_purge(conn, &purge)?;

    if json_output {
        crate::render::print_json(
            &serde_json::json!({"unit": unit_name, "version": version, "status": "purged"}),
        );
    } else {
        println!("snapshot {unit_name} v{version} purged");
    }
    Ok(())
}

/// Delete an unwritten snapshot.
pub fn snapshot_delete(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    force: bool,
    assume_yes: bool,
    json_output: bool,
) -> Result<()> {
    if let Some(only_copy) =
        crate::destructive::snapshot::delete_refusal(conn, unit_name, version, force)?
    {
        // The owner's ruling of 2026-12-25: `--force` alone does not give up
        // what may be the only copy.
        crate::cli::consent::confirm(
            &format!("delete snapshot \"{unit_name}\" v{version}"),
            &[format!("{}.", only_copy.sentence())],
            assume_yes,
        )?;
        if assume_yes {
            eprintln!("warning: {}. Deleting them now", only_copy.fact());
        }
    }
    let delete = crate::destructive::snapshot::plan_delete(conn, unit_name, version, force)?;
    let status = crate::destructive::snapshot::apply_delete(conn, delete)?;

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
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        yes: assume_yes,
        ..
    } = globals;
    let reclaim =
        crate::destructive::snapshot::plan_mark_reclaimable(conn, config, unit_name, version)?;
    let status = &reclaim.status;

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
    } = &reclaim.verdict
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
                    reason.clone(),
                    "(`--force` or `--yes` confirms this in advance)".to_string(),
                ],
                force || assume_yes,
            )?,
        }
    }

    crate::destructive::snapshot::apply_mark_reclaimable(conn, &reclaim)?;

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

    // Q71 (U4): a purged version's file list was removed, so its side would
    // read as empty and every file as added or removed: refuse it by name.
    // Q72 (U10): only "no such row" is "not found"; any other database error
    // (a busy catalog above all) is returned as itself.
    let side = |v: i64| -> Result<i64> {
        let (id, status): (i64, String) = conn
            .query_row(
                "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
                params![unit.id, v],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| {
                crate::cli::not_found_or_db_error(e, || {
                    TapectlError::Other(format!("snapshot v{v} not found"))
                })
            })?;
        if status == "purged" {
            return Err(TapectlError::Other(format!(
                "snapshot {unit_name} v{v} is purged: its file list was removed, so there is \
                 nothing to compare"
            )));
        }
        Ok(id)
    };
    let snap1_id = side(v1)?;
    let snap2_id = side(v2)?;

    // Get files from both snapshots
    let files1 = get_file_map(conn, snap1_id)?;
    let files2 = get_file_map(conn, snap2_id)?;

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();
    let mut unchanged = 0;

    for (path, (size2, mtime2, hash2)) in &files2 {
        match files1.get(path) {
            None => added.push((path.clone(), *size2)),
            Some((size1, mtime1, hash1)) => {
                // Q75: a hash is compared only when both sides have one (a
                // version is hashed when it is staged, not when it is
                // snapshotted); otherwise the dirty check's own rule, size
                // and mtime.
                let differs = match (hash1, hash2) {
                    (Some(h1), Some(h2)) => h1 != h2 || size1 != size2,
                    _ => size1 != size2 || !crate::db::files::mtime_agrees(*mtime1, *mtime2),
                };
                if differs {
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
            // Q71: the text's lists, as new keys.
            "files": {
                "added": added.iter()
                    .map(|(p, size)| serde_json::json!({"path": p, "size": size}))
                    .collect::<Vec<_>>(),
                "removed": removed.iter()
                    .map(|(p, size)| serde_json::json!({"path": p, "size": size}))
                    .collect::<Vec<_>>(),
                "modified": modified.iter()
                    .map(|(p, old, new)| {
                        serde_json::json!({"path": p, "old_size": old, "new_size": new})
                    })
                    .collect::<Vec<_>>(),
            },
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

/// path -> (size, mtime_ns, sha256), sorted by path.
type FileMap = std::collections::BTreeMap<String, (i64, Option<i64>, Option<String>)>;

fn get_file_map(conn: &Connection, snapshot_id: i64) -> Result<FileMap> {
    // A BTreeMap: the lists come out sorted by path (Q75).
    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.size_bytes, fv.mtime_ns, fv.sha256 FROM {}
         WHERE fv.snapshot_id = ?1 AND fv.kind <> 0",
        crate::db::files::VERSION_FILES
    ))?;
    let map = stmt
        .query_map(params![snapshot_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    crate::db::files::sha256_column(row.get(3)?),
                ),
            ))
        })?
        .collect::<std::result::Result<std::collections::BTreeMap<_, _>, _>>()?;
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A catalog with units `unit1` and `unit2`, each a directory of one
    /// file under `root`.
    fn two_units(root: &std::path::Path) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        for u in ["unit1", "unit2"] {
            let dir = root.join(u);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), u).unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt,
                                    status)
                 VALUES (?1, ?1, ?2, ?3, 'mtime_size', 1, 'active')",
                params![u, tid, dir.to_str().unwrap()],
            )
            .unwrap();
        }
        conn
    }

    fn versions(conn: &Connection, unit: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM snapshots s JOIN units u ON u.id = s.unit_id
             WHERE u.name = ?1",
            params![unit],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// #542: `snapshot create` names what the patterns and the socket rule
    /// left out, in its line and in `--json`'s new `left_out` key; an
    /// unchanged unit reports what its newest version left out.
    #[test]
    fn create_names_what_was_left_out_in_its_line_and_its_json() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = two_units(tmp.path());
        let dir = tmp.path().join("unit1");
        std::fs::write(dir.join("a.nfo"), b"12345").unwrap();
        std::fs::create_dir_all(dir.join(".cache")).unwrap();
        std::fs::write(dir.join(".cache/x"), b"123").unwrap();
        let _l = std::os::unix::net::UnixListener::bind(dir.join("s.sock")).unwrap();
        let mut config = Config::default();
        config.defaults.global_excludes = vec!["*.nfo".into(), ".cache/".into()];

        for pass in ["minted", "unchanged"] {
            let created = create_one(&conn, &config, "unit1").unwrap();
            let left = created.json["left_out"].as_array().unwrap_or_else(|| {
                panic!("{pass}: no left_out key in {}", created.json);
            });
            let mut seen: Vec<(String, String, String, i64, i64)> = left
                .iter()
                .map(|r| {
                    (
                        r["reason"].as_str().unwrap().to_string(),
                        r["path"].as_str().unwrap().to_string(),
                        r["kind"].as_str().unwrap().to_string(),
                        r["files"].as_i64().unwrap(),
                        r["bytes"].as_i64().unwrap(),
                    )
                })
                .collect();
            seen.sort();
            assert_eq!(
                seen,
                vec![
                    ("pattern".into(), ".cache".into(), "folder".into(), 1, 3),
                    ("pattern".into(), "a.nfo".into(), "file".into(), 1, 5),
                    ("socket".into(), "s.sock".into(), "file".into(), 1, 0),
                ],
                "{pass}"
            );
            for needle in ["a.nfo", ".cache", "s.sock", "*.nfo", "socket"] {
                assert!(
                    created.line.contains(needle),
                    "{pass}: {needle} in {}",
                    created.line
                );
            }
        }
    }

    /// #542 with ADR-0012 item 252 ("every snapshot reports what a pattern
    /// left out"), #592 C2-1: a run that mints nothing reports what THIS
    /// walk left out, not the older version's stored list. A file made
    /// since, which a pattern leaves out, is named.
    #[test]
    fn an_unchanged_run_names_what_this_walk_left_out() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = two_units(tmp.path());
        let dir = tmp.path().join("unit1");
        let mut config = Config::default();
        config.defaults.global_excludes = vec!["*.tmp".into()];

        let first = create_one(&conn, &config, "unit1").unwrap();
        assert_eq!(first.json["minted"], true);
        assert!(!first.line.contains("b.tmp"));

        std::fs::write(dir.join("b.tmp"), b"scratch").unwrap();
        let second = create_one(&conn, &config, "unit1").unwrap();
        assert_eq!(
            second.json["minted"], false,
            "a left-out file is not content"
        );
        assert!(
            second.line.contains("b.tmp"),
            "the walk left b.tmp out and must say so: {}",
            second.line
        );
        let left = second.json["left_out"].as_array().unwrap();
        assert!(left.iter().any(|r| r["path"] == "b.tmp"), "{}", second.json);
    }

    /// Issue #404 with ADR-0012 item 210: a signal stops a `snapshot create`
    /// of several units between units. The unit being walked finishes, the
    /// next is not started, and the stop names it and the command to run.
    #[test]
    fn a_signal_stops_several_units_between_units() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = two_units(tmp.path());
        let paths = TapectlPaths::new(tmp.path().join("home"));
        let create = SnapshotCommands::Create {
            name: vec!["unit1".into(), "unit2".into()],
            all_pending: false,
        };
        crate::signal::interrupt_this_thread(true);
        let err = run(
            &conn,
            &paths,
            &Config::default(),
            &create,
            Globals {
                json: true,
                ..Globals::default()
            },
        );
        crate::signal::interrupt_this_thread(false);
        let err = err.unwrap_err();
        assert!(matches!(err, TapectlError::Interrupted(_)), "{err}");
        let text = err.to_string();
        assert!(
            text.contains("before unit2") && text.contains("`tapectl snapshot create unit2`"),
            "{text}"
        );
        assert_eq!((versions(&conn, "unit1"), versions(&conn, "unit2")), (1, 0));

        // Positive control: with no signal both are snapshotted.
        run(
            &conn,
            &paths,
            &Config::default(),
            &create,
            Globals {
                json: true,
                ..Globals::default()
            },
        )
        .unwrap();
        assert_eq!(versions(&conn, "unit2"), 1);
    }

    /// Issue #171 / ADR-0012: `snapshot list --status` must be a usage
    /// error naming the accepted set for anything outside
    /// `snapshots.status`'s CHECK constraint.
    #[test]
    fn validate_snapshot_status_rejects_a_typo_naming_accepted_values() {
        let err = validate_snapshot_status("curent").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("curent"), "{msg}");
        assert!(msg.contains("current"), "{msg}");
        assert!(msg.contains("reclaimable"), "{msg}");
    }

    /// Issue #362: the `--status` closed set is the live CHECK, not a copy
    /// of a migration that a later one superseded (`superseded`/`failed`
    /// sat here long after anything could have set them).
    #[test]
    fn snapshot_statuses_equal_the_live_check() {
        let mut ours: Vec<String> = SNAPSHOT_STATUSES.iter().map(|s| s.to_string()).collect();
        ours.sort();
        assert_eq!(ours, crate::db::live_status_check("snapshots"));
    }

    #[test]
    fn validate_snapshot_status_accepts_every_real_status() {
        for s in SNAPSHOT_STATUSES {
            assert!(
                validate_snapshot_status(s).is_ok(),
                "{s} should be accepted"
            );
        }
    }

    /// `snapshot list --json` shape (issue: C2 row-listing drift).
    /// `files`/`size`/`created` are additive since CTO decision 2026-09-11
    /// (architecture review C2 follow-up, C2b). The byte count
    /// (125_829_121) is deliberately not an even multiple of 1 MiB, proving
    /// the JSON carries the raw fact rather than a value recomputed from
    /// the table's "120 MiB" text.
    #[test]
    fn pin_snapshot_rows_json_shape() {
        let rows = vec![
            SnapshotRow {
                id: 10,
                unit: "backups".to_string(),
                version: 3,
                status: "current".to_string(),
                files: Some(42),
                size: Some(125_829_121),
                // As SQLite's datetime('now') stores it; the JSON says it in
                // RFC 3339 with `Z` (ADR-0012 item 212).
                created: Some("2026-07-01 00:00:00".to_string()),
                in_catalog: "2026-07-01 00:00:00".to_string(),
            },
            SnapshotRow {
                id: 11,
                unit: "photos".to_string(),
                version: 1,
                status: "reclaimable".to_string(),
                files: None,
                size: None,
                // A rebuilt version no tape dates.
                created: None,
                in_catalog: "2026-07-02 00:00:00".to_string(),
            },
        ];
        let value = snapshot_rows_to_json(&rows);
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"created_at":"2026-07-01T00:00:00Z","file_count":42,"id":10,"status":"current","total_size":125829121,"unit":"backups","version":3},{"created_at":null,"file_count":null,"id":11,"status":"reclaimable","total_size":null,"unit":"photos","version":1}]"#
        );

        // The table (ADR-0012 item 212): borderless, one header case, the
        // size human and binary, the time in UTC.
        let table = snapshot_table(&rows, None);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["Id", "Unit", "Version", "Status", "Files", "Size", "Created"],
            "one header case: {table}"
        );
        assert!(
            lines[1].contains("120.0 MiB") && lines[1].contains("2026-07-01 00:00 UTC"),
            "{table}"
        );
        assert!(
            lines[2].contains("not recorded (rebuilt 2026-07-02 00:00 UTC)"),
            "{table}"
        );
        assert!(!table.contains('|') && !table.contains('+'), "{table}");
    }

    /// #539 (B11): a unit whose dotfile the scan refuses was skipped with a
    /// stderr warning, and with nothing else pending the run printed
    /// "nothing pending" and exited 0. Now it finishes the units it could scan
    /// and ends in an error naming the unit (non-zero), whether or not
    /// anything else was pending; under `--json` the error carries what was
    /// snapshotted.
    #[test]
    fn all_pending_ends_in_an_error_naming_a_unit_it_could_not_scan() {
        let root = tempfile::tempdir().unwrap();
        let conn = two_units(root.path());
        std::fs::write(
            root.path().join("unit2").join(".tapectl-unit.toml"),
            "[excludes]\npattern = [\"*.env\"]\n",
        )
        .unwrap();
        let config = Config::default();

        // unit1 is never archived: snapshotted; unit2 is skipped; the run errs.
        let err = create_all_pending(&conn, &config, false).expect_err("a skip is not success");
        assert!(err.to_string().contains("unit2"), "{err}");
        assert_eq!(versions(&conn, "unit1"), 1, "the scannable unit was done");
        assert_eq!(versions(&conn, "unit2"), 0);

        // Nothing else pending: the same error, never the all-clear.
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();
        let err = create_all_pending(&conn, &config, true).expect_err("still not success");
        assert!(err.to_string().contains("unit2"), "{err}");
        assert!(
            matches!(err, TapectlError::WithJson { .. }),
            "--json carries the document: {err:?}"
        );
    }
}

#[cfg(test)]
pub(crate) mod command_tests {
    use super::*;
    use crate::cli::test_support::{insert_file, volume_retire_consent};
    use crate::destructive::BEFORE_THE_COMMIT;
    use std::fs;
    use std::path::Path;

    mod adr0004_copy_eligibility {
        use super::*;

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

            let err = snapshot_mark_reclaimable(
                &conn,
                &config,
                "only-version",
                1,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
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

            snapshot_mark_reclaimable(&conn, &config, "only-version", 1, true, Globals::default())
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
            let err = snapshot_mark_reclaimable(&conn, &config, &name, 1, false, Globals::default()).expect_err(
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
            snapshot_mark_reclaimable(
                &conn,
                &config,
                "rec-both-sealed",
                1,
                false,
                Globals::default(),
            )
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
            snapshot_mark_reclaimable(&conn, &config, name, 1, true, Globals::default())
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
            let err = snapshot_mark_reclaimable(&conn, &config, name, 1, true, Globals::default())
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
        /// `cli::snapshot::run`, the dispatch `main` calls with the `Globals` it builds from `cli.yes`,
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
                Globals::default(),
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
            run(
                &conn,
                &paths,
                &config,
                &mark("rec-yes"),
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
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

            let err = snapshot_mark_reclaimable(
                &conn,
                &config,
                "agree-blocked",
                1,
                false,
                Globals::default(),
            )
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
            snapshot_mark_reclaimable(&conn, &config, "agree-ok", 1, false, Globals::default())
                .expect("assess said Releasable, so the gate must accept");
        }

        /// The superseding version's copies all came back with an import not
        /// settled: the gate asks, with `assess`'s reason, and `--yes`
        /// answers; settled, it does not ask.
        #[test]
        fn copies_an_import_brought_back_are_asked_about_until_it_is_settled() {
            use crate::policy::reclaimable::tests::import_that_returned;
            let world = || {
                let (conn, unit) = setup("agree-back", 2, "sealed", "active");
                import_that_returned(&conn, &["agree-back-SEALED", "agree-back-OTHER"], true);
                (conn, unit)
            };
            let config = Config::default();
            let mark = |conn: &Connection, globals| {
                snapshot_mark_reclaimable(conn, &config, "agree-back", 1, false, globals)
            };
            let (conn, unit) = world();
            let ReclaimVerdict::Blocked { reason, .. } = assess(&conn, &config, &unit, 1).unwrap()
            else {
                panic!("in doubt");
            };
            let msg = mark(&conn, Globals::default())
                .expect_err("in doubt")
                .to_string();
            assert!(msg.contains(&format!("\n{reason}\n")), "{msg}");
            assert!(msg.contains("refused: non-interactive session"), "{msg}");
            crate::db::marks::settle_imports(&conn).unwrap();
            mark(&conn, Globals::default()).expect("settled: nothing to ask");

            let yes = Globals {
                yes: true,
                ..Globals::default()
            };
            mark(&world().0, yes).expect("Tier 2: --yes answers");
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

            let err = snapshot_mark_reclaimable(&conn, &config, name, 1, false, Globals::default())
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

            snapshot_mark_reclaimable(&conn, &config, name, 1, true, Globals::default())
                .expect("Tier 2: --force confirms the shortfall in advance");
            assert_eq!(status(&conn), "reclaimable");
        }
    }

    pub(crate) mod every_write_restates_the_status_it_read {
        use super::*;
        use crate::cli::test_support::every_write_restates_the_status_it_read::{
            assert_the_row_changed, before_the_commit_on_another_connection, before_the_commit_run,
            events, events_by_action, exit_code_of, take_the_hook,
        };
        use crate::cli::volume::retire::tests::floor_read_again::world;

        pub(crate) fn snapshot_status(conn: &Connection) -> String {
            conn.query_row("SELECT status FROM snapshots", [], |r| r.get(0))
                .unwrap()
        }

        /// Another `snapshot mark-reclaimable` of the same version, between
        /// this one's consent and its commit.
        #[test]
        fn snapshot_mark_reclaimable_refuses_when_the_snapshot_changed() {
            let (conn, db_file, _, _, _, _tmp) = world();
            before_the_commit_on_another_connection(&db_file, |other| {
                snapshot_mark_reclaimable(
                    other,
                    &Config::default(),
                    "unitA",
                    1,
                    true,
                    Globals::default(),
                )
                .expect("the other marking");
            });
            let run = snapshot_mark_reclaimable(
                &conn,
                &Config::default(),
                "unitA",
                1,
                true,
                Globals::default(),
            );
            take_the_hook();
            let err = run.expect_err("v1 changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "mark snapshot unitA v1 reclaimable",
                "snapshot unitA/v1",
                "current",
                "reclaimable",
            );
            assert_eq!(
                events_by_action(&conn, "mark_reclaimable"),
                1,
                "the other's row only"
            );
            assert_eq!(
                exit_code_of(
                    &[
                        "tapectl",
                        "--json",
                        "snapshot",
                        "mark-reclaimable",
                        "unitA",
                        "--version",
                        "1",
                        "--force"
                    ],
                    err
                ),
                2
            );
        }

        /// Review 16 CP-3 (ruled 2026-12-22): a purged version is not marked
        /// reclaimable again. Its file list is gone, so the move gave
        /// nothing and made `catalog list` read it as an empty version.
        /// Refused (exit 2), with --force too; the row stays `purged` and no
        /// event is written.
        #[test]
        fn mark_reclaimable_refuses_a_purged_version() {
            let (conn, _db_file, _, _, _, _tmp) = world();
            let config = Config::default();
            let snap: i64 = conn
                .query_row("SELECT id FROM snapshots", [], |r| r.get(0))
                .unwrap();
            crate::db::files::fixture::insert(&conn, snap, "a.txt", 5, "regular", None);
            snapshot_mark_reclaimable(&conn, &config, "unitA", 1, true, Globals::default())
                .unwrap();
            snapshot_purge(&conn, "unitA", 1, false).unwrap();
            assert_eq!(snapshot_status(&conn), "purged");
            let events_before = events(&conn);

            for force in [false, true] {
                let err = snapshot_mark_reclaimable(
                    &conn,
                    &config,
                    "unitA",
                    1,
                    force,
                    Globals::default(),
                )
                .expect_err("a purged version is not marked again");
                let msg = err.to_string();
                assert!(msg.contains("v1") && msg.contains("purged"), "{msg}");
                assert!(msg.contains("file list"), "it says what is gone: {msg}");
                assert_eq!(
                    exit_code_of(
                        &[
                            "tapectl",
                            "--json",
                            "snapshot",
                            "mark-reclaimable",
                            "unitA",
                            "--version",
                            "1",
                            "--force"
                        ],
                        err
                    ),
                    crate::error::EXIT_ERROR,
                    "refused, exit 2: {msg}"
                );
            }
            assert_eq!(snapshot_status(&conn), "purged", "nothing changed");
            assert_eq!(events(&conn), events_before, "no event");
        }

        /// `snapshot purge` deletes the version's file list before it writes
        /// the status: a row changed since the question rolls that back too.
        #[test]
        fn snapshot_purge_refuses_when_the_snapshot_changed_and_keeps_its_files() {
            let (conn, db_file, _, _, _, _tmp) = world();
            let snap: i64 = conn
                .query_row("SELECT id FROM snapshots", [], |r| r.get(0))
                .unwrap();
            crate::db::files::fixture::insert(&conn, snap, "a.txt", 5, "regular", None);
            snapshot_mark_reclaimable(
                &conn,
                &Config::default(),
                "unitA",
                1,
                true,
                Globals::default(),
            )
            .unwrap();
            let events_before = events(&conn);
            before_the_commit_run(&db_file, "UPDATE snapshots SET status = 'current'");
            let run = snapshot_purge(&conn, "unitA", 1, false);
            take_the_hook();
            let err = run.expect_err("v1 changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "purge snapshot unitA v1",
                "snapshot unitA/v1",
                "reclaimable",
                "current",
            );
            assert_eq!(snapshot_status(&conn), "current", "the race ran");
            assert_eq!(
                crate::db::files::fixture::count(&conn, snap, None),
                1,
                "the file list is rolled back with it"
            );
            assert_eq!(events(&conn), events_before);
            assert_eq!(
                exit_code_of(
                    &[
                        "tapectl",
                        "--json",
                        "snapshot",
                        "purge",
                        "unitA",
                        "--version",
                        "1"
                    ],
                    err
                ),
                2
            );
        }
    }

    /// A-4 (#613): a change and its audit row are one transaction. With
    /// the audit row refused (a trigger in the test catalog), the change is
    /// rolled back; without the trigger, the same call commits both.
    pub(crate) mod audit_row_with_its_change {
        use super::*;

        pub(crate) fn refuse_audit_rows(conn: &Connection) {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_the_audit_row BEFORE INSERT ON main.events
                 BEGIN SELECT RAISE(ABORT, 'the audit row cannot be written'); END;",
            )
            .unwrap();
        }

        pub(crate) fn allow_audit_rows(conn: &Connection) {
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
                snapshot_mark_reclaimable(
                    conn,
                    &Config::default(),
                    "unitA",
                    1,
                    true,
                    Globals::default(),
                )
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

    // ── issue #55: snapshot delete — transactional cascade + no orphaned files ──

    /// Fixture: unit + snapshot v1 with a `staged` stage_set whose slice
    /// rows point at real files on disk, plus a `files` row, so a
    /// delete has something to cascade through.
    pub(crate) fn setup_deletable_snapshot(
        dir: &Path,
    ) -> (Connection, i64, Vec<std::path::PathBuf>) {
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
    pub(crate) fn insert_volume(conn: &Connection, label: &str) -> i64 {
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
    pub(crate) fn insert_write(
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

        snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap();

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
        let run = snapshot_delete(&conn, "unit1", 1, true, true, false);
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

        let err = snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap_err();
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
            Globals {
                dry_run: true,
                ..Globals::default()
            },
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
        snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap();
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

        let err = snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap_err();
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

            snapshot_delete(&conn, "unit1", 1, true, true, false)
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

        snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap();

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
        snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap();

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
        snapshot_delete(&conn, "unit2", 1, true, true, false).unwrap();
        assert!(
            !session_dir.exists(),
            "session dir must be removed once no writes row references it"
        );
    }

    /// `snapshot delete --dry-run`'s verdict, for comparing with the delete's.
    pub(crate) fn delete_dry_run(conn: &Connection, dir: &Path) -> Result<()> {
        crate::cli::snapshot::run(
            conn,
            &crate::config::TapectlPaths::new(dir.to_path_buf()),
            &crate::config::Config::default(),
            &crate::cli::snapshot::SnapshotCommands::Delete {
                name: "unit1".into(),
                version: 1,
                force: true,
            },
            Globals {
                dry_run: true,
                ..Globals::default()
            },
        )
    }

    pub(crate) fn snapshot_rows(conn: &Connection, snap_id: i64) -> i64 {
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

        let msg = snapshot_delete(&conn, "unit1", 1, true, true, false)
            .expect_err("a resumable write's slices must not be deleted")
            .to_string();
        assert!(
            msg.contains("interrupted write on volume \"VOL-INT\"")
                && msg.contains("cannot delete"),
            "{msg}"
        );
        crate::cli::remedy_commands::assert_names_parsing_commands(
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
        snapshot_delete(&conn, "unit1", 1, true, true, false)
            .expect("once the write is given up, the delete goes through");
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

        let msg = snapshot_delete(&conn, "unit1", 1, true, true, false)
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
        snapshot_delete(&conn, "unit1", 1, true, true, false)
            .expect("with no session running, a planned row holds nothing");
        assert_eq!(snapshot_rows(&conn, snap_id), 0);
    }

    /// Review 18 F3: a `stage create` of the version running now (its stage
    /// set's lock held) keeps the snapshot, whatever `--force` says, in the
    /// dry run as in the delete; one that crashed does not.
    #[test]
    fn delete_is_refused_while_a_stage_of_the_version_is_running() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = crate::db::open(&db_file).unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        let (snap_id, _) = add_unit_snapshot(&conn, tid, "unit1", tmp.path());
        conn.execute("UPDATE stage_sets SET status = 'staging'", [])
            .unwrap();
        let set: i64 = conn
            .query_row("SELECT id FROM stage_sets", [], |r| r.get(0))
            .unwrap();
        let running = crate::staging::lock::acquire(&db_file, set).unwrap();

        for force in [false, true] {
            let msg = snapshot_delete(&conn, "unit1", 1, force, true, false)
                .expect_err("its stage is running")
                .to_string();
            assert_eq!(
                msg,
                "cannot delete v1 of \"unit1\": a stage of it is running now. Stop that \
                 `stage create` first, or let it finish"
            );
        }
        let dry = delete_dry_run(&conn, tmp.path()).unwrap_err().to_string();
        assert!(dry.contains("a stage of it is running now"), "{dry}");

        drop(running);
        snapshot_delete(&conn, "unit1", 1, false, true, false)
            .expect("a crashed stage holds nothing");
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

        let err = snapshot_delete(&conn, "unit1", 1, true, true, false).unwrap_err();
        assert!(
            err.to_string().contains("completed write"),
            "expected the existing completed-write refusal, got: {err}"
        );
        assert!(
            err.to_string().contains("cannot delete"),
            "expected the existing completed-write refusal, got: {err}"
        );
    }
}
