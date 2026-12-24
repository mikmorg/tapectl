use clap::Subcommand;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use tabled::Tabled;

use crate::cli::Globals;
use crate::db::events;
use crate::error::{Result, TapectlError};

/// The one mover lives in the library (ADR-0012 item 345); `volume move`,
/// `cartridge move` and their callers keep this path.
pub use crate::location::{move_cartridge, move_volume, MoveOutcome};

#[derive(Subcommand, Debug)]
pub enum LocationCommands {
    /// Add a storage location
    Add {
        /// Location name (e.g., "home-rack", "parents-house")
        name: String,
        /// Description; a warehouse's endpoint or prefix goes here
        ///
        /// For a warehouse this is where the endpoint or prefix goes (e.g.
        /// "s3://bucket/prefix") -- there is deliberately no separate URI
        /// column.
        #[arg(long, short)]
        description: Option<String>,
        /// Kind of location, shelf or warehouse
        ///
        /// ADR-0006. A `shelf` holds physical cartridges; a `warehouse` is
        /// cold cloud storage that can only receive recorded deposits
        /// (`volume deposit add`).
        #[arg(
            long,
            default_value = "shelf",
            value_parser = ["shelf", "warehouse"],
            hide_possible_values = true
        )]
        kind: String,
    },
    /// List locations
    List,
    /// Show location details
    Info {
        /// Location name
        name: String,
    },
    /// Rename a location
    Rename {
        /// Current name
        current: String,
        /// New name
        new: String,
    },
}

#[derive(Tabled, Serialize)]
struct LocationRow {
    #[tabled(rename = "Name")]
    name: String,
    /// ADR-0006 location kind: `shelf` or `warehouse`. Shown because the
    /// two are operationally nothing alike -- one you can drive to.
    #[tabled(rename = "Kind")]
    kind: String,
    /// ADR-0011: `cartridges.location_id` is the single mechanism for
    /// where a physical cartridge is, and until now the location side had
    /// no reader for it at all (issue #157) -- a shelf could hold a
    /// cartridge nothing here would ever mention. Counts every status
    /// (retired cartridges still occupy the shelf); `crate::location::move_together`
    /// already refuses a warehouse destination for a cartridge, so this
    /// is always 0 on a `warehouse`-kind location.
    #[tabled(rename = "Cartridges")]
    cartridges: i64,
    #[tabled(rename = "Volumes")]
    volumes: i64,
    #[tabled(rename = "Deposits")]
    deposits: i64,
    #[tabled(rename = "Description")]
    description: String,
}

/// `location list --json` shape. Every table column already has a JSON
/// counterpart here.
fn location_rows_to_json(rows: &[LocationRow]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap()
}

