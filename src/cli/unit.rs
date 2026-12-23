use std::fs;
use std::path::Path;

use clap::Subcommand;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::cli::Globals;
use crate::config::{Config, TapectlPaths};
use crate::db::queries;
use crate::destructive::{evidence_json, Commit};
use crate::error::{Result, TapectlError};

#[derive(Subcommand, Debug)]
pub enum UnitCommands {
    /// Register a directory as a unit
    ///
    /// Writes a .tapectl-unit.toml into the directory, which carries the
    /// unit's identity, so a renamed or moved folder is still the same unit.
    Init {
        /// The directory
        path: String,
        /// The tenant the unit belongs to
        #[arg(long)]
        tenant: String,
        /// The unit's name (default: made from its path, with a leading /media or /mnt dropped)
        #[arg(long)]
        name: Option<String>,
        /// A tag to give the unit (repeat it for several)
        #[arg(long, short)]
        tag: Vec<String>,
        /// The archive set whose policy the unit follows
        #[arg(long)]
        archive_set: Option<String>,
    },

    /// Register each subdirectory of a directory as a unit
    ///
    /// Each is registered as `unit init` registers it; one that cannot be is
    /// skipped and named, and the others are registered.
    ///
    /// Exit status: 0 = every folder registered, or already the unit at its
    /// path; 1 = a folder was refused or failed (each is named).
    InitBulk {
        /// The directory whose subdirectories become units
        path: String,
        /// The tenant the units belong to
        #[arg(long)]
        tenant: String,
        /// A tag to give every unit (repeat it for several)
        #[arg(long, short)]
        tag: Vec<String>,
    },

    /// List the units, with their tenant, path and tags
    List {
        /// Only this tenant's units
        #[arg(long)]
        tenant: Option<String>,
        /// Only the units of this status (active, tape_only, missing)
        #[arg(long)]
        status: Option<String>,
        /// Only the units with this tag
        #[arg(long, short)]
        tag: Option<String>,
    },

    /// Show a unit's details, or with --dirty whether it changed
    Info {
        /// The unit's name, or its directory
        name: String,
        /// Whether it changed since its last snapshot, instead of its details
        ///
        /// Clean, dirty (with the files added, removed and modified) or never
        /// archived, from a scan of its directory by its checksum mode.
        #[arg(long)]
        dirty: bool,
    },

    /// Copy a unit's staged slices, still encrypted, to a directory
    ///
    /// The slices of the unit's newest staged stage set, as they lie in the
    /// staging area (nothing is read from tape), with a manifest of their
    /// sha256 sums. They stay encrypted, so the copy is as safe to carry as
    /// a tape.
    Export {
        /// The unit
        #[arg(value_name = "UNIT")]
        unit: String,
        /// The directory to copy the slices into
        #[arg(long, value_name = "DIR")]
        to: String,
    },

    /// Add or remove a unit's tags
    ///
    /// The tags are written to the catalog and to the unit's
    /// .tapectl-unit.toml. A tag is not content: it mints no new version.
    Tag {
        /// The unit
        name: String,
        /// A tag to add (repeat it for several)
        #[arg(long)]
        add: Vec<String>,
        /// A tag to remove (repeat it for several)
        #[arg(long)]
        remove: Vec<String>,
    },

    /// Rename a unit
    Rename {
        /// The unit's current name
        current: String,
        /// Its new name
        new: String,
    },

    /// Register the units whose .tapectl-unit.toml is under a watch root
    ///
    /// Scans `[discovery] watch_roots` for unit dotfiles: a new one is
    /// registered, a moved one updated, and the rest left unchanged.
    ///
    /// Exit status: 0 = a clean scan; 1 = a unit's folder was refused or
    /// failed (each is named). A watch root that is skipped (not a
    /// directory, as when unmounted) is named and is not a refusal.
    Discover,

    /// Check a unit's files against the newest staged version's checksums
    ///
    /// A file whose content or size differs is CHANGED when its modified time
    /// moved since the snapshot (an edit, which `snapshot create` archives).
    /// When it did not, a content difference is BITROT and a size difference
    /// SIZE_MISMATCH. With no modified time recorded it cannot tell: a
    /// content difference counts with BITROT, a size difference is
    /// SIZE_MISMATCH.
    ///
    /// Exit status: 0 = every file matches or is CHANGED; 1 = a file is
    /// BITROT, MISSING or a SIZE_MISMATCH; 2 = an error.
    CheckIntegrity {
        /// The unit
        name: String,
    },

    /// Mark a unit tape-only: its tapes are all there is, its source may go
    ///
    /// Refused while the unit is short of its copies or locations, or dirty,
    /// unless confirmed (--force, --yes, or a terminal's prompt); a unit
    /// that was never archived is refused whatever the flags.
    MarkTapeOnly {
        /// The unit
        name: String,
        /// Mark it though it is short of copies or locations, or dirty
        ///
        /// Confirms in advance, as the global --yes does: mark the unit even
        /// though it is short of its copy floor (the larger of its policy's
        /// min_copies and the sum of its copies_at targets), the copy target
        /// at each location of its copies_at map (an archive set's
        /// required_locations counts as one copy at each name), both times
        /// [compaction] tape_only_safety_multiplier, the tape-only floor, or
        /// the [defaults] min_locations count of places (never multiplied),
        /// or is dirty (changed since its last snapshot). Without either flag
        /// a terminal asks, and a non-interactive run refuses, naming each
        /// shortfall. It never overrides the refusal of a unit that no tape
        /// holds.
        #[arg(long)]
        force: bool,
    },

    /// Remove a unit no tape holds or ever held from the catalog
    ///
    /// For a unit that was registered and never reached a tape. It drops the
    /// unit, its snapshots and its staged slices, with their files in the
    /// staging directory, and says so before it asks (--yes confirms in
    /// advance; without a terminal and without it, it refuses). A unit that
    /// any write put on a tape is refused, naming the volume, whatever the
    /// flags and whatever became of that tape since.
    ///
    /// The unit's folder and the .tapectl-unit.toml in it are never touched.
    /// A folder that is still there under a collection's root is registered
    /// again by the next `collection sync`.
    ///
    /// Exit status: 0 = removed; 2 = an error or a refusal; 75 = the catalog
    /// was busy.
    Remove {
        /// The unit
        #[arg(value_name = "UNIT")]
        name: String,
    },
}

/// Table-only: `unit list --json` is [`unit_json`] of each unit, so there is
/// no hand-rolled JSON derived from `UnitRow` to keep in sync. The
/// `Serialize` derive and its pin below exist for structural parity with the
/// other row structs; nothing in `run()` calls it.
#[derive(Serialize)]
struct UnitRow {
    name: String,
    status: String,
    tenant: String,
    path: String,
    tags: String,
}

/// `unit list`'s table (ADR-0012 item 212): borderless, one header case.
fn unit_table(rows: &[UnitRow], width: Option<usize>) -> String {
    crate::render::table_with(
        &["name", "status", "tenant", "path", "tags"],
        rows.iter()
            .map(|r| {
                vec![
                    r.name.clone(),
                    r.status.clone(),
                    r.tenant.clone(),
                    r.path.clone(),
                    r.tags.clone(),
                ]
            })
            .collect(),
        width,
    )
}

/// A unit as `unit list`, `unit init` and `unit info` print it under
/// `--json` (ADR-0012 item 212, OQ5): `db::models::Unit`'s fields with its
/// tenant and archive set by name (`tenant`, `archive_set`; null when it has
/// none) in place of their database ids, and its times in RFC 3339 with `Z`.
fn unit_json(
    unit: &crate::db::models::Unit,
    tenant: &str,
    archive_set: Option<&str>,
) -> serde_json::Value {
    let mut v = serde_json::to_value(unit).expect("a unit serializes");
    if let Some(o) = v.as_object_mut() {
        o.remove("tenant_id");
        o.remove("archive_set_id");
        o.insert("tenant".into(), serde_json::json!(tenant));
        o.insert("archive_set".into(), serde_json::json!(archive_set));
        for key in ["created_at", "last_scanned"] {
            let time = o
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(crate::render::json_time);
            if let Some(time) = time {
                o.insert(key.into(), serde_json::json!(time));
            }
        }
    }
    v
}

/// The names [`unit_json`] prints for a unit's tenant and archive set.
fn tenant_and_archive_set(
    conn: &Connection,
    unit: &crate::db::models::Unit,
) -> Result<(String, Option<String>)> {
    let tenant = queries::get_tenant_by_id(conn, unit.tenant_id)?
        .map(|t| t.name)
        .unwrap_or_else(|| "?".to_string());
    let archive_set = match unit.archive_set_id {
        Some(id) => Some(conn.query_row(
            "SELECT name FROM archive_sets WHERE id = ?1",
            [id],
            |r| r.get(0),
        )?),
        None => None,
    };
    Ok((tenant, archive_set))
}

/// `units.status`'s CHECK constraint (`src/db/migrations/026_drop_unwritten_states.sql`,
/// which dropped `retired`: nothing ever wrote it, issue #362). Pinned to the
/// live schema by `unit_statuses_equal_the_live_check`.
const UNIT_STATUSES: &[&str] = &["active", "tape_only", "missing"];

/// `unit list --status` is a usage error when it names anything other than
/// one of `UNIT_STATUSES` (issue #171, ADR-0012) — an unrecognised value
/// used to answer with an empty (or unfiltered) list rather than refusing.
fn validate_unit_status(value: &str) -> Result<()> {
    crate::config::validate_closed_set("--status", value, UNIT_STATUSES)
        .map_err(TapectlError::Other)
}

pub fn run(
    conn: &Connection,
    _paths: &TapectlPaths,
    config: &Config,
    command: &UnitCommands,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    match command {
        UnitCommands::Init {
            path,
            tenant,
            name,
            tag,
            archive_set,
        } => {
            // Issue #241: `init_unit` writes `.tapectl-unit.toml` into the
            // operator's OWN source tree and resolves auto-generated-name
            // collisions as it goes; reproducing that safely without
            // writing would duplicate its logic in two places that could
            // drift.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "unit init",
                    "it writes `.tapectl-unit.toml` into the source directory and resolves \
                     name collisions as it goes; a faithful preview would duplicate that logic.",
                ));
            }
            // ADR-0012 item 220: a folder registered before 1.9.0 whose
            // dotfile was never written is completed, not refused as nested.
            let registration = crate::unit::register_unit(
                conn,
                config,
                path,
                tenant,
                name.as_deref(),
                tag,
                archive_set.as_deref(),
            )?;
            let unit_id = registration.id();
            if json_output {
                let unit =
                    queries::get_unit_by_name(conn, &resolve_unit_name(conn, unit_id)?)?.unwrap();
                let (tenant, archive_set) = tenant_and_archive_set(conn, &unit)?;
                crate::render::print_json(&unit_json(&unit, &tenant, archive_set.as_deref()));
            } else {
                let unit_name = resolve_unit_name(conn, unit_id)?;
                match registration {
                    crate::unit::Registration::Created(_) => {
                        println!("unit \"{unit_name}\" initialized (id={unit_id})")
                    }
                    crate::unit::Registration::Completed(_) => println!(
                        "unit \"{unit_name}\" was registered without its {}; written now with \
                         the unit's own identity (id={unit_id})",
                        crate::unit::dotfile::UNIT_DOTFILE
                    ),
                }
            }
        }

        UnitCommands::InitBulk { path, tenant, tag } => {
            // Issue #241: same reasoning as `unit init`, multiplied over
            // every subdirectory.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "unit init-bulk",
                    "it writes `.tapectl-unit.toml` into every subdirectory it registers; a \
                     faithful preview would duplicate `unit init`'s own logic.",
                ));
            }
            let results = crate::unit::init_bulk(conn, config, path, tenant, tag)?;
            let mut success = 0;
            let mut failed = 0;
            let mut refused = false;
            // Q71: the text's per-folder lines, as a new `units` key.
            let mut listed = Vec::new();
            for (dir, result) in &results {
                listed.push(match result {
                    Ok(id) => serde_json::json!({"path": dir, "id": id, "error": null}),
                    Err(e) => {
                        serde_json::json!({"path": dir, "id": null, "error": e.to_string()})
                    }
                });
                match result {
                    Ok(id) => {
                        if !json_output {
                            println!("  ok: {dir} (id={id})");
                        }
                        success += 1;
                    }
                    Err(e) => {
                        if !json_output {
                            println!("  skip: {dir}: {e}");
                        }
                        failed += 1;
                        // ADR-0012 item 365 (Q13, review 15 UX2-1): a folder
                        // that is already the unit at its path is a re-run's
                        // skip, not a refusal.
                        if queries::get_unit_by_path(conn, dir)?.is_none() {
                            refused = true;
                        }
                    }
                }
            }
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"success": success, "failed": failed, "units": listed}),
                );
            } else {
                println!(
                    "{} created, {failed} skipped",
                    crate::render::plural(success, "unit", "units")
                );
            }
            if refused {
                return Ok(crate::error::EXIT_WARNING);
            }
        }

        UnitCommands::List {
            tenant,
            status,
            tag,
        } => {
            if let Some(s) = status {
                validate_unit_status(s)?;
            }
            let tenant_id = if let Some(name) = tenant {
                Some(crate::tenant::require_tenant(conn, name)?.id)
            } else {
                None
            };
            let listed = unit_list(conn, tenant_id, status.as_deref(), tag.as_deref())?;

            if json_output {
                let units: Vec<serde_json::Value> = listed
                    .iter()
                    .map(|l| unit_json(&l.unit, &l.tenant, l.archive_set.as_deref()))
                    .collect();
                crate::render::print_json(&serde_json::Value::Array(units));
            } else if listed.is_empty() {
                println!("no units found");
            } else {
                let rows: Vec<UnitRow> = listed
                    .into_iter()
                    .map(|l| UnitRow {
                        name: l.unit.name.clone(),
                        status: l.unit.status.clone(),
                        tenant: l.tenant,
                        path: l.unit.current_path.clone().unwrap_or_default(),
                        tags: l.tags.join(", "),
                    })
                    .collect();
                println!("{}", unit_table(&rows, crate::render::terminal_width()));
            }
        }

        UnitCommands::Export { unit, to } => {
            crate::cli::export::export_unit(conn, unit, to, globals)?;
        }

        UnitCommands::Info { name, dirty } if *dirty => {
            show_dirty_status(conn, name, json_output, &config.defaults.global_excludes)?;
        }

        UnitCommands::Info { name, .. } => {
            let unit = resolve_unit(conn, name)?;
            let tags = queries::get_tags_for_unit(conn, unit.id)?;
            let tenant = queries::get_tenant_by_id(conn, unit.tenant_id)?;
            // Issue #150: `unit_path_history` has been written on every
            // rename since 001_initial.sql and read by nothing. This is the
            // detail view, so this is where the trail belongs.
            let prior_paths = queries::unit_path_history(conn, unit.id)?;

            if json_output {
                // ADR-0012 item 212 (OQ5): the tenant and the archive set by
                // name, times in RFC 3339 with `Z`.
                let (tenant_name, archive_set) = tenant_and_archive_set(conn, &unit)?;
                let prior: Vec<serde_json::Value> = prior_paths
                    .iter()
                    .map(|rec| {
                        serde_json::json!({
                            "path": rec.path,
                            "observed_at": crate::render::json_time(&rec.observed_at),
                        })
                    })
                    .collect();
                crate::render::print_json(&serde_json::json!({
                    "unit": unit_json(&unit, &tenant_name, archive_set.as_deref()),
                    "tags": tags,
                    "tenant": tenant_name,
                    "prior_paths": prior,
                }));
            } else {
                println!("Unit: {}", unit.name);
                println!("  UUID:          {}", unit.uuid);
                println!("  Status:        {}", unit.status);
                println!(
                    "  Tenant:        {}",
                    tenant.map(|t| t.name).unwrap_or_else(|| "?".into())
                );
                println!(
                    "  Path:          {}",
                    unit.current_path.as_deref().unwrap_or("(none)")
                );
                println!("  Checksum mode: {}", unit.checksum_mode);
                println!("  Encrypted:     {}", unit.encrypt);
                println!(
                    "  Created:       {}",
                    crate::render::table_time(&unit.created_at)
                );
                if !tags.is_empty() {
                    println!("  Tags:          {}", tags.join(", "));
                }
                if !prior_paths.is_empty() {
                    // "recorded at" and not "moved away", because
                    // `observed_at` is when the unit was seen AT that path;
                    // the table has no departure timestamp.
                    println!("  Prior paths:   (newest first, recorded at)");
                    for rec in &prior_paths {
                        println!(
                            "    {}  {}",
                            crate::render::table_time(&rec.observed_at),
                            rec.path
                        );
                    }
                }
            }
        }

        UnitCommands::Tag { name, add, remove } => {
            let unit = resolve_unit(conn, name)?;
            // Issue #241: pure precheck-then-UPDATE with no policy gate —
            // compute the resulting set in memory instead of writing it.
            if dry_run {
                for tag in add {
                    crate::unit::validate_tag(tag)?;
                }
                let tags = crate::unit::preview_tags(
                    queries::get_tags_for_unit(conn, unit.id)?,
                    add,
                    remove,
                );
                if json_output {
                    let mut obj = serde_json::json!({"name": unit.name, "tags": tags});
                    obj["dry_run"] = serde_json::json!(true);
                    crate::render::print_json(&obj);
                } else {
                    println!(
                        "unit \"{}\": tags would become [{}] (DRY RUN — no changes made)",
                        unit.name,
                        tags.join(", ")
                    );
                }
                return Ok(crate::error::EXIT_SUCCESS);
            }
            // Issue #359: the database AND the unit's dotfile.
            let tags = crate::unit::tag_unit(conn, &unit, add, remove)?;
            if json_output {
                crate::render::print_json(&serde_json::json!({"name": unit.name, "tags": tags}));
            } else {
                println!("unit \"{}\": tags = [{}]", unit.name, tags.join(", "));
            }
        }

        UnitCommands::Rename { current, new } => {
            // Issue #241: reproduces `rename_unit`'s own preconditions
            // (unit exists, new name valid and free) so a dry run refuses
            // exactly what the real rename would refuse.
            if dry_run {
                queries::get_unit_by_name(conn, current)?
                    .ok_or_else(|| TapectlError::UnitNotFound(current.clone()))?;
                crate::naming::validate_unit_name(new)?;
                if queries::get_unit_by_name(conn, new)?.is_some() {
                    return Err(TapectlError::UnitAlreadyExists(new.clone()));
                }
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"old_name": current, "new_name": new, "dry_run": true}),
                    );
                } else {
                    println!(
                        "unit \"{current}\" would be renamed to \"{new}\" (DRY RUN — no \
                         changes made)"
                    );
                }
                return Ok(crate::error::EXIT_SUCCESS);
            }
            crate::unit::rename_unit(conn, current, new)?;
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"old_name": current, "new_name": new}),
                );
            } else {
                println!("unit \"{current}\" renamed to \"{new}\"");
            }
        }

        UnitCommands::Discover => {
            // Issue #241: a filesystem-to-DB reconciliation (like
            // `archive_set sync`/`collection sync`) — the scan itself
            // decides created/updated/unchanged as it walks, so a faithful
            // preview would duplicate `discovery::discover`'s own logic.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "unit discover",
                    "the watch-root scan decides created/updated/unchanged as it walks; a \
                     faithful preview would duplicate that reconciliation logic.",
                ));
            }
            let report = crate::unit::discovery::discover(conn, config)?;
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "created": report.created,
                    "updated": report.updated,
                    "unchanged": report.unchanged,
                    "errors": report.errors,
                    // Q71: the text's "skipped roots" line, as a new key.
                    "skipped_roots": report.skipped_roots,
                }));
            } else {
                println!(
                    "discover: {} created, {} updated, {} unchanged",
                    report.created, report.updated, report.unchanged
                );
                if !report.skipped_roots.is_empty() {
                    println!("  skipped roots: {}", report.skipped_roots.join(", "));
                }
                for err in &report.errors {
                    println!("  error: {err}");
                }
            }
            // ADR-0012 item 365 (Q13, review 15 UX2-1): a folder refused or
            // failed is not a clean scan. A skipped watch root stays advisory.
            if !report.errors.is_empty() {
                return Ok(crate::error::EXIT_WARNING);
            }
        }

        UnitCommands::CheckIntegrity { name } => {
            // ADR-0012 item 220: 1 on a damaged or missing file, the
            // CHANGED-only code otherwise (`changed_exit_code`).
            return unit_check_integrity(conn, name, json_output);
        }

        UnitCommands::MarkTapeOnly { name, force } => {
            // Issue #241: `unit_mark_tape_only` (below in this file)
            // enforces the copy floor, the copy targets and min_locations —
            // a gate a dry run must reproduce exactly or it lies about
            // what the real run would refuse. Refuse rather than risk
            // that divergence.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "unit mark-tape-only",
                    "it enforces the resolved policy's copy floor, copy targets and \
                     min_locations, a gate a preview would have to reproduce exactly or risk \
                     being wrong.",
                ));
            }
            // Issue #348: the global `--yes` is the same advance Tier-2
            // consent `--force` is here — `consent::confirm`'s
            // non-interactive refusal tells the operator to re-run with
            // `--yes`, which is only true if it arrives.
            unit_mark_tape_only(conn, config, name, *force || assume_yes, json_output)?;
        }

        UnitCommands::Remove { name } => unit_remove(conn, config, name, globals)?,
    }
    Ok(crate::error::EXIT_SUCCESS)
}