/// Every location with its cartridge/volume/deposit counts, split out from
/// the printing so it is assertable in tests without capturing stdout --
/// the same discipline `cartridge_rows` uses in `src/cli/cartridge.rs`.
fn location_rows(conn: &Connection) -> Result<Vec<LocationRow>> {
    // Issue #231 (finding 3): `cartridge mark-erased` never clears
    // `volumes.location_id` (nothing does -- see `crate::location::move_together`'s doc
    // comment), so an unfiltered count over a stale row makes a shelf that
    // physically holds nothing report a volume anyway. Routed through
    // `policy::coverage::in_service`, the sole owner of every
    // `volumes.status` predicate, rather than inlining a status list here.
    // Deliberately UNLIKE the cartridges count two lines below, which is
    // documented as counting every status on purpose.
    let sql = format!(
        "SELECT l.name, l.description,
                (SELECT COUNT(*) FROM volumes v WHERE v.location_id = l.id AND {}) as vol_count,
                l.kind,
                (SELECT COUNT(*) FROM volume_deposits d WHERE d.location_id = l.id),
                (SELECT COUNT(*) FROM cartridges c WHERE c.location_id = l.id)
         FROM locations l ORDER BY l.name",
        crate::policy::coverage::in_service("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(LocationRow {
                name: row.get(0)?,
                description: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                volumes: row.get(2)?,
                kind: row.get(3)?,
                deposits: row.get(4)?,
                cartridges: row.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every cartridge currently parked at a location, barcode order --
/// `location info`'s new Cartridges block (issue #157). Split out from the
/// printing for the same testability reason as [`location_rows`].
///
/// `current_vol` is a correlated subquery, not a join, on purpose: a
/// cartridge with nothing currently mounted on it (a blank spare, or one
/// whose last volume was unmounted) must still appear rather than vanish
/// the way an inner join would drop it. Mirrors `cartridge_rows`'s own
/// current-volume subquery in `src/cli/cartridge.rs` exactly, so the two
/// views of "what volume is on this cartridge" cannot drift apart.
///
/// Every cartridge status is included -- ADR-0011: a `retired_permanent`
/// cartridge is still physically on the shelf and still occupies space,
/// so a location audit that hid it would defeat its own purpose.
#[allow(clippy::type_complexity)]
fn cartridges_at(
    conn: &Connection,
    location_id: i64,
) -> Result<Vec<(String, String, Option<String>, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT c.barcode, c.status, c.serial_number,
                (SELECT v.label FROM cartridge_volumes cv
                 JOIN volumes v ON v.id = cv.volume_id
                 WHERE cv.cartridge_id = c.id AND cv.unmounted_at IS NULL
                 LIMIT 1) as current_vol
         FROM cartridges c
         WHERE c.location_id = ?1
         ORDER BY c.barcode",
    )?;
    let rows = stmt
        .query_map(params![location_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Run a location subcommand.
///
/// `dry_run` is the global `--dry-run` (issue #230). `main.rs` never handed
/// it to this dispatcher at all, so `location add`/`location rename`
/// accepted the flag clap advertises on every subcommand and wrote the row
/// anyway. `List`/`Info` are reads and have nothing to suppress.
/// ADR-0012 item 357 (Q82, U6): printed after every human-path rename; the
/// config file is not touched (item 155).
const COPIES_AT_REMINDER: &str =
    "  If config.toml's [defaults] copies_at names locations, change it there too.";

/// ADR-0012 item 357 (Q82, U4): `required_locations` splits on ',' and
/// `copies_at` on '=', so a name holding either could never be named there.
fn refuse_list_syntax(name: &str) -> Result<()> {
    if name.contains([',', '=']) {
        return Err(TapectlError::Other(format!(
            "location name \"{name}\" must not contain ',' or '=' \
             (they separate locations in required_locations and copies_at)"
        )));
    }
    Ok(())
}

pub fn run(conn: &Connection, command: &LocationCommands, globals: Globals) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    match command {
        LocationCommands::Add {
            name,
            description,
            kind,
        } => {
            // Issue #231 (finding 2): `locations.name` is a BINARY-collated
            // UNIQUE column (001_initial.sql) and nothing trimmed an
            // operator-typed name before this -- a quoted paste with a
            // trailing space would insert a row that looks identical in
            // every listing but never matches a later lookup by the same
            // typed name. `cartridge register`/`relabel` trim for the same
            // reason (src/cli/cartridge.rs).
            let name = name.trim();
            if name.is_empty() {
                return Err(TapectlError::Other(
                    "location name must not be blank".to_string(),
                ));
            }
            refuse_list_syntax(name)?;
            // Pre-check and refuse by name rather than surface the raw
            // `UNIQUE constraint failed: locations.name` -- same discipline
            // as `cartridge relabel` (src/cli/cartridge.rs). Done for both
            // the dry run and the real path, not only the dry run, so a
            // dropped `--dry-run` behaves identically.
            let taken: Option<i64> = conn
                .query_row(
                    "SELECT id FROM locations WHERE name = ?1",
                    params![name],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(TapectlError::Other(format!(
                    "location \"{name}\" already exists; choose a different name"
                )));
            }
            // The dry branch reports the name and kind it would have
            // inserted; there is no id to report, because an id is
            // precisely the thing only a real INSERT can decide. Printed
            // before any write so the real path below is unchanged.
            if dry_run {
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"name": name, "kind": kind, "dry_run": true}),
                    );
                } else {
                    println!(
                        "location \"{name}\" would be added (kind={kind}) \
                         (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }
            conn.execute(
                "INSERT INTO locations (name, description, kind) VALUES (?1, ?2, ?3)",
                params![name, description, kind],
            )?;
            let id = conn.last_insert_rowid();
            events::log_created(conn, "location", id, name, None)?;
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"id": id, "name": name, "kind": kind}),
                );
            } else {
                println!("location \"{name}\" added (id={id}, kind={kind})");
            }
        }
        LocationCommands::List => {
            let rows = location_rows(conn)?;
            if json_output {
                // `description` is included because the table shows it and,
                // since #72, it is where a warehouse's `s3://bucket/prefix`
                // lives -- there is deliberately no separate URI column.
                // Omitting it cost the JSON consumer the one field that says
                // where the bytes actually are.
                crate::render::print_json(&serde_json::json!(location_rows_to_json(&rows)));
            } else if rows.is_empty() {
                println!("no locations defined");
            } else {
                println!("{}", crate::render::table_of(&rows));
            }
        }
        LocationCommands::Info { name } => {
            // Issue #231 (finding 2): trim so a trailing/leading space typed
            // at the CLI still matches the trimmed name `add`/`rename` store.
            let name = name.trim();
            let (id, kind) = crate::location::find(conn, name)?;
            let (desc, created): (Option<String>, String) = conn.query_row(
                "SELECT description, created_at FROM locations WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            // Issue #157: the ADR-0011 half of this view that never got
            // built. A cartridge can sit here with nothing currently
            // mounted on it (a blank spare, or a `cartridge move` that
            // moved zero volumes because none were mounted), so this must
            // report cartridges independently of the Volumes block below
            // rather than only ever showing volumes and inferring the
            // cartridge from them.
            let cartridges = cartridges_at(conn, id)?;

            // Issue #231 (finding 3): same predicate as `location_rows`'s
            // Volumes count, so this view's own "Volumes: N" header and the
            // rows printed under it cannot disagree with each other, and a
            // stale (erased) `location_id` cannot inflate either.
            let volumes_sql = format!(
                "SELECT label, status FROM volumes WHERE location_id = ?1 AND {} \
                 ORDER BY label",
                crate::policy::coverage::in_service("volumes")
            );
            let mut stmt = conn.prepare(&volumes_sql)?;
            let volumes: Vec<(String, String)> = stmt
                .query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut dep_stmt = conn.prepare(
                "SELECT v.label, d.deposited_at, d.receipt, d.storage_class
                 FROM volume_deposits d JOIN volumes v ON v.id = d.volume_id
                 WHERE d.location_id = ?1 ORDER BY v.label",
            )?;
            #[allow(clippy::type_complexity)]
            let deposits: Vec<(String, String, Option<String>, Option<String>)> = dep_stmt
                .query_map(params![id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            if json_output {
                crate::render::print_json(&crate::render::timed(
                    serde_json::json!({"name": name, "kind": kind, "description": desc,
                                       "cartridges": cartridges.iter().map(|(barcode, status, serial, vol)|
                                           serde_json::json!({"barcode": barcode, "status": status,
                                                              "serial_number": serial,
                                                              "volume": vol}))
                                           .collect::<Vec<_>>(),
                                       "volumes": volumes,
                                       "deposits": deposits.iter().map(|(label, at, receipt, class)|
                                           serde_json::json!({"volume": label, "deposited_at": at,
                                                              "receipt": receipt,
                                                              "storage_class": class}))
                                           .collect::<Vec<_>>()}),
                ));
            } else {
                println!("Location: {name}");
                println!("  Kind:        {kind}");
                if let Some(d) = &desc {
                    println!("  Description: {d}");
                }
                println!("  Created:     {}", crate::render::table_time(&created));
                // ADR-0012: barcode is the label an operator reads off the
                // shelf; the chip serial (the cartridge's actual identity)
                // stays available in --json above rather than cluttering
                // this line.
                println!("  Cartridges:  {}", cartridges.len());
                for (barcode, status, _serial, vol) in &cartridges {
                    println!(
                        "    {barcode} [{status}] volume={}",
                        vol.as_deref().unwrap_or("(none)")
                    );
                }
                println!("  Volumes:     {}", volumes.len());
                for (label, status) in &volumes {
                    println!("    {label} [{status}]");
                }
                if !deposits.is_empty() {
                    println!("  Deposits:    {}", deposits.len());
                    for (label, at, receipt, class) in &deposits {
                        println!(
                            "    {label} deposited {at}{}{}",
                            receipt
                                .as_deref()
                                .map(|r| format!(" receipt={r}"))
                                .unwrap_or_default(),
                            class
                                .as_deref()
                                .map(|c| format!(" class={c}"))
                                .unwrap_or_default()
                        );
                    }
                }
            }
        }
        LocationCommands::Rename { current, new } => {
            // Issue #231 (finding 2): trim both sides, the same discipline
            // as `add` -- an untrimmed `current` would never match a name
            // `add` stored trimmed, and an untrimmed `new` would write the
            // one remaining unpinned trailing space right back in.
            let current = current.trim();
            let new = new.trim();
            if new.is_empty() {
                return Err(TapectlError::Other(
                    "location name must not be blank".to_string(),
                ));
            }
            refuse_list_syntax(new)?;
            let (id, _) = crate::location::find(conn, current)?;
            // Pre-check the destination and refuse by name rather than
            // surface the raw UNIQUE constraint failure -- same discipline
            // as `add` and `cartridge relabel`. Guard against `new == current`
            // (the row's own name), which must remain a harmless no-op rename
            // rather than "already exists".
            let taken: Option<i64> = conn
                .query_row(
                    "SELECT id FROM locations WHERE name = ?1",
                    params![new],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some_and(|other_id| other_id != id) {
                return Err(TapectlError::Other(format!(
                    "location \"{new}\" already exists; choose a different name"
                )));
            }
            // After the lookups, before the UPDATE: a dry run must still
            // refuse a location that does not exist or a destination that
            // is taken, or the operator drops the flag expecting the rename
            // to work.
            if dry_run {
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"old": current, "new": new, "dry_run": true}),
                    );
                } else {
                    println!(
                        "location \"{current}\" would be renamed to \"{new}\" \
                         (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }
            // Issue #363: archive sets name their required locations (#348),
            // so the rename carries through to them in the same transaction —
            // left alone, every unit in such a set was short of a location
            // that no longer existed, and `audit`, `mark-tape-only` and
            // `mark-reclaimable` all blocked on it.
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE locations SET name = ?1 WHERE id = ?2",
                params![new, id],
            )?;
            events::log_field_change(
                &tx,
                "location",
                id,
                new,
                "renamed",
                "name",
                Some(current),
                new,
                None,
            )?;
            let sets = rename_in_archive_sets(&tx, current, new)?;
            // #493 (ADR-0012 item 155): the per-location copy targets name
            // locations too, in the archive sets' `copies_at` and in every
            // unit's frozen dotfile map, so they follow in the same
            // transaction; left alone, each would name a location that no
            // longer exists and make its units' policy unresolvable.
            let targets = rename_in_copies_at(&tx, current, new)?;
            tx.commit()?;
            // The dotfiles after the commit, through the dotfile writer `unit
            // rename` uses: the catalog is authoritative, and a file that
            // cannot be rewritten is named, not a reason to undo the rename
            // (issue #110's rule).
            let dotfiles = rename_in_dotfiles(conn, current, new)?;
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "old": current, "new": new, "archive_sets": sets,
                    "copies_at_archive_sets": targets.archive_sets,
                    "copies_at_units": targets.units,
                    "dotfiles_rewritten": dotfiles.rewritten,
                    "dotfiles_failed": dotfiles.failed.iter()
                        .map(|(path, why)| serde_json::json!({"path": path, "error": why}))
                        .collect::<Vec<_>>(),
                }));
            } else {
                println!("location \"{current}\" renamed to \"{new}\"");
                println!("{COPIES_AT_REMINDER}");
                if !sets.is_empty() {
                    println!(
                        "  {} {} now require \"{new}\". If config.toml's \
                         [[archive_sets]] name \"{current}\", change it there too, or \
                         `archive-set sync` will refuse the old name.",
                        if sets.len() == 1 {
                            "archive set"
                        } else {
                            "archive sets"
                        },
                        sets.join(", ")
                    );
                }
                if !targets.archive_sets.is_empty() {
                    println!(
                        "  {} {} now name \"{new}\" in copies_at. If \
                         config.toml's [[archive_sets]] copies_at name \"{current}\", change \
                         it there too, or `archive-set sync` will refuse the old name.",
                        if targets.archive_sets.len() == 1 {
                            "archive set"
                        } else {
                            "archive sets"
                        },
                        targets.archive_sets.join(", ")
                    );
                }
                if !targets.units.is_empty() {
                    println!(
                        "  {} whose frozen copy targets named \"{current}\" now name \
                         \"{new}\".",
                        crate::render::plural(targets.units.len() as i64, "unit", "units")
                    );
                }
                if !dotfiles.rewritten.is_empty() {
                    println!(
                        "  {} rewritten to name \"{new}\" in [policy.copies_at].",
                        crate::render::plural(
                            dotfiles.rewritten.len() as i64,
                            "unit dotfile",
                            "unit dotfiles"
                        )
                    );
                }
            }
            if !dotfiles.failed.is_empty() && !json_output {
                for (path, why) in &dotfiles.failed {
                    eprintln!(
                        "warning: {path} {why}; if its [policy.copies_at] names \"{current}\", \
                         rename it to \"{new}\" by hand, or the unit's policy cannot be resolved"
                    );
                }
            }
        }
    }
    Ok(())
}