/// One `unit list` row: the unit, its tenant's and archive set's names and
/// its tags (sorted).
struct ListedUnit {
    unit: crate::db::models::Unit,
    tenant: String,
    archive_set: Option<String>,
    tags: Vec<String>,
}

/// `unit list`'s rows, filtered by tenant, status and tag. Four queries
/// whatever the number of units (issue #417: it was two more per unit) —
/// the units, every tenant's name, every archive set's name, every unit's
/// tags — joined in memory.
fn unit_list(
    conn: &Connection,
    tenant_id: Option<i64>,
    status: Option<&str>,
    tag: Option<&str>,
) -> Result<Vec<ListedUnit>> {
    use std::collections::HashMap;

    let units = queries::list_units(conn, tenant_id, status)?;
    let tenants: HashMap<i64, String> = conn
        .prepare("SELECT id, name FROM tenants")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let archive_sets: HashMap<i64, String> = conn
        .prepare("SELECT id, name FROM archive_sets")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // `ORDER BY t.name` within each unit, as `queries::get_tags_for_unit`
    // orders one unit's tags.
    let mut tags: HashMap<i64, Vec<String>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT ut.unit_id, t.name FROM unit_tags ut
         JOIN tags t ON t.id = ut.tag_id
         ORDER BY ut.unit_id, t.name",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (unit_id, name) = row?;
        tags.entry(unit_id).or_default().push(name);
    }

    let mut out = Vec::new();
    for u in units {
        let unit_tags = tags.remove(&u.id).unwrap_or_default();
        if tag.is_some_and(|t| !unit_tags.iter().any(|x| x == t)) {
            continue;
        }
        let tenant = tenants
            .get(&u.tenant_id)
            .cloned()
            .unwrap_or_else(|| "?".to_string());
        let archive_set = u
            .archive_set_id
            .and_then(|id| archive_sets.get(&id).cloned());
        out.push(ListedUnit {
            unit: u,
            tenant,
            archive_set,
            tags: unit_tags,
        });
    }
    Ok(out)
}

/// Resolve a unit by name or path.
fn resolve_unit(conn: &Connection, name_or_path: &str) -> Result<crate::db::models::Unit> {
    // Try by name first
    if let Some(u) = queries::get_unit_by_name(conn, name_or_path)? {
        return Ok(u);
    }
    // Try by path
    if let Ok(abs) = std::fs::canonicalize(name_or_path) {
        if let Some(u) = queries::get_unit_by_path(conn, &abs.to_string_lossy())? {
            return Ok(u);
        }
    }
    Err(TapectlError::UnitNotFound(name_or_path.to_string()))
}

fn resolve_unit_name(conn: &Connection, unit_id: i64) -> Result<String> {
    let unit = conn.query_row(
        "SELECT name FROM units WHERE id = ?1",
        rusqlite::params![unit_id],
        |row| row.get(0),
    )?;
    Ok(unit)
}

/// One unit's dirty-scan verdict — split out from `show_dirty_status`'s
/// printing so the result is directly assertable in tests without
/// capturing stdout.
struct DirtyStatus {
    state: &'static str, // "clean" | "new" | "unstaged" | "dirty"
    changes: crate::collection::fingerprint::FingerprintDiff,
}

/// `unit info --dirty`'s scan: reuses `fingerprint::classify` — the same
/// scan the Collection layer (`collection sync|status|plan`) and `report
/// dirty` use — so this can never disagree with them about whether a
/// unit's disk matches its last snapshot (issue #36/H10). `global_excludes`
/// is `config.defaults.global_excludes` (issue #49), kept in lockstep with
/// those other callers.
fn dirty_status(
    conn: &Connection,
    unit: &crate::db::models::Unit,
    global_excludes: &[String],
) -> Result<DirtyStatus> {
    use crate::collection::fingerprint::{self, PendingReason};

    Ok(match fingerprint::classify(conn, unit, global_excludes)? {
        None => DirtyStatus {
            state: "clean",
            changes: fingerprint::FingerprintDiff::default(),
        },
        Some(p) if p.reason == PendingReason::New => DirtyStatus {
            state: "new",
            changes: fingerprint::FingerprintDiff::default(),
        },
        Some(p) if p.reason == PendingReason::Unstaged => DirtyStatus {
            state: "unstaged",
            changes: fingerprint::FingerprintDiff::default(),
        },
        Some(p) => DirtyStatus {
            state: "dirty",
            changes: p.changes,
        },
    })
}