/// Replace `old` with `new` in every archive set's `required_locations`
/// (a JSON array of names), logging each change; returns the sets changed,
/// by name. A value that does not parse is left exactly as it is —
/// `policy::resolve` already refuses it by name, and guessing at its shape
/// here could only make it worse.
fn rename_in_archive_sets(conn: &Connection, old: &str, new: &str) -> Result<Vec<String>> {
    let rows: Vec<(i64, String, String)> = conn
        .prepare(
            "SELECT id, name, required_locations FROM archive_sets
             WHERE required_locations IS NOT NULL ORDER BY name",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = Vec::new();
    for (id, set, value) in rows {
        let Ok(names) = serde_json::from_str::<Vec<String>>(&value) else {
            continue;
        };
        if !names.iter().any(|n| n == old) {
            continue;
        }
        let renamed: Vec<String> = names
            .into_iter()
            .map(|n| if n == old { new.to_string() } else { n })
            .collect();
        let renamed = serde_json::to_string(&renamed).expect("a list of strings serialises");
        conn.execute(
            "UPDATE archive_sets SET required_locations = ?1 WHERE id = ?2",
            params![renamed, id],
        )?;
        events::log_field_change(
            conn,
            "archive_set",
            id,
            &set,
            "edited",
            "required_locations",
            Some(&value),
            &renamed,
            None,
        )?;
        changed.push(set);
    }
    Ok(changed)
}

/// What [`rename_in_copies_at`] changed, by name.
#[derive(Debug, Default)]
struct CopiesAtRenamed {
    /// The archive sets whose `copies_at` named the location.
    archive_sets: Vec<String>,
    /// The units whose frozen dotfile map (`units.copies_at_frozen`) named it.
    units: Vec<String>,
}

/// `map` with the key `old` renamed `new` (its count kept; a stale entry
/// already under `new` is replaced by it), as the JSON text every writer
/// stores, or `None` when the text does not parse or does not name `old`.
/// A value that does not parse is left exactly as it is: `policy::resolve`
/// already refuses it by name.
fn renamed_copies_at(text: &str, old: &str, new: &str) -> Option<String> {
    let mut map = serde_json::from_str::<std::collections::BTreeMap<String, i64>>(text).ok()?;
    let count = map.remove(old)?;
    map.insert(new.to_string(), count);
    Some(serde_json::to_string(&map).expect("a map of names to counts serialises"))
}

/// Rename location `old` to `new` in every archive set's `copies_at` and
/// every unit's `copies_at_frozen` (#493, ADR-0012 item 155), logging each
/// change; returns what changed, by name.
fn rename_in_copies_at(conn: &Connection, old: &str, new: &str) -> Result<CopiesAtRenamed> {
    let mut out = CopiesAtRenamed::default();
    if old == new {
        return Ok(out);
    }
    let sets: Vec<(i64, String, String)> = conn
        .prepare(
            "SELECT id, name, copies_at FROM archive_sets
             WHERE copies_at IS NOT NULL ORDER BY name",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, set, value) in sets {
        let Some(renamed) = renamed_copies_at(&value, old, new) else {
            continue;
        };
        conn.execute(
            "UPDATE archive_sets SET copies_at = ?1 WHERE id = ?2",
            params![renamed, id],
        )?;
        events::log_field_change(
            conn,
            "archive_set",
            id,
            &set,
            "edited",
            "copies_at",
            Some(&value),
            &renamed,
            None,
        )?;
        out.archive_sets.push(set);
    }
    let units: Vec<(i64, String, i64, String)> = conn
        .prepare(
            "SELECT id, name, tenant_id, copies_at_frozen FROM units
             WHERE copies_at_frozen IS NOT NULL ORDER BY name",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, unit, tenant_id, value) in units {
        let Some(renamed) = renamed_copies_at(&value, old, new) else {
            continue;
        };
        conn.execute(
            "UPDATE units SET copies_at_frozen = ?1 WHERE id = ?2",
            params![renamed, id],
        )?;
        events::log_field_change(
            conn,
            "unit",
            id,
            &unit,
            "location_renamed",
            "copies_at_frozen",
            Some(&value),
            &renamed,
            Some(tenant_id),
        )?;
        out.units.push(unit);
    }
    Ok(out)
}

/// What [`rename_in_dotfiles`] did: the dotfiles rewritten, and each one it
/// could not rewrite with the reason, by path.
#[derive(Debug, Default)]
struct DotfilesRenamed {
    rewritten: Vec<String>,
    failed: Vec<(String, String)>,
}

/// Rename location `old` to `new` in the `[policy.copies_at]` of every
/// present unit dotfile (#493, ADR-0012 item 155), each through
/// `unit::rename_location_in_dotfile`. Runs after the catalog's commit.
fn rename_in_dotfiles(conn: &Connection, old: &str, new: &str) -> Result<DotfilesRenamed> {
    let mut out = DotfilesRenamed::default();
    if old == new {
        return Ok(out);
    }
    let paths: Vec<String> = conn
        .prepare("SELECT current_path FROM units WHERE current_path IS NOT NULL ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for path in paths {
        let dotfile = std::path::Path::new(&path)
            .join(crate::unit::dotfile::UNIT_DOTFILE)
            .display()
            .to_string();
        match crate::unit::rename_location_in_dotfile(&path, old, new) {
            crate::unit::DotfileLocationRename::Unchanged => {}
            crate::unit::DotfileLocationRename::Rewritten => out.rewritten.push(dotfile),
            crate::unit::DotfileLocationRename::Failed(why) => out.failed.push((dotfile, why)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `location list --json` shape (issue: C2 row-listing drift).
    /// `cartridges` is additive since issue #157 (ADR-0011's location-side
    /// reader), following the C2b discipline: raw count, same key on the
    /// table and in `--json`.
    #[test]
    fn pin_location_rows_json_shape() {
        let rows = vec![
            LocationRow {
                name: "home".to_string(),
                kind: "shelf".to_string(),
                cartridges: 2,
                volumes: 3,
                deposits: 0,
                description: "offsite".to_string(),
            },
            LocationRow {
                name: "glacier".to_string(),
                kind: "warehouse".to_string(),
                cartridges: 0,
                volumes: 0,
                deposits: 5,
                description: String::new(),
            },
        ];
        let value = location_rows_to_json(&rows);
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"cartridges":2,"deposits":0,"description":"offsite","kind":"shelf","name":"home","volumes":3},{"cartridges":0,"deposits":5,"description":"","kind":"warehouse","name":"glacier","volumes":0}]"#
        );
    }

    /// Issue #363: archive sets name their required locations (#348), so a
    /// rename that left `archive_sets.required_locations` alone silently
    /// made every unit in those sets short of a location that no longer
    /// existed — blocking `audit`, `mark-tape-only` and `mark-reclaimable`.
    /// The rename rewrites the names; other names and sets are untouched.
    #[test]
    fn rename_rewrites_the_archive_sets_that_name_the_location() {
        let conn = setup();
        conn.execute(
            r#"INSERT INTO archive_sets (name, required_locations) VALUES
               ('twosite', '["home","glacier"]'),
               ('elsewhere', '["glacier"]'),
               ('none', NULL)"#,
            [],
        )
        .unwrap();
        run(
            &conn,
            &LocationCommands::Rename {
                current: "home".into(),
                new: "house".into(),
            },
            Globals::default(),
        )
        .unwrap();
        let req = |name: &str| -> Option<String> {
            conn.query_row(
                "SELECT required_locations FROM archive_sets WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .unwrap()
        };
        let twosite: Vec<String> = serde_json::from_str(&req("twosite").unwrap()).unwrap();
        assert_eq!(twosite, ["house", "glacier"]);
        assert_eq!(req("elsewhere").as_deref(), Some(r#"["glacier"]"#));
        assert_eq!(req("none"), None);
        // The renamed set resolves to a policy naming a registered location.
        let missing: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM locations WHERE name IN ('house','glacier')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(missing, 2);
    }

    /// #493 (ADR-0012 item 155): `location rename` rewrites every place a
    /// per-location copy target names the location: the archive sets'
    /// `copies_at` and the units' frozen dotfile maps in the rename's own
    /// transaction (each change logged), and every present dotfile's
    /// `[policy.copies_at]` after it, through the dotfile writer, keeping
    /// every other key. Maps that do not name it, an unparseable stored map
    /// and a unit with no dotfile are left exactly as they are; a dotfile
    /// that names it but cannot be parsed is left too, and named.
    #[test]
    fn rename_rewrites_copies_at_in_archive_sets_frozen_units_and_dotfiles() {
        let conn = setup();
        conn.execute_batch(
            r#"INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active');
               INSERT INTO archive_sets (name, copies_at) VALUES
                   ('media', '{"glacier":1,"home":2}'),
                   ('other', '{"glacier":1}'),
                   ('corrupt', '[home');"#,
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let unit_dir = |name: &str, dotfile: Option<&str>| -> String {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(text) = dotfile {
                std::fs::write(dir.join(".tapectl-unit.toml"), text).unwrap();
            }
            dir.to_str().unwrap().to_string()
        };
        let head = |name: &str| {
            format!(
                "[unit]\nuuid = \"u-{name}\"\nname = \"{name}\"\n\
                 created = \"2026-10-24T00:00:00Z\"\ntenant = \"alice\"\n\n"
            )
        };
        let one = unit_dir(
            "one",
            Some(&format!(
                "{}[policy]\nslice_size = \"2G\"\n\n[policy.copies_at]\nglacier = 1\nhome = 1\n",
                head("one")
            )),
        );
        let two_text = format!("{}[policy.copies_at]\nglacier = 2\n", head("two"));
        let two = unit_dir("two", Some(&two_text));
        let broken_text = "[policy.copies_at\nhome = 1\n";
        let broken = unit_dir("broken", Some(broken_text));
        let bare = unit_dir("bare", None);
        for (name, path, frozen) in [
            ("one", Some(one.as_str()), Some(r#"{"glacier":1,"home":1}"#)),
            ("two", Some(two.as_str()), Some(r#"{"glacier":2}"#)),
            ("broken", Some(broken.as_str()), None),
            ("bare", Some(bare.as_str()), None),
            ("gone", None, Some(r#"{"home":3}"#)),
        ] {
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, status, copies_at_frozen)
                 VALUES (?1, ?2, (SELECT id FROM tenants WHERE name = 'alice'), ?3, 'active', ?4)",
                params![format!("u-{name}"), name, path, frozen],
            )
            .unwrap();
        }

        run(
            &conn,
            &LocationCommands::Rename {
                current: "home".into(),
                new: "house".into(),
            },
            Globals::default(),
        )
        .unwrap();

        let set = |name: &str| -> Option<String> {
            conn.query_row(
                "SELECT copies_at FROM archive_sets WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(set("media").as_deref(), Some(r#"{"glacier":1,"house":2}"#));
        assert_eq!(set("other").as_deref(), Some(r#"{"glacier":1}"#));
        assert_eq!(set("corrupt").as_deref(), Some("[home"), "left as it was");
        let frozen = |name: &str| -> Option<String> {
            conn.query_row(
                "SELECT copies_at_frozen FROM units WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(frozen("one").as_deref(), Some(r#"{"glacier":1,"house":1}"#));
        assert_eq!(frozen("two").as_deref(), Some(r#"{"glacier":2}"#));
        assert_eq!(
            frozen("gone").as_deref(),
            Some(r#"{"house":3}"#),
            "no source needed"
        );

        let one_after =
            std::fs::read_to_string(std::path::Path::new(&one).join(".tapectl-unit.toml")).unwrap();
        assert!(
            one_after.contains("[policy.copies_at]\nglacier = 1\nhouse = 1\n"),
            "{one_after}"
        );
        assert!(
            one_after.contains("slice_size = \"2G\""),
            "other keys kept: {one_after}"
        );
        assert!(!one_after.contains("home"), "{one_after}");
        let read = |dir: &str| {
            std::fs::read_to_string(std::path::Path::new(dir).join(".tapectl-unit.toml")).unwrap()
        };
        assert_eq!(
            read(&two),
            two_text,
            "a dotfile that does not name it is not rewritten"
        );
        assert_eq!(
            read(&broken),
            broken_text,
            "a broken dotfile is left as it is"
        );
        match crate::unit::rename_location_in_dotfile(&broken, "home", "house") {
            crate::unit::DotfileLocationRename::Failed(why) => {
                assert!(why.contains("could not be parsed"), "{why}")
            }
            other => panic!("a broken dotfile naming the location is named: {other:?}"),
        }

        let events: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT entity_type, field, entity_label FROM events
                 WHERE field IN ('copies_at', 'copies_at_frozen') ORDER BY entity_label",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            events,
            [
                (
                    "unit".to_string(),
                    "copies_at_frozen".to_string(),
                    "gone".to_string()
                ),
                (
                    "archive_set".to_string(),
                    "copies_at".to_string(),
                    "media".to_string()
                ),
                (
                    "unit".to_string(),
                    "copies_at_frozen".to_string(),
                    "one".to_string()
                ),
            ]
        );

        // The renamed unit resolves: every name it now carries is registered.
        let unit = crate::db::queries::get_unit_by_name(&conn, "one")
            .unwrap()
            .unwrap();
        let resolved =
            crate::policy::resolve(&conn, &crate::config::Config::default(), &unit).unwrap();
        assert_eq!(
            resolved.copies_at,
            [("glacier".to_string(), 1), ("house".to_string(), 1)]
                .into_iter()
                .collect()
        );
    }

    /// Seed one shelf location, one warehouse location, and a sealed volume.
    /// Review 15 #39 (X4-6): every command that looks a location up by name
    /// refuses an unknown one with the known locations listed, through one
    /// helper (`location::find`): `location info` and `location rename` said
    /// a bare "not found". A catalog error stays the catalog's (T8).
    #[test]
    fn an_unknown_location_lists_the_known_ones_wherever_it_is_named() {
        let conn = setup();
        for cmd in [
            LocationCommands::Info {
                name: " hme ".into(),
            },
            LocationCommands::Rename {
                current: "hme".into(),
                new: "house".into(),
            },
        ] {
            let err = run(&conn, &cmd, Globals::default())
                .unwrap_err()
                .to_string();
            assert_eq!(
                err, "location \"hme\" not found (known locations: glacier, home)",
                "{cmd:?}"
            );
        }
        // Positive control: a known name is found, kind and all.
        let (_, kind) = crate::location::find(&conn, " glacier ").unwrap();
        assert_eq!(kind, "warehouse");

        conn.execute_batch("ALTER TABLE locations RENAME TO locations_gone")
            .unwrap();
        let err = run(
            &conn,
            &LocationCommands::Info {
                name: "home".into(),
            },
            Globals::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, crate::error::TapectlError::Database(_)),
            "{err:?}"
        );
    }

    fn setup() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        conn
    }

    /// Issue #100: `volumes.location_id` answers "where do I go to fetch this
    /// cartridge", and the answer can never be an S3 bucket. Moving a tape
    /// into a warehouse is an incoherent record, not merely an odd one.
    #[test]
    fn move_refuses_a_warehouse_destination() {
        let conn = setup();
        let err = move_volume(&conn, "L6-0001", "glacier", false)
            .expect_err("a cartridge cannot be moved into cold cloud storage");
        let msg = err.to_string();
        assert!(
            msg.contains("volume deposit add"),
            "the refusal must name the thing the operator probably meant; got: {msg}"
        );

        // And nothing was recorded — neither the location nor a movement.
        let loc: Option<i64> = conn
            .query_row(
                "SELECT location_id FROM volumes WHERE label = 'L6-0001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(loc, None, "a refused move must not update location_id");
        let movements: i64 = conn
            .query_row("SELECT COUNT(*) FROM volume_movements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(movements, 0, "a refused move must not log a movement");
    }

    /// The other direction, so the refusal cannot be "reject everything":
    /// a shelf destination still works exactly as before.
    #[test]
    fn move_to_a_shelf_still_succeeds_and_records_the_movement() {
        let conn = setup();
        move_volume(&conn, "L6-0001", "home", false).expect("a shelf is a valid destination");

        let loc_name: String = conn
            .query_row(
                "SELECT l.name FROM volumes v JOIN locations l ON l.id = v.location_id
                 WHERE v.label = 'L6-0001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(loc_name, "home");
        let movements: i64 = conn
            .query_row("SELECT COUNT(*) FROM volume_movements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(movements, 1);
    }

    // ---- ADR-0011: a cartridge's place is a location ----

    /// Seed `setup()` plus a cartridge holding `L6-0001` and a second volume
    /// `L6-0002` on the SAME cartridge — the multi-volume shape that makes
    /// "the cartridge is the thing that moves" visible.
    fn setup_bound() -> Connection {
        let conn = setup();
        crate::db::allow_two_open_mounts(&conn);
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L6-0002', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES ('A001L6', 'LTO-6', 2500000000000, 'in_use')",
            [],
        )
        .unwrap();
        let cart_id = conn.last_insert_rowid();
        for label in ["L6-0001", "L6-0002"] {
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id)
                 SELECT ?1, id FROM volumes WHERE label = ?2",
                params![cart_id, label],
            )
            .unwrap();
        }
        conn
    }

    fn location_of(conn: &Connection, table: &str, key_col: &str, key: &str) -> Option<String> {
        conn.query_row(
            &format!(
                "SELECT l.name FROM {table} t JOIN locations l ON l.id = t.location_id
                 WHERE t.{key_col} = ?1"
            ),
            params![key],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
    }

    /// ADR-0011's whole point: the cartridge's place and its volumes' places
    /// cannot disagree, because one writer sets both.
    #[test]
    fn cartridge_move_moves_the_cartridge_and_every_volume_on_it() {
        let conn = setup_bound();
        let outcome = move_cartridge(&conn, "A001L6", "home", false).unwrap();

        assert_eq!(outcome.cartridge.as_deref(), Some("A001L6"));
        assert_eq!(outcome.volumes, vec!["L6-0001", "L6-0002"]);
        assert_eq!(
            location_of(&conn, "cartridges", "barcode", "A001L6").as_deref(),
            Some("home")
        );
        for label in ["L6-0001", "L6-0002"] {
            assert_eq!(
                location_of(&conn, "volumes", "label", label).as_deref(),
                Some("home"),
                "volume {label} must move with the plastic it is written on"
            );
        }
        // Movement history does not depend on which noun the operator typed.
        let movements: i64 = conn
            .query_row("SELECT COUNT(*) FROM volume_movements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(movements, 2);
    }

    /// T8 (review round 1, ADR-0012 item 347 Q14): a catalog error in the
    /// cartridge or location lookup is that error, never "not found" (busy
    /// rule 4: a busy catalog must reach the operator as busy). Positive
    /// control: an unknown cartridge and an unknown location are still not
    /// found.
    #[test]
    fn t8_a_lookup_error_is_not_read_as_not_found() {
        let conn = setup_bound();
        let err = move_cartridge(&conn, "NO-SUCH", "home", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cartridge \"NO-SUCH\" not found"), "{err}");
        let err = move_cartridge(&conn, "A001L6", "nowhere", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("location \"nowhere\" not found"), "{err}");

        conn.execute_batch("ALTER TABLE locations RENAME TO locations_gone")
            .unwrap();
        let err = move_cartridge(&conn, "A001L6", "home", false).unwrap_err();
        assert!(
            matches!(err, crate::error::TapectlError::Database(_)),
            "{err:?}"
        );

        let conn = setup_bound();
        conn.execute_batch("ALTER TABLE cartridges RENAME TO cartridges_gone")
            .unwrap();
        let err = move_cartridge(&conn, "A001L6", "home", false).unwrap_err();
        assert!(
            matches!(err, crate::error::TapectlError::Database(_)),
            "{err:?}"
        );
    }

    /// An UNMOUNTED (displaced) volume is not on the cartridge any more, so
    /// it must not be dragged around by it. `cartridge_volumes.unmounted_at`
    /// is the discriminator every other path in this codebase uses.
    #[test]
    fn an_unmounted_volume_does_not_move_with_the_cartridge() {
        let conn = setup_bound();
        conn.execute(
            "UPDATE cartridge_volumes SET unmounted_at = datetime('now')
             WHERE volume_id = (SELECT id FROM volumes WHERE label = 'L6-0002')",
            [],
        )
        .unwrap();

        let outcome = move_cartridge(&conn, "A001L6", "home", false).unwrap();
        assert_eq!(outcome.volumes, vec!["L6-0001"]);
        assert_eq!(
            location_of(&conn, "volumes", "label", "L6-0002"),
            None,
            "a displaced volume's bytes are gone from this cartridge; it does not travel with it"
        );
    }

    /// ADR-0012's consequences bullet: "Move events carry location *names*
    /// on both sides, never an id on one and a name on the other." Move a
    /// cartridge that is ALREADY located (into "home" first) and then again
    /// (into "bank"), and check the second move's event: the old side must
    /// be the FIRST location's name, not its id.
    #[test]
    fn moving_an_already_located_cartridge_logs_the_previous_locations_name_not_its_id() {
        let conn = setup_bound();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('bank', 'shelf')",
            [],
        )
        .unwrap();

        move_cartridge(&conn, "A001L6", "home", false).unwrap();
        move_cartridge(&conn, "A001L6", "bank", false).unwrap();

        let old_value: Option<String> = conn
            .query_row(
                "SELECT old_value FROM events
                 WHERE entity_type = 'cartridge' AND action = 'moved'
                 ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            old_value.as_deref(),
            Some("home"),
            "the event's old value must be the previous location's NAME, not its id (ADR-0012)"
        );
    }

    /// A cartridge with no prior location (`location_id IS NULL`) must log
    /// `None` on the old side of its first move — never the id (there isn't
    /// one) and never some other stand-in.
    #[test]
    fn moving_an_unlocated_cartridge_logs_none_on_the_old_side() {
        let conn = setup_bound();
        move_cartridge(&conn, "A001L6", "home", false).unwrap();

        let old_value: Option<String> = conn
            .query_row(
                "SELECT old_value FROM events
                 WHERE entity_type = 'cartridge' AND action = 'moved'
                 ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            old_value, None,
            "a previously unlocated cartridge's first move must log None on the old side"
        );
    }

    /// ADR-0012's consequences bullet, proven for `volume move` too (not
    /// just `cartridge move`): both entity kinds go through `move_together`,
    /// but the fix could still have been wired at only one call site.
    #[test]
    fn volume_move_also_logs_the_previous_locations_name_not_its_id() {
        let conn = setup_bound();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('bank', 'shelf')",
            [],
        )
        .unwrap();

        move_volume(&conn, "L6-0001", "home", false).unwrap();
        move_volume(&conn, "L6-0001", "bank", false).unwrap();

        let (old_value, new_value): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT old_value, new_value FROM events
                 WHERE entity_type = 'volume' AND action = 'moved' AND entity_label = 'L6-0001'
                 ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            old_value.as_deref(),
            Some("home"),
            "a volume move's event must carry the previous location's NAME, not its id"
        );
        assert_eq!(new_value.as_deref(), Some("bank"));
    }

    /// The other direction (ADR-0011: "`volume move` keeps its name and
    /// meaning, and now also moves the cartridge the volume is bound to").
    #[test]
    fn volume_move_drags_the_cartridge_and_its_sibling_volume_along() {
        let conn = setup_bound();
        let outcome = move_volume(&conn, "L6-0001", "home", false).unwrap();

        assert_eq!(outcome.cartridge.as_deref(), Some("A001L6"));
        assert_eq!(outcome.volumes, vec!["L6-0001", "L6-0002"]);
        assert_eq!(
            location_of(&conn, "cartridges", "barcode", "A001L6").as_deref(),
            Some("home"),
            "the cartridge is the thing that physically moves"
        );
        assert_eq!(
            location_of(&conn, "volumes", "label", "L6-0002").as_deref(),
            Some("home"),
            "a sibling volume on the same cartridge cannot stay behind"
        );
    }

    /// The unbound shape stays exactly as it was: a volume with no cartridge
    /// — a pre-ADR-0010 tape, an export — moves alone and touches no
    /// cartridge row.
    #[test]
    fn volume_move_without_a_binding_moves_only_the_volume() {
        let conn = setup_bound();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L6-LONE', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();

        let outcome = move_volume(&conn, "L6-LONE", "home", false).unwrap();
        assert!(outcome.cartridge.is_none());
        assert_eq!(outcome.volumes, vec!["L6-LONE"]);
        assert_eq!(
            location_of(&conn, "cartridges", "barcode", "A001L6"),
            None,
            "an unbound volume's move must not touch any cartridge"
        );
    }

    /// Issue #100's refusal now guards `cartridges.location_id` too — a
    /// physical cartridge cannot be inside an S3 bucket, and it is more
    /// literally true of the cartridge than of the volume.
    #[test]
    fn cartridge_move_refuses_a_warehouse_destination() {
        let conn = setup_bound();
        let err = move_cartridge(&conn, "A001L6", "glacier", false)
            .expect_err("a cartridge cannot be moved into cold cloud storage");
        assert!(
            err.to_string().contains("volume deposit add"),
            "the refusal must name the thing the operator probably meant; got: {err}"
        );
        assert_eq!(
            location_of(&conn, "cartridges", "barcode", "A001L6"),
            None,
            "a refused move must not update the cartridge's location"
        );
        assert_eq!(
            location_of(&conn, "volumes", "label", "L6-0001"),
            None,
            "a refused move must not update any volume's location either"
        );
    }

    /// An unknown destination names the ones that exist — the operator
    /// mistyped, and the fix is right there.
    #[test]
    fn an_unknown_location_names_the_known_ones() {
        let conn = setup_bound();
        let err = move_cartridge(&conn, "A001L6", "hom", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("glacier") && msg.contains("home"),
            "got: {msg}"
        );
    }

    #[test]
    fn moving_an_unknown_cartridge_says_so() {
        let conn = setup_bound();
        let err = move_cartridge(&conn, "NOPE", "home", false).unwrap_err();
        assert!(err.to_string().contains("NOPE"));
    }

    /// An unknown location must still be a not-found error, not the new
    /// warehouse refusal — the kind lookup must not swallow that case.
    #[test]
    fn move_to_an_unknown_location_still_reports_not_found() {
        let conn = setup();
        let err = move_volume(&conn, "L6-0001", "nowhere", false).expect_err("no such location");
        assert!(err.to_string().contains("not found"), "got: {err}");
    }

    // ---- issue #157: location-side cartridge visibility (ADR-0011) -------

    /// Reproduces the issue's failure mode directly: after `cartridge move
    /// <bc> --to <location>`, the cartridge must be visible from the
    /// location side even though nothing is currently mounted on it — the
    /// "Volumes: 0, no mention of the cartridge" defect the issue
    /// described.
    #[test]
    fn cartridges_at_shows_a_cartridge_with_no_mounted_volume() {
        let conn = setup();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status, serial_number)
             VALUES ('BC001', 'LTO-6', 2500000000000, 'available', 'SER-BC001')",
            [],
        )
        .unwrap();
        move_cartridge(&conn, "BC001", "home", false).unwrap();

        let loc_id: i64 = conn
            .query_row("SELECT id FROM locations WHERE name = 'home'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let cartridges = cartridges_at(&conn, loc_id).unwrap();
        assert_eq!(
            cartridges.len(),
            1,
            "the cartridge must be visible from the location side"
        );
        assert_eq!(cartridges[0].0, "BC001");
        assert_eq!(cartridges[0].1, "available");
        assert_eq!(cartridges[0].2.as_deref(), Some("SER-BC001"));
        assert_eq!(cartridges[0].3, None, "nothing is currently mounted on it");
    }

    /// The other half: a cartridge WITH a currently mounted volume reports
    /// it, and an unmounted (displaced) volume never shows as current —
    /// the same `unmounted_at IS NULL` discriminator `cartridge_rows` uses.
    #[test]
    fn cartridges_at_reports_the_current_volume_and_ignores_unmounted_ones() {
        let conn = setup_bound();
        move_cartridge(&conn, "A001L6", "home", false).unwrap();
        conn.execute(
            "UPDATE cartridge_volumes SET unmounted_at = datetime('now')
             WHERE volume_id = (SELECT id FROM volumes WHERE label = 'L6-0002')",
            [],
        )
        .unwrap();

        let loc_id: i64 = conn
            .query_row("SELECT id FROM locations WHERE name = 'home'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let cartridges = cartridges_at(&conn, loc_id).unwrap();
        assert_eq!(cartridges.len(), 1);
        assert_eq!(
            cartridges[0].3.as_deref(),
            Some("L6-0001"),
            "L6-0002 was unmounted; L6-0001 is the current volume"
        );
    }

    /// ADR-0011: a retired cartridge is still physically on the shelf and
    /// must not be hidden from a location audit — the reader must not
    /// filter by status.
    #[test]
    fn cartridges_at_includes_a_retired_cartridge() {
        let conn = setup();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES ('RETIRED1', 'LTO-6', 2500000000000, 'retired_permanent')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE cartridges SET location_id = (SELECT id FROM locations WHERE name = 'home')
             WHERE barcode = 'RETIRED1'",
            [],
        )
        .unwrap();

        let loc_id: i64 = conn
            .query_row("SELECT id FROM locations WHERE name = 'home'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let cartridges = cartridges_at(&conn, loc_id).unwrap();
        assert_eq!(cartridges.len(), 1);
        assert_eq!(cartridges[0].1, "retired_permanent");
    }

    /// The acceptance case from the issue: a location can hold cartridges
    /// while reporting zero volumes, and `location_rows` must show the
    /// cartridge count rather than implying nothing is there.
    #[test]
    fn location_rows_counts_cartridges_independently_of_volumes() {
        let conn = setup();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES ('BC001', 'LTO-6', 2500000000000, 'available')",
            [],
        )
        .unwrap();
        move_cartridge(&conn, "BC001", "home", false).unwrap();

        let rows = location_rows(&conn).unwrap();
        let home = rows.iter().find(|r| r.name == "home").unwrap();
        assert_eq!(home.cartridges, 1);
        assert_eq!(home.volumes, 0, "the cartridge has no mounted volume");
    }

    // ---- issue #231 ----

    /// Finding 1: `volume init` inserts a volume not yet sealed
    /// (`status = 'active'` when this was written, `'initialized'` now, in
    /// `volume::write::volume_init`), so a freshly written, not-yet-sealed volume
    /// is the COMMON shape, not an edge case -- and it is the one the
    /// existing warehouse-refusal tests never seed (`setup()` is
    /// sealed-only). The recipe `run_deposit`'s `Add` arm would print here
    /// must not be one that arm itself refuses.
    #[test]
    fn move_refuses_a_warehouse_destination_for_an_active_volume() {
        let conn = setup();
        conn.execute(
            "UPDATE volumes SET status = 'active' WHERE label = 'L6-0001'",
            [],
        )
        .unwrap();

        let err = move_volume(&conn, "L6-0001", "glacier", false)
            .expect_err("a cartridge cannot be moved into cold cloud storage");
        let msg = err.to_string();
        assert!(
            msg.contains("active") && msg.contains("not sealed"),
            "the refusal must name the volume's actual status; got: {msg}"
        );
        assert!(
            !msg.contains("volume deposit add"),
            "an active volume's deposit would itself be refused by `run_deposit`, so the \
             hint must not recommend it; got: {msg}"
        );
    }

    /// Issue #273: since #242, a verify-quarantined volume still reads
    /// `status = 'sealed'` — the finding moved to `observed_condition`,
    /// which this hint did not consult, so a status-only check read a
    /// quarantined tape as ordinary and pointed the operator at
    /// `volume deposit add`, a command `run_deposit` (gated on
    /// `coverage::eligible`, issue #255) would then itself refuse. `setup`
    /// seeds `observed_condition = 'ok'` (migration 017's column default),
    /// so this is the same fixture as `move_refuses_a_warehouse_destination`
    /// plus one `UPDATE`, isolating the quarantine as the only variable.
    ///
    /// Confirmed red against unfixed code (2026-09-21): the first
    /// assertion below failed — the hint recommended `volume deposit add`
    /// for a volume that command would refuse.
    #[test]
    fn move_refuses_a_warehouse_destination_for_a_quarantined_sealed_volume() {
        let conn = setup();
        conn.execute(
            "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = 'L6-0001'",
            [],
        )
        .unwrap();

        let err = move_volume(&conn, "L6-0001", "glacier", false)
            .expect_err("a cartridge cannot be moved into cold cloud storage");
        let msg = err.to_string();
        assert!(
            !msg.contains("volume deposit add"),
            "a quarantined volume's deposit would itself be refused by `run_deposit` \
             (issue #255), so `status = 'sealed'` alone must not be read as depositable; \
             got: {msg}"
        );
        assert!(
            msg.contains("quarantined"),
            "the refusal should name why: quarantine, not merely 'not sealed'; got: {msg}"
        );
    }

    /// Finding 2: `locations.name` is a BINARY-collated UNIQUE column and no
    /// caller trims. A trailing-space paste must round-trip to the trimmed
    /// name, and a duplicate (once trimmed) must be refused by name rather
    /// than surfacing the raw `UNIQUE constraint failed: locations.name`.
    #[test]
    fn location_names_are_trimmed_on_add_and_duplicates_are_refused_by_name() {
        let conn = crate::db::open_memory().unwrap();
        run(
            &conn,
            &LocationCommands::Add {
                name: "parents-house ".to_string(),
                description: None,
                kind: "shelf".to_string(),
            },
            Globals::default(),
        )
        .unwrap();

        let stored: String = conn
            .query_row("SELECT name FROM locations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            stored, "parents-house",
            "the trailing space must be trimmed before storage"
        );

        let err = run(
            &conn,
            &LocationCommands::Add {
                name: " parents-house".to_string(),
                description: None,
                kind: "shelf".to_string(),
            },
            Globals::default(),
        )
        .expect_err("a duplicate name (once trimmed) must be refused");
        assert!(
            err.to_string().contains("already exists"),
            "must refuse by name, not surface the raw UNIQUE constraint failure; got: {err}"
        );
    }

    /// T12 (review round 1): the warehouse hint's whole text, pinned for
    /// each answer of `coverage::deposit_verdict` it words (sealed and ok,
    /// sealed but quarantined, active, retired), so the one verdict both it
    /// and `volume deposit add` read cannot move a byte of either.
    #[test]
    fn t12_the_warehouse_hint_is_worded_for_each_deposit_verdict() {
        let head = "\"glacier\" is a warehouse location, and a physical cartridge cannot be \
                    moved into one — `location_id` records where to go to FETCH the tape. ";
        let shelves = "Move the cartridge to a shelf location instead \
                       (`tapectl location list` shows the shelves).";
        let refusal = |update: &str| {
            let conn = setup();
            conn.execute(update, []).unwrap();
            move_volume(&conn, "L6-0001", "glacier", false)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            refusal("UPDATE volumes SET observed_condition = 'ok'"),
            format!(
                "{head}To record that a copy of this volume was uploaded to \"glacier\", \
                 use:\n    tapectl volume deposit add L6-0001 --to glacier"
            )
        );
        assert_eq!(
            refusal("UPDATE volumes SET observed_condition = 'quarantined'"),
            format!(
                "{head}volume \"L6-0001\" is sealed but its observed_condition is \
                 \"quarantined\" (ADR-0012, the 2026-09-17 amendment): a prior verify or \
                 write-time contact check found evidence this medium cannot be trusted, so a \
                 warehouse deposit must never be recorded for it. {shelves}"
            )
        );
        assert_eq!(
            refusal("UPDATE volumes SET status = 'active'"),
            format!(
                "{head}volume \"L6-0001\" is active, not sealed, so no deposit can be \
                 recorded for it. {shelves}"
            )
        );
        assert_eq!(
            refusal("UPDATE volumes SET status = 'retired'"),
            format!(
                "{head}volume \"L6-0001\" is retired, not sealed, so no deposit can be \
                 recorded for it -- and because it is retired, its bytes are condemned, so a \
                 warehouse deposit must never be recorded for it even after that. {shelves}"
            )
        );
    }

    /// Finding 3: `cartridge mark-erased` never clears `volumes.location_id`,
    /// and `location_rows`'s Volumes column has no status predicate, so an
    /// erased volume's stale row inflates the count of a shelf that
    /// physically holds nothing at all.
    #[test]
    fn location_rows_does_not_count_an_erased_volume() {
        let conn = setup();
        conn.execute(
            "UPDATE volumes SET status = 'erased',
                                 location_id = (SELECT id FROM locations WHERE name = 'home')
             WHERE label = 'L6-0001'",
            [],
        )
        .unwrap();

        let rows = location_rows(&conn).unwrap();
        let home = rows.iter().find(|r| r.name == "home").unwrap();
        assert_eq!(
            home.volumes, 0,
            "an erased volume's stale location_id must not be counted as physically present"
        );
    }

    /// ADR-0012 item 220: `volume move` to where the tape already is changes
    /// nothing — no movement row, no event — and says it is already there,
    /// a dry run alike. A sibling volume whose place disagrees with its
    /// cartridge's is not already there: that move goes ahead and puts them
    /// together.
    #[test]
    fn a_move_to_where_the_tape_already_is_says_so_and_writes_nothing() {
        let conn = setup_bound();
        let first = move_volume(&conn, "L6-0001", "home", false).unwrap();
        assert!(!first.already_there, "the first move moves");
        let rows = |conn: &Connection| -> (i64, i64) {
            (
                conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                    .unwrap(),
                conn.query_row("SELECT COUNT(*) FROM volume_movements", [], |r| r.get(0))
                    .unwrap(),
            )
        };
        let before = rows(&conn);
        for dry_run in [true, false] {
            let again = move_volume(&conn, "L6-0001", "home", dry_run).unwrap();
            assert!(again.already_there, "dry run {dry_run}");
            assert_eq!(again.cartridge.as_deref(), Some("A001L6"));
            assert_eq!(rows(&conn), before, "dry run {dry_run}: nothing written");
        }
        let again = move_cartridge(&conn, "A001L6", " home", false).unwrap();
        assert!(again.already_there, "the cartridge's own move alike");
        assert_eq!(rows(&conn), before);

        // A sibling recorded elsewhere: the move is real.
        conn.execute(
            "UPDATE volumes SET location_id = NULL WHERE label = 'L6-0002'",
            [],
        )
        .unwrap();
        let mended = move_volume(&conn, "L6-0001", "home", false).unwrap();
        assert!(!mended.already_there);
        assert_eq!(
            location_of(&conn, "volumes", "label", "L6-0002").as_deref(),
            Some("home")
        );
        assert!(rows(&conn).0 > before.0, "a real move logs its events");
    }
}