fn show_dirty_status(
    conn: &Connection,
    name: &str,
    json_output: bool,
    global_excludes: &[String],
) -> Result<()> {
    let unit = resolve_unit(conn, name)?;
    let status = dirty_status(conn, &unit, global_excludes)?;

    if json_output {
        // CONTEXT.md: "Never Archived", never "new", in the JSON too
        // (ADR-0012 items 208 and 212), as `report dirty --json` says it.
        let state = match status.state {
            "new" => "never_archived",
            other => other,
        };
        crate::render::print_json(&serde_json::json!({
            "unit": unit.name,
            "state": state,
            "added": status.changes.added,
            "removed": status.changes.removed,
            "modified": status.changes.modified,
        }));
    } else {
        match status.state {
            "clean" => println!("unit \"{}\": clean", unit.name),
            // CONTEXT.md: "Never Archived", never "new" (ADR-0012 item 208).
            "new" => println!("unit \"{}\": never archived", unit.name),
            "unstaged" => println!(
                "unit \"{}\": its newest version was never staged (the source matches it)",
                unit.name
            ),
            _ => {
                println!(
                    "unit \"{}\": dirty ({} added, {} removed, {} modified)",
                    unit.name,
                    status.changes.added.len(),
                    status.changes.removed.len(),
                    status.changes.modified.len(),
                );
                // The audit's own wording ("shows specific changes") is why
                // this exists at all — a bare "dirty" doesn't tell an
                // operator whether it's safe to delete local data.
                for p in &status.changes.added {
                    println!("  + {p}");
                }
                for p in &status.changes.removed {
                    println!("  - {p}");
                }
                for p in &status.changes.modified {
                    println!("  ~ {p}");
                }
            }
        }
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
    #[cfg(test)]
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

/// `unit remove`: what it would drop, the question (Tier 2), the removal. The
/// dry run is the plan: it refuses what the real run refuses.
fn unit_remove(conn: &Connection, config: &Config, name: &str, globals: Globals) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let remove = crate::destructive::remove::plan_remove(conn, config, name)?;
    let facts = unit_remove_facts(config, &remove);
    let json = |more: serde_json::Value| {
        let mut out = serde_json::json!({
            "unit": name,
            "snapshots": remove.versions.len(),
            "staged_files": remove.staged.len(),
        });
        if let (Some(out), serde_json::Value::Object(more)) = (out.as_object_mut(), more) {
            out.extend(more);
        }
        crate::render::print_json(&out);
    };
    if dry_run {
        if json_output {
            json(serde_json::json!({"dry_run": true}));
        } else {
            println!("would remove unit \"{name}\" (DRY RUN — no changes made)");
            for fact in &facts {
                println!("  {fact}");
            }
        }
        return Ok(());
    }
    crate::cli::consent::confirm(&remove.action(), &facts, assume_yes)?;
    let removed = match crate::destructive::remove::apply_remove(conn, config, &remove)? {
        Commit::Done(removed) => removed,
        Commit::FloorMoved(e) => return Err(e),
    };
    for path in &removed.stranded {
        eprintln!(
            "warning: could not remove {}: nothing in the catalog names it now, so remove it by hand",
            path.display()
        );
    }
    if json_output {
        json(serde_json::json!({
            "removed": true,
            "staged_files_removed": removed.files_removed,
        }));
    } else {
        println!(
            "unit \"{name}\" removed from the catalog, with {} and {}",
            crate::render::plural(remove.versions.len() as i64, "snapshot", "snapshots"),
            crate::render::plural(removed.files_removed as i64, "staged file", "staged files"),
        );
        println!("{}", unit_remove_folder_fact(config, &remove.unit));
    }
    Ok(())
}

/// What `unit remove` drops and leaves, one line each.
fn unit_remove_facts(
    config: &Config,
    remove: &crate::destructive::remove::UnitRemove,
) -> Vec<String> {
    let versions = if remove.versions.is_empty() {
        "no snapshots".to_string()
    } else {
        format!(
            "{} ({})",
            crate::render::plural(remove.versions.len() as i64, "snapshot", "snapshots"),
            remove
                .versions
                .iter()
                .map(|(v, status)| format!("v{v} {status}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let staged = if remove.staged.is_empty() {
        "no staged files".to_string()
    } else {
        format!(
            "{} ({}) in {}",
            crate::render::plural(remove.staged.len() as i64, "staged file", "staged files"),
            crate::util::format_bytes_binary(remove.staged_bytes() as i64),
            config.staging.directory
        )
    };
    let mut facts = vec![
        format!(
            "drops from the catalog: unit \"{}\" ({}), {versions}",
            remove.unit.name, remove.unit.status
        ),
        format!("removes from disk: {staged}"),
        "no tape holds this unit or ever held it".to_string(),
        unit_remove_folder_fact(config, &remove.unit),
    ];
    if !remove.staged.is_empty() && !folder_is_there(&remove.unit) {
        facts.push(
            "its folder is not there, so THE STAGED FILES MAY BE THE ONLY COPY of its data: \
             `tapectl volume write` puts them on a tape instead"
                .to_string(),
        );
    }
    facts
}

fn folder_is_there(unit: &crate::db::models::Unit) -> bool {
    unit.current_path
        .as_deref()
        .is_some_and(|p| std::path::Path::new(p).exists())
}

/// What becomes of the unit's folder: nothing, and who registers it again.
fn unit_remove_folder_fact(config: &Config, unit: &crate::db::models::Unit) -> String {
    let dotfile = crate::unit::dotfile::UNIT_DOTFILE;
    let Some(path) = unit.current_path.as_deref() else {
        return "the catalog knows no folder of it, and touches none".to_string();
    };
    if !folder_is_there(unit) {
        return format!("its folder {path} is not there now");
    }
    let again = match crate::collection::Roots::of(config).collection_of(Some(path)) {
        Some(collection) => format!(
            "`tapectl collection sync` registers it again as a new unit while it lies under \
             collection \"{collection}\""
        ),
        None => "`tapectl unit init` (or `unit discover`, under a watch root) registers it again"
            .to_string(),
    };
    format!("its folder {path} and the {dotfile} in it are not touched: {again}")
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
    let crate::destructive::unit::MarkTapeOnly {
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
        change,
    } = crate::destructive::unit::plan_mark_tape_only(conn, config, unit_name)?;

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
    // #606 R-1: the newest version on no tape (`newest_copies`, its own
    // copies, read with the other facts).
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

    // ADR-0012 item 331: Tier 3 read again inside the IMMEDIATE transaction
    // that commits (`destructive::unit::apply_mark_tape_only`). Under
    // `--json` its refusal carries the shape the cartridge commands' refusal
    // at the commit carries, with the unit in the cartridge's place: the
    // unit, its status as read before the prompt, the consent and the reason.
    if let Commit::FloorMoved(e) = crate::destructive::unit::apply_mark_tape_only(conn, &change)? {
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "unit": unit_name, "status": change.status(),
                    "consent": "refused", "reason": e.to_string(),
                }),
                e,
            ));
        }
        return Err(e);
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use tempfile::TempDir;

    /// Issue #171 / ADR-0012: `unit list --status` must be a usage error
    /// naming the accepted set for anything outside `units.status`'s CHECK
    /// constraint, not a silently empty (or unfiltered) result.
    #[test]
    fn validate_unit_status_rejects_a_typo_naming_accepted_values() {
        let err = validate_unit_status("actve").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("actve"), "{msg}");
        assert!(msg.contains("active"), "{msg}");
        assert!(msg.contains("tape_only"), "{msg}");
    }

    /// Issue #362: the `--status` closed set is the live CHECK, not a copy
    /// of a migration that a later one superseded (`retired` sat here long
    /// after anything could have set it).
    #[test]
    fn unit_statuses_equal_the_live_check() {
        let mut ours: Vec<String> = UNIT_STATUSES.iter().map(|s| s.to_string()).collect();
        ours.sort();
        assert_eq!(ours, crate::db::live_status_check("units"));
    }

    /// Issue #417: `unit list` ran two queries per unit (its tenant, its
    /// tags). The statements it prepares are counted through SQLite's
    /// authorizer (one `SELECT` action per prepared SELECT) for 3 units and
    /// for 30, and must not grow with the units; the rows must be the same.
    #[test]
    fn unit_list_does_not_query_per_unit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let mut conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('fam', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO tags (name) VALUES ('photos'), ('tax')", [])
            .unwrap();
        let add = |conn: &Connection, n: usize| {
            for i in 0..n {
                conn.execute(
                    "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                     VALUES (?1, ?2, 1, ?3, 'active')",
                    params![
                        format!("uuid-{i:03}"),
                        format!("u{i:03}"),
                        format!("/d/{i}")
                    ],
                )
                .unwrap();
                let unit_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO unit_tags (unit_id, tag_id) VALUES (?1, ?2)",
                    params![unit_id, 1 + (i % 2) as i64],
                )
                .unwrap();
            }
        };
        let selects = |conn: &mut Connection| -> (usize, Vec<(String, String, String)>) {
            let n = Arc::new(AtomicUsize::new(0));
            let counter = n.clone();
            conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                if matches!(ctx.action, rusqlite::hooks::AuthAction::Select) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
            let rows = unit_list(conn, None, None, None).unwrap();
            conn.authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
            let rows = rows
                .into_iter()
                .map(|l| (l.unit.name, l.tenant, l.tags.join(",")))
                .collect();
            (n.load(Ordering::SeqCst), rows)
        };

        add(&conn, 3);
        let (few, rows) = selects(&mut conn);
        assert_eq!(
            rows[..2],
            [
                ("u000".into(), "fam".into(), "photos".into()),
                ("u001".into(), "fam".into(), "tax".into())
            ]
        );
        conn.execute("DELETE FROM unit_tags", []).unwrap();
        conn.execute("DELETE FROM units", []).unwrap();
        add(&conn, 30);
        let (many, rows) = selects(&mut conn);
        assert_eq!(rows.len(), 30);
        assert!(few > 0, "positive control: the authorizer counts SELECTs");
        assert_eq!(
            few, many,
            "unit list must prepare the same statements for 3 units as for 30"
        );

        // The tag filter keeps the units carrying that tag, in name order.
        let tax = unit_list(&conn, None, None, Some("tax")).unwrap();
        assert_eq!(tax.len(), 15);
        assert!(tax.iter().all(|l| l.tags == ["tax"]));
        assert!(unit_list(&conn, None, None, Some("none"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn validate_unit_status_accepts_every_real_status() {
        for s in UNIT_STATUSES {
            assert!(validate_unit_status(s).is_ok(), "{s} should be accepted");
        }
    }

    /// `UnitRow`'s own `Serialize` shape (issue: C2 row-listing drift). Not
    /// wired into `unit list --json`, which already serializes
    /// `db::models::Unit` directly -- see the doc comment on `UnitRow`.
    #[test]
    fn pin_unit_rows_json_shape() {
        let rows = vec![
            UnitRow {
                name: "photos".to_string(),
                status: "active".to_string(),
                tenant: "alice".to_string(),
                path: "/home/alice/photos".to_string(),
                tags: "family, vacation".to_string(),
            },
            UnitRow {
                name: "scratch".to_string(),
                status: "tape_only".to_string(),
                tenant: "?".to_string(),
                path: String::new(),
                tags: String::new(),
            },
        ];
        let value = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"name":"photos","path":"/home/alice/photos","status":"active","tags":"family, vacation","tenant":"alice"},{"name":"scratch","path":"","status":"tape_only","tags":"","tenant":"?"}]"#
        );

        // The table (ADR-0012 item 212): borderless, one header case.
        let table = unit_table(&rows, None);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["Name", "Status", "Tenant", "Path", "Tags"],
            "{table}"
        );
        // Aligned: each column starts where its header does.
        assert_eq!(lines[1].find("active"), lines[0].find("Status"), "{table}");
        assert_eq!(
            lines[2].find("tape_only"),
            lines[0].find("Status"),
            "{table}"
        );
        assert!(!table.contains('|') && !table.contains('+'), "{table}");
    }

    /// ADR-0012 item 212 (OQ5): a unit's JSON names its tenant and archive
    /// set instead of their database ids, and says its times in RFC 3339.
    #[test]
    fn unit_json_names_the_tenant_and_archive_set() {
        let unit = crate::db::models::Unit {
            id: 3,
            uuid: "uuid-3".into(),
            name: "photos".into(),
            tenant_id: 7,
            archive_set_id: Some(9),
            current_path: Some("/d/photos".into()),
            checksum_mode: "sha256".into(),
            encrypt: true,
            status: "active".into(),
            created_at: "2026-11-04 10:30:59".into(),
            last_scanned: None,
            notes: None,
            copies_at_frozen: None,
        };
        let v = unit_json(&unit, "alice", Some("family"));
        assert_eq!(v["tenant"], "alice", "{v}");
        assert_eq!(v["archive_set"], "family", "{v}");
        assert!(
            v.get("tenant_id").is_none() && v.get("archive_set_id").is_none(),
            "{v}"
        );
        assert_eq!(v["created_at"], "2026-11-04T10:30:59Z", "{v}");
        assert_eq!(v["last_scanned"], serde_json::Value::Null, "{v}");
        assert_eq!(v["name"], "photos", "{v}");
        assert_eq!(
            unit_json(&unit, "alice", None)["archive_set"],
            serde_json::Value::Null
        );
    }

    fn setup_unit(current_path: &str, checksum_mode: &str) -> (Connection, i64) {
        // Full migration set (not just 001) — snapshot_create's real walk
        // writes files.file_type/link_target, added by migration 005.
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, ?2, ?3, 1, 'active')",
            params![tid, current_path, checksum_mode],
        )
        .unwrap();
        let uid = conn.last_insert_rowid();
        (conn, uid)
    }

    #[test]
    fn a_clean_unit_reports_clean() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let (conn, _uid) = setup_unit(tmp.path().to_str().unwrap(), "mtime_size");
        crate::staging::snapshot_create(&conn, "unit1", &Config::default()).unwrap();
        // Written, so its newest snapshot is not waiting to be staged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        let unit = queries::get_unit_by_name(&conn, "unit1").unwrap().unwrap();
        let status = dirty_status(&conn, &unit, &[]).unwrap();
        assert_eq!(status.state, "clean");
        assert!(status.changes.is_empty());
    }

    #[test]
    fn a_never_archived_unit_reports_new() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let (conn, _uid) = setup_unit(tmp.path().to_str().unwrap(), "mtime_size");
        // No snapshot_create call — never archived.

        let unit = queries::get_unit_by_name(&conn, "unit1").unwrap().unwrap();
        let status = dirty_status(&conn, &unit, &[]).unwrap();
        assert_eq!(status.state, "new");
    }

    #[test]
    fn a_modified_unit_reports_dirty_and_names_the_changed_file() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("f.txt");
        std::fs::write(&file_path, b"hello").unwrap();
        let (conn, _uid) = setup_unit(tmp.path().to_str().unwrap(), "mtime_size");
        crate::staging::snapshot_create(&conn, "unit1", &Config::default()).unwrap();

        std::fs::write(&file_path, b"hello, world! now a different size").unwrap();

        let unit = queries::get_unit_by_name(&conn, "unit1").unwrap().unwrap();
        let status = dirty_status(&conn, &unit, &[]).unwrap();
        assert_eq!(status.state, "dirty");
        assert_eq!(status.changes.modified, vec!["f.txt".to_string()]);
    }

    #[test]
    fn show_dirty_status_runs_end_to_end_for_a_dirty_unit() {
        // Wiring smoke test: the CLI-facing function must run to completion
        // (JSON and plain) against a real dirty unit, not just the
        // underlying dirty_status() helper the tests above exercise
        // directly.
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("f.txt");
        std::fs::write(&file_path, b"hello").unwrap();
        let (conn, _uid) = setup_unit(tmp.path().to_str().unwrap(), "mtime_size");
        crate::staging::snapshot_create(&conn, "unit1", &Config::default()).unwrap();
        std::fs::write(&file_path, b"hello, world! now a different size").unwrap();

        show_dirty_status(&conn, "unit1", false, &[]).expect("plain output must succeed");
        show_dirty_status(&conn, "unit1", true, &[]).expect("json output must succeed");
    }
}

#[cfg(test)]
mod tag_tests {
    //! Issue #359(a): `unit tag` must leave the unit's dotfile agreeing
    //! with the database, exactly as `unit rename` does -- otherwise a
    //! later adoption (`unit discover`, `collection sync`) or rebuild from
    //! the dotfile restores the tags the operator removed.
    use super::*;
    use tempfile::TempDir;

    fn harness() -> (Connection, TempDir, TapectlPaths) {
        let conn = crate::db::open_memory().unwrap();
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        (conn, tmp, paths)
    }

    fn run_cmd(conn: &Connection, paths: &TapectlPaths, cmd: UnitCommands) {
        run(conn, paths, &Config::default(), &cmd, Globals::default()).unwrap();
    }

    #[test]
    fn unit_tag_writes_the_resulting_tags_into_the_dotfile() {
        let (conn, tmp, paths) = harness();
        let src = tmp.path().join("photos");
        std::fs::create_dir_all(&src).unwrap();
        run_cmd(
            &conn,
            &paths,
            UnitCommands::Init {
                path: src.to_string_lossy().to_string(),
                tenant: "alice".into(),
                name: Some("photos".into()),
                tag: vec!["old".into()],
                archive_set: None,
            },
        );
        let dotfile_path = src.join(".tapectl-unit.toml");
        // Hand-set a policy key, to prove the rewrite round-trips it.
        let mut raw = std::fs::read_to_string(&dotfile_path).unwrap();
        raw.push_str("\n[policy]\nslice_size = \"500M\"\n");
        std::fs::write(&dotfile_path, raw).unwrap();

        run_cmd(
            &conn,
            &paths,
            UnitCommands::Tag {
                name: "photos".into(),
                add: vec!["family".into(), "vacation".into()],
                remove: vec!["old".into()],
            },
        );

        let df = crate::unit::dotfile::read_dotfile(&dotfile_path).unwrap();
        assert_eq!(
            df.tags,
            vec!["family".to_string(), "vacation".to_string()],
            "the dotfile must carry the tag set the database now holds"
        );
        assert_eq!(
            df.slice_size.as_deref(),
            Some("500M"),
            "rewriting the tags must not drop a [policy] key"
        );
        let unit = queries::get_unit_by_name(&conn, "photos").unwrap().unwrap();
        assert_eq!(queries::get_tags_for_unit(&conn, unit.id).unwrap(), df.tags);
    }

    fn photos_unit(conn: &Connection, paths: &TapectlPaths, tmp: &tempfile::TempDir) {
        let src = tmp.path().join("photos");
        std::fs::create_dir_all(&src).unwrap();
        run_cmd(
            conn,
            paths,
            UnitCommands::Init {
                path: src.to_string_lossy().to_string(),
                tenant: "alice".into(),
                name: Some("photos".into()),
                tag: vec!["old".into()],
                archive_set: None,
            },
        );
    }

    fn tag_events(conn: &Connection) -> Vec<(String, String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT action, old_value, new_value FROM events
                 WHERE entity_type = 'unit' AND field = 'tags' ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// Item 357 (Q81): one event per applied change; a tag already there or
    /// already absent is no change.
    #[test]
    fn unit_tag_writes_one_event_per_applied_change() {
        let (conn, tmp, paths) = harness();
        photos_unit(&conn, &paths, &tmp);
        let before = tag_events(&conn).len();
        run_cmd(
            &conn,
            &paths,
            UnitCommands::Tag {
                name: "photos".into(),
                add: vec!["family".into(), "old".into()],
                remove: vec!["old".into(), "never-had".into()],
            },
        );
        let events = tag_events(&conn);
        let new: Vec<_> = events[before..].to_vec();
        assert_eq!(
            new,
            vec![
                (
                    "tag_added".to_string(),
                    "old".to_string(),
                    "family, old".to_string()
                ),
                (
                    "tag_removed".to_string(),
                    "family, old".to_string(),
                    "family".to_string()
                ),
            ]
        );
    }

    /// Item 357 (Q81): an empty tag and a tag with a comma are refused, and
    /// nothing before them in the same call is applied.
    #[test]
    fn unit_tag_refuses_an_empty_tag_and_a_comma_and_applies_nothing() {
        let (conn, tmp, paths) = harness();
        photos_unit(&conn, &paths, &tmp);
        for bad in ["", "a,b"] {
            let err = run(
                &conn,
                &paths,
                &Config::default(),
                &UnitCommands::Tag {
                    name: "photos".into(),
                    add: vec!["fine".into(), bad.into()],
                    remove: vec![],
                },
                Globals::default(),
            )
            .expect_err(bad)
            .to_string();
            assert!(err.contains("invalid tag"), "{bad:?}: {err}");
            let unit = queries::get_unit_by_name(&conn, "photos").unwrap().unwrap();
            assert_eq!(
                queries::get_tags_for_unit(&conn, unit.id).unwrap(),
                vec!["old".to_string()],
                "{bad:?}: nothing applied"
            );
            let created: i64 = conn
                .query_row("SELECT COUNT(*) FROM tags WHERE name = 'fine'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(created, 0, "{bad:?}: no tag row created");
        }
        // The dry run refuses what the real run refuses.
        let err = run(
            &conn,
            &paths,
            &Config::default(),
            &UnitCommands::Tag {
                name: "photos".into(),
                add: vec!["a,b".into()],
                remove: vec![],
            },
            Globals {
                dry_run: true,
                ..Globals::default()
            },
        );
        assert!(err.is_err());
    }

    /// Item 357 (Q81): the dry run lists the tags sorted, as the real run
    /// reports them.
    #[test]
    fn unit_tag_dry_run_preview_is_sorted() {
        let got =
            crate::unit::preview_tags(vec!["m".into()], &["z".to_string(), "a".to_string()], &[]);
        assert_eq!(got, vec!["a", "m", "z"]);
    }

    /// A dry run changes nothing -- neither the database nor the dotfile.
    #[test]
    fn unit_tag_dry_run_leaves_the_dotfile_alone() {
        let (conn, tmp, paths) = harness();
        let src = tmp.path().join("photos");
        std::fs::create_dir_all(&src).unwrap();
        run_cmd(
            &conn,
            &paths,
            UnitCommands::Init {
                path: src.to_string_lossy().to_string(),
                tenant: "alice".into(),
                name: Some("photos".into()),
                tag: vec!["old".into()],
                archive_set: None,
            },
        );
        let dotfile_path = src.join(".tapectl-unit.toml");
        let before = std::fs::read_to_string(&dotfile_path).unwrap();
        run(
            &conn,
            &paths,
            &Config::default(),
            &UnitCommands::Tag {
                name: "photos".into(),
                add: vec!["new".into()],
                remove: vec!["old".into()],
            },
            Globals {
                dry_run: true,
                ..Globals::default()
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&dotfile_path).unwrap(), before);
    }

    /// A unit whose dotfile is corrupt still gets its tags changed in the
    /// database -- the same warn-not-fail rule as `unit rename` (issue
    /// #110): the database is authoritative and has already committed.
    #[test]
    fn unit_tag_with_an_unreadable_dotfile_still_tags_in_the_database() {
        let (conn, tmp, paths) = harness();
        let src = tmp.path().join("photos");
        std::fs::create_dir_all(&src).unwrap();
        run_cmd(
            &conn,
            &paths,
            UnitCommands::Init {
                path: src.to_string_lossy().to_string(),
                tenant: "alice".into(),
                name: Some("photos".into()),
                tag: vec![],
                archive_set: None,
            },
        );
        std::fs::write(src.join(".tapectl-unit.toml"), "not [ valid toml = =").unwrap();
        run_cmd(
            &conn,
            &paths,
            UnitCommands::Tag {
                name: "photos".into(),
                add: vec!["family".into()],
                remove: vec![],
            },
        );
        let unit = queries::get_unit_by_name(&conn, "photos").unwrap().unwrap();
        assert_eq!(
            queries::get_tags_for_unit(&conn, unit.id).unwrap(),
            vec!["family".to_string()]
        );
    }
}

#[cfg(test)]
mod checksum_mode_tests {
    //! Issue #347: a new unit's `units.checksum_mode` comes from the resolved
    //! policy (dotfile `[policy]` > archive set > `[defaults]`), not a
    //! hardcoded `mtime_size`. Driven through `cli::unit::run`, so these
    //! prove the operator's own config reaches the command.
    use super::*;
    use tempfile::TempDir;

    fn harness() -> (Connection, TempDir, TapectlPaths) {
        let conn = crate::db::open_memory().unwrap();
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        (conn, tmp, paths)
    }

    fn stored_mode(conn: &Connection, name: &str) -> String {
        queries::get_unit_by_name(conn, name)
            .unwrap()
            .unwrap_or_else(|| panic!("unit {name} must exist"))
            .checksum_mode
    }

    fn init(
        conn: &Connection,
        paths: &TapectlPaths,
        config: &Config,
        dir: &std::path::Path,
        name: &str,
        archive_set: Option<&str>,
    ) {
        std::fs::create_dir_all(dir).unwrap();
        run(
            conn,
            paths,
            config,
            &UnitCommands::Init {
                path: dir.to_string_lossy().to_string(),
                tenant: "alice".into(),
                name: Some(name.into()),
                tag: vec![],
                archive_set: archive_set.map(str::to_string),
            },
            Globals::default(),
        )
        .unwrap();
    }

    #[test]
    fn unit_init_takes_checksum_mode_from_defaults() {
        let (conn, tmp, paths) = harness();
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        init(&conn, &paths, &config, &tmp.path().join("a"), "a", None);
        assert_eq!(stored_mode(&conn, "a"), "sha256");
    }

    #[test]
    fn unit_init_takes_checksum_mode_from_the_archive_set_over_defaults() {
        let (conn, tmp, paths) = harness();
        conn.execute(
            "INSERT INTO archive_sets (name, checksum_mode) VALUES ('cold', 'sha256_on_archive')",
            [],
        )
        .unwrap();
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        init(
            &conn,
            &paths,
            &config,
            &tmp.path().join("a"),
            "a",
            Some("cold"),
        );
        assert_eq!(stored_mode(&conn, "a"), "sha256_on_archive");
    }

    /// The control: nothing configured anywhere still means `mtime_size`.
    #[test]
    fn unit_init_with_nothing_configured_stays_mtime_size() {
        let (conn, tmp, paths) = harness();
        init(
            &conn,
            &paths,
            &Config::default(),
            &tmp.path().join("a"),
            "a",
            None,
        );
        assert_eq!(stored_mode(&conn, "a"), "mtime_size");
    }

    #[test]
    fn unit_init_bulk_takes_checksum_mode_from_defaults() {
        let (conn, _tmp, paths) = harness();
        // init-bulk derives each unit's name from its path, and a unit name
        // may not have a dot-led segment -- so not under TempDir's `.tmpXXX`.
        let tmp = tempfile::Builder::new().prefix("bulk").tempdir().unwrap();
        let parent = tmp.path().join("parent");
        for d in ["x", "y"] {
            std::fs::create_dir_all(parent.join(d)).unwrap();
        }
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        run(
            &conn,
            &paths,
            &config,
            &UnitCommands::InitBulk {
                path: parent.to_string_lossy().to_string(),
                tenant: "alice".into(),
                tag: vec![],
            },
            Globals::default(),
        )
        .unwrap();
        let units = queries::list_units(&conn, None, None).unwrap();
        assert_eq!(units.len(), 2);
        for u in units {
            assert_eq!(u.checksum_mode, "sha256", "unit {}", u.name);
        }
    }

    /// ADR-0012 item 365 (Q13, review 15 UX2-1): `unit init-bulk` exits 1
    /// when a folder was refused or errored, and 0 when every folder was
    /// registered or already is the unit at its path (a re-run).
    #[test]
    fn unit_init_bulk_exits_1_when_a_folder_is_refused() {
        let (conn, _tmp, paths) = harness();
        // Not under TempDir's dot-led `.tmpXXX`: a unit name may not have one.
        let tmp = tempfile::Builder::new().prefix("bulk").tempdir().unwrap();
        let parent = tmp.path().join("bulk");
        for d in ["one", "two"] {
            std::fs::create_dir_all(parent.join(d)).unwrap();
        }
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        let bulk = || UnitCommands::InitBulk {
            path: parent.to_string_lossy().to_string(),
            tenant: "alice".into(),
            tag: vec![],
        };
        let code = run(&conn, &paths, &config, &bulk(), Globals::default()).unwrap();
        assert_eq!(code, crate::error::EXIT_SUCCESS, "both registered");
        let code = run(&conn, &paths, &config, &bulk(), Globals::default()).unwrap();
        assert_eq!(
            code,
            crate::error::EXIT_SUCCESS,
            "a re-run: both are units already"
        );
        // A third folder that carries a dotfile the catalog never saw is
        // refused by name.
        std::fs::create_dir_all(parent.join("three")).unwrap();
        std::fs::write(parent.join("three/.tapectl-unit.toml"), "not toml [").unwrap();
        let code = run(&conn, &paths, &config, &bulk(), Globals::default()).unwrap();
        assert_eq!(code, crate::error::EXIT_WARNING, "a folder refused");
    }

    /// ADR-0012 item 365 (Q13, review 15 UX2-1): `unit discover` exits 1
    /// when a folder was refused or errored, and 0 on a clean scan; a
    /// skipped watch root alone stays advisory (exit 0).
    #[test]
    fn unit_discover_exits_1_when_a_folder_is_refused() {
        let (conn, tmp, paths) = harness();
        let roots = tmp.path().join("roots");
        std::fs::create_dir_all(&roots).unwrap();
        let mut config = Config::default();
        config.discovery.watch_roots = vec![roots.to_string_lossy().to_string()];
        let code = run(
            &conn,
            &paths,
            &config,
            &UnitCommands::Discover,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(code, crate::error::EXIT_SUCCESS, "a clean scan");
        config
            .discovery
            .watch_roots
            .push(tmp.path().join("unmounted").to_string_lossy().to_string());
        let code = run(
            &conn,
            &paths,
            &config,
            &UnitCommands::Discover,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(code, crate::error::EXIT_SUCCESS, "a root skipped alone");
        let bad = roots.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(".tapectl-unit.toml"), "not = [valid toml").unwrap();
        let code = run(
            &conn,
            &paths,
            &config,
            &UnitCommands::Discover,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(code, crate::error::EXIT_WARNING, "a folder refused");
    }

    /// Adoption by `unit discover`: a dotfile with no `[policy]
    /// checksum_mode` defers to the archive set, then `[defaults]`.
    #[test]
    fn unit_discover_adopts_with_the_resolved_checksum_mode() {
        let (conn, tmp, paths) = harness();
        let roots = tmp.path().join("roots");
        let dir = roots.join("found");
        std::fs::create_dir_all(&dir).unwrap();
        crate::unit::dotfile::write_dotfile(
            &dir.join(".tapectl-unit.toml"),
            &crate::unit::dotfile::UnitDotfile {
                uuid: uuid::Uuid::new_v4().to_string(),
                name: "found".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec![],
                tenant: "alice".into(),
                archive_set: None,
                checksum_mode: None,
                compression: None,
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec![],
            },
        )
        .unwrap();
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        config.discovery.watch_roots = vec![roots.to_string_lossy().to_string()];
        run(
            &conn,
            &paths,
            &config,
            &UnitCommands::Discover,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(stored_mode(&conn, "found"), "sha256");
    }

    /// A dotfile's own `[policy] checksum_mode` still wins at adoption.
    #[test]
    fn unit_discover_keeps_the_dotfiles_own_checksum_mode() {
        let (conn, tmp, paths) = harness();
        let roots = tmp.path().join("roots");
        let dir = roots.join("found");
        std::fs::create_dir_all(&dir).unwrap();
        crate::unit::dotfile::write_dotfile(
            &dir.join(".tapectl-unit.toml"),
            &crate::unit::dotfile::UnitDotfile {
                uuid: uuid::Uuid::new_v4().to_string(),
                name: "found".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec![],
                tenant: "alice".into(),
                archive_set: None,
                checksum_mode: Some("mtime_size".into()),
                compression: None,
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec![],
            },
        )
        .unwrap();
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        config.discovery.watch_roots = vec![roots.to_string_lossy().to_string()];
        run(
            &conn,
            &paths,
            &config,
            &UnitCommands::Discover,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(stored_mode(&conn, "found"), "mtime_size");
    }
}

#[cfg(test)]
mod mark_tape_only_consent_tests {
    //! Issue #348: `unit mark-tape-only` asks for ADR-0008 Tier-2 consent
    //! through `cli::consent::confirm`, whose non-interactive refusal says
    //! "re-run with --yes to proceed". That is true only if the global
    //! `--yes` reaches the handler, so these go through `cli::unit::run` —
    //! the dispatch `main` calls with the `Globals` it builds from `cli.yes` — not the handler directly.
    //! (`cfg(test)` makes stdin a non-terminal, so a refusal never prompts.)
    use super::*;
    use tempfile::TempDir;

    /// `photos`: 2 copies in 2 locations (`coverage::tests`' fixture),
    /// against a `[defaults] min_copies` of 3 — below policy, not dirty and
    /// not never-archived, so only the Tier-2 copy shortfall can stop it.
    /// The tape-only multiplier is 1, so the floors are the policy's own
    /// (ADR-0012 2026-10-12 item 43's multiplied floors are tested in
    /// `command_tests`' `tape_only_floors`).
    fn below_policy() -> (Connection, TempDir, TapectlPaths, Config) {
        let (conn, _unit, _vol) = crate::policy::coverage::tests::setup_unit_with_deposit("active");
        let tmp = TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("home"));
        let mut config = Config::default();
        config.defaults.min_copies = 3;
        config.compaction.tape_only_safety_multiplier = 1;
        (conn, tmp, paths, config)
    }

    fn mark(
        conn: &Connection,
        paths: &TapectlPaths,
        config: &Config,
        force: bool,
        assume_yes: bool,
    ) -> Result<()> {
        run(
            conn,
            paths,
            config,
            &UnitCommands::MarkTapeOnly {
                name: "photos".into(),
                force,
            },
            Globals {
                yes: assume_yes,
                ..Globals::default()
            },
        )
        .map(|_| ())
    }

    fn status(conn: &Connection) -> String {
        queries::get_unit_by_name(conn, "photos")
            .unwrap()
            .unwrap()
            .status
    }

    #[test]
    fn the_global_yes_confirms_a_below_policy_unit_in_advance() {
        let (conn, _tmp, paths, config) = below_policy();
        mark(&conn, &paths, &config, false, true)
            .expect("--yes is Tier-2 consent given in advance (ADR-0008)");
        assert_eq!(status(&conn), "tape_only");
    }

    /// The negative control: neither flag, no terminal — refused, with the
    /// facts and the flags that would confirm, and nothing changed.
    #[test]
    fn without_yes_or_force_a_non_interactive_run_refuses() {
        let (conn, _tmp, paths, config) = below_policy();
        let msg = mark(&conn, &paths, &config, false, false)
            .expect_err("no consent, no terminal: refuse")
            .to_string();
        assert!(msg.contains("insufficient copies: 2 < 3"), "{msg}");
        assert!(msg.contains("re-run with --yes to proceed"), "{msg}");
        assert!(
            msg.contains("`--force` or `--yes` confirms this in advance"),
            "the refusal names both flags that now reach the handler: {msg}"
        );
        assert_eq!(status(&conn), "active");
    }

    #[test]
    fn force_still_confirms_a_below_policy_unit_in_advance() {
        let (conn, _tmp, paths, config) = below_policy();
        mark(&conn, &paths, &config, true, false).expect("--force confirms, as before");
        assert_eq!(status(&conn), "tape_only");
    }
}

#[cfg(test)]
pub(crate) mod command_tests {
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
    use crate::cli::test_support::{as_main_reports_it, insert_file, json_keys};
    use crate::destructive::unit::thinnest_current_version;
    use crate::destructive::BEFORE_THE_COMMIT;
    use tempfile::TempDir;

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

    pub(crate) fn status_of_unit(conn: &Connection, name: &str) -> String {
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
                    let lines = crate::cli::remedy_commands::named_commands(&msg, &[]);
                    assert!(
                        lines
                            .iter()
                            .any(|l| l.starts_with("tapectl snapshot create"))
                            && lines.iter().any(|l| l.starts_with("tapectl stage create"))
                            && lines.iter().any(|l| l.starts_with("tapectl volume write")),
                        "{lines:?}"
                    );
                    for line in &lines {
                        crate::cli::remedy_commands::assert_parses(line);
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

    /// ADR-0012 item 331, "Read Tier 3 again": `unit mark-tape-only` reads
    /// its Tier 3 (a copy of a version in service on some tape) again inside
    /// the IMMEDIATE transaction that commits, as the retire family reads its
    /// floor (item 323). Between the prompt and the commit, another
    /// connection on the catalog file quarantines the volume the unit's copy
    /// is on, as a verify that found the medium bad would.
    mod mark_tape_only_tier3_read_again {
        use super::*;

        /// Between the prompt and the commit: the volume `label` quarantined
        /// on a second connection.
        fn quarantine_before_the_commit(db_file: &Path, label: &'static str) {
            let db_file = db_file.to_path_buf();
            BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    let changed = other
                        .execute(
                            "UPDATE volumes SET observed_condition = 'quarantined'
                             WHERE label = ?1",
                            params![label],
                        )
                        .unwrap();
                    assert_eq!(changed, 1, "the race ran");
                }));
            });
        }

        fn condition_of(conn: &Connection, label: &str) -> String {
            conn.query_row(
                "SELECT observed_condition FROM volumes WHERE label = ?1",
                params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        fn events(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap()
        }

        /// What the refusal at the commit says: the retire family's words
        /// (item 323), then Tier 3's own refusal as it reads now.
        fn assert_says_what_changed(msg: &str, unit: &str) {
            assert!(
                msg.starts_with(&format!(
                    "cannot mark unit \"{unit}\" tape-only: the catalog changed since the \
                     question was answered."
                )) && msg.contains("no longer counts")
                    && msg.contains("Nothing was changed")
                    && msg.contains("What the floor says now")
                    && msg.contains("has no copy on any tape")
                    && msg.contains("ADR-0008 Tier 3"),
                "{msg}"
            );
        }

        #[test]
        fn refused_when_the_last_copy_is_quarantined_before_the_commit_force_or_not() {
            for force in [false, true] {
                let h = written_unit("mto-331");
                let config = config_one_copy_meets(&h);
                let events_before = events(&h.conn);
                quarantine_before_the_commit(&h.paths.db_file, "MTO-0001");
                let run = unit_mark_tape_only(&h.conn, &config, "mto-331", force, false);
                BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
                let err = run.expect_err("no copy in service at the commit: Tier 3 refuses");
                assert_says_what_changed(&err.to_string(), "mto-331");
                assert_eq!(
                    condition_of(&h.conn, "MTO-0001"),
                    "quarantined",
                    "the race ran"
                );
                assert_eq!(
                    status_of_unit(&h.conn, "mto-331"),
                    "active",
                    "force={force}"
                );
                assert_eq!(events(&h.conn), events_before, "no audit row either");

                let (code, _, _) = super::as_main_reports_it(
                    &["tapectl", "--json", "unit", "mark-tape-only", "mto-331"],
                    err,
                );
                assert_eq!(code, crate::error::EXIT_ERROR);
                assert_eq!(code, 2);
            }
        }

        /// Under `--json` the refusal at the commit carries `{unit, status,
        /// consent, reason}`, the cartridge commands' shape with the unit in
        /// the cartridge's place, `status` the unit's as read before the
        /// prompt, and `main` exits 2 with it.
        #[test]
        fn the_refusal_at_the_commit_under_json_is_pinned() {
            let h = written_unit("mto-331j");
            let config = config_one_copy_meets(&h);
            let events_before = events(&h.conn);
            quarantine_before_the_commit(&h.paths.db_file, "MTO-0001");
            let run = unit_mark_tape_only(&h.conn, &config, "mto-331j", true, true);
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let err = run.expect_err("no copy in service at the commit: Tier 3 refuses");
            let reason = err.to_string();
            assert_says_what_changed(&reason, "mto-331j");

            let (code, payload, document) = super::as_main_reports_it(
                &[
                    "tapectl",
                    "--json",
                    "unit",
                    "mark-tape-only",
                    "mto-331j",
                    "--force",
                ],
                err,
            );
            assert_eq!(code, crate::error::EXIT_ERROR);
            assert_eq!(code, 2);
            let payload = payload.expect("the refusal carries a JSON payload");
            assert_eq!(
                super::json_keys(&payload),
                ["consent", "reason", "status", "unit"]
            );
            assert_eq!(payload["unit"], "mto-331j");
            assert_eq!(payload["status"], "active");
            assert_eq!(payload["consent"], "refused");
            assert_eq!(payload["reason"], reason.as_str());
            assert_eq!(
                super::json_keys(&document),
                ["consent", "error", "exit_code", "reason", "status", "unit"]
            );
            assert_eq!(document["exit_code"], 2);

            assert_eq!(status_of_unit(&h.conn, "mto-331j"), "active");
            assert_eq!(events(&h.conn), events_before);
        }

        /// The control: a change before the commit that leaves Tier 3
        /// holding (one of two copies quarantined) does not refuse, and the
        /// unit is marked as before.
        #[test]
        fn a_change_that_leaves_a_copy_in_service_commits_as_before() {
            use crate::volume::restore::fixture::{Home, Item, TENANT};
            let mut h = Home::new("64K", None, 2);
            h.unit(
                TENANT,
                "mto-331c",
                &[Item::file("f.txt", b"hello".to_vec())],
            );
            h.stage("mto-331c");
            h.volume("MTO-0001");
            h.write("MTO-0001");
            h.volume("MTO-0002");
            h.write("MTO-0002");
            let config = config_one_copy_meets(&h);
            for force in [false, true] {
                quarantine_before_the_commit(&h.paths.db_file, "MTO-0001");
                let run = unit_mark_tape_only(&h.conn, &config, "mto-331c", force, false);
                BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
                run.expect("MTO-0002's copy is still in service at the commit");
                assert_eq!(
                    condition_of(&h.conn, "MTO-0001"),
                    "quarantined",
                    "the race ran"
                );
                assert_eq!(status_of_unit(&h.conn, "mto-331c"), "tape_only");
                // Back for the next round.
                h.conn
                    .execute_batch(
                        "UPDATE volumes SET observed_condition = 'ok';
                         UPDATE units SET status = 'active' WHERE name = 'mto-331c';",
                    )
                    .unwrap();
            }
        }
    }

    pub(crate) mod every_write_restates_the_status_it_read {
        use super::*;
        use crate::cli::test_support::every_write_restates_the_status_it_read::{
            assert_the_row_changed, before_the_commit_on_another_connection, events_by_action,
            exit_code_of, take_the_hook,
        };
        use crate::cli::volume::retire::tests::floor_read_again::world;

        /// Another `unit mark-tape-only` of the same unit, between this
        /// one's prompt and its commit (the command takes no lock): Tier 3
        /// still holds, and the restated write refuses.
        #[test]
        fn unit_mark_tape_only_refuses_when_the_unit_changed_before_the_commit() {
            let (conn, db_file, _, _, _, _tmp) = world();
            before_the_commit_on_another_connection(&db_file, |other| {
                unit_mark_tape_only(other, &Config::default(), "unitA", true, false)
                    .expect("the other marking");
            });
            let run = unit_mark_tape_only(&conn, &Config::default(), "unitA", true, false);
            take_the_hook();
            let err = run.expect_err("unitA changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "mark unit \"unitA\" tape-only",
                "unit \"unitA\"",
                "active",
                "tape_only",
            );
            assert_eq!(
                events_by_action(&conn, "mark_tape_only"),
                1,
                "the other's row only"
            );
            assert_eq!(
                exit_code_of(
                    &[
                        "tapectl",
                        "--json",
                        "unit",
                        "mark-tape-only",
                        "unitA",
                        "--force"
                    ],
                    err
                ),
                2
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
                crate::cli::remedy_commands::assert_names_parsing_commands(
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
            let msg = crate::cli::unit::run(
                &h.conn,
                &h.paths,
                &config,
                &cmd,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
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
            crate::cli::remedy_commands::assert_names_parsing_commands(
                &msg,
                &[("<LABEL>", "L6-0001")],
                &[
                    "tapectl stage create mto-c1s",
                    "tapectl volume write L6-0001",
                ],
            );
        }
    }
}
