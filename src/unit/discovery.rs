use std::path::Path;

use rusqlite::Connection;
use tracing::{info, warn};
use walkdir::WalkDir;

use crate::config::Config;
use crate::db::{events, queries};
use crate::error::Result;

use super::dotfile;

/// Scan `config.discovery.watch_roots` for .tapectl-unit.toml dotfiles and
/// sync with DB. A unit registered here takes its checksum mode from the
/// resolved policy under `config` (issue #347).
/// Returns the number of units discovered/updated.
pub fn discover(conn: &Connection, config: &Config) -> Result<DiscoverReport> {
    let mut report = DiscoverReport::default();

    // The whole scan first, every watch root, so two directories carrying
    // one uuid are seen before either is resolved (ADR-0012, 2026-10-07
    // item 24, #378).
    let mut found: Vec<(std::path::PathBuf, Result<dotfile::UnitDotfile>)> = Vec::new();
    for root in &config.discovery.watch_roots {
        let root_path = Path::new(root);
        if !root_path.is_dir() {
            warn!(root = %root, "watch root does not exist, skipping");
            report.skipped_roots.push(root.clone());
            continue;
        }

        for entry in WalkDir::new(root_path)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if entry.file_name() != dotfile::UNIT_DOTFILE {
                continue;
            }
            let dotfile_path = entry.path().to_path_buf();
            let df = dotfile::read_dotfile(&dotfile_path);
            found.push((dotfile_path, df));
        }
    }
    let duplicated = super::identity::refused_groups(
        conn,
        &found
            .iter()
            .filter_map(|(path, df)| {
                let df = df.as_ref().ok()?;
                Some((df.uuid.clone(), path.parent()?.to_path_buf()))
            })
            .collect::<Vec<_>>(),
    )?;

    for (dotfile_path, df) in found {
        let dotfile_path = dotfile_path.as_path();
        let unit_dir = match dotfile_path.parent() {
            Some(p) => p,
            None => continue,
        };
        if let Ok(df) = &df {
            if let Some(group) = duplicated.get(&df.uuid) {
                let refusal = super::identity::duplicate_uuid_refusal(&df.uuid, group);
                warn!(path = %dotfile_path.display(), "{refusal}");
                report
                    .errors
                    .push(format!("{}: {refusal}", dotfile_path.display()));
                continue;
            }
        }

        match df {
            Ok(df) => {
                // The resolved path, as `unit init` records it (item 354
                // Q64b), and UTF-8 or refused by name (Q64a, item 297).
                let resolved = std::fs::canonicalize(unit_dir)
                    .map_err(crate::error::TapectlError::from)
                    .and_then(|p| super::utf8_root_or_refuse(&p));
                let dir_str = match resolved {
                    Ok(d) => d,
                    Err(e) => {
                        // The refusal names the folder escaped; the lossy
                        // display of the dotfile path would add a U+FFFD.
                        warn!(error = %e, "refused a unit folder");
                        report.errors.push(e.to_string());
                        continue;
                    }
                };
                match sync_discovered_unit(conn, config, &df, &dir_str) {
                    Ok(SyncAction::Created) => {
                        info!(uuid = %df.uuid, name = %df.name, "discovered new unit");
                        report.created += 1;
                    }
                    Ok(SyncAction::Updated) => {
                        info!(uuid = %df.uuid, name = %df.name, "updated unit path");
                        report.updated += 1;
                    }
                    Ok(SyncAction::Unchanged) => {
                        report.unchanged += 1;
                    }
                    Err(e) => {
                        warn!(path = %dotfile_path.display(), error = %e, "failed to sync unit");
                        report
                            .errors
                            .push(format!("{}: {e}", dotfile_path.display()));
                    }
                }
            }
            Err(e) => {
                warn!(path = %dotfile_path.display(), error = %e, "failed to read dotfile");
                report
                    .errors
                    .push(format!("{}: {e}", dotfile_path.display()));
            }
        }
    }

    Ok(report)
}

#[derive(Debug, Default)]
pub struct DiscoverReport {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped_roots: Vec<String>,
    pub errors: Vec<String>,
}

enum SyncAction {
    Created,
    Updated,
    Unchanged,
}

/// Sync a discovered dotfile with the database. DB wins on conflict per design.
fn sync_discovered_unit(
    conn: &Connection,
    config: &Config,
    df: &dotfile::UnitDotfile,
    dir_path: &str,
) -> crate::error::Result<SyncAction> {
    // Look up by UUID first
    if let Some(existing) = queries::get_unit_by_uuid(conn, &df.uuid)? {
        // Unit exists — check if path changed
        if existing.current_path.as_deref() != Some(dir_path) {
            // ADR-0012, 2026-10-07 item 24 (#378): a copy, not a move.
            if let Some(refusal) = super::identity::copy_refusal(&existing, dir_path) {
                return Err(crate::error::TapectlError::Other(refusal));
            }
            // The path, and for a `missing` unit its return to `active`
            // (review 15 #47, B8-7: its folder is plainly here, and no
            // collection walks it to reactivate it), commit together.
            let tx = crate::db::busy::immediate_tx(conn)?;
            queries::update_unit_path(&tx, existing.id, dir_path)?;
            events::log_field_change(
                &tx,
                "unit",
                existing.id,
                &existing.name,
                "discover_path_update",
                "current_path",
                existing.current_path.as_deref(),
                dir_path,
                Some(existing.tenant_id),
            )?;
            if existing.status == "missing" {
                tx.execute(
                    "UPDATE units SET status = 'active' WHERE id = ?1",
                    rusqlite::params![existing.id],
                )?;
                events::log_field_change(
                    &tx,
                    "unit",
                    existing.id,
                    &existing.name,
                    "discover_reactivated",
                    "status",
                    Some("missing"),
                    "active",
                    Some(existing.tenant_id),
                )?;
            }
            tx.commit()?;
            return Ok(SyncAction::Updated);
        }
        return Ok(SyncAction::Unchanged);
    }

    // Item 356 Q74: a dotfile's name and place are judged as `unit init`
    // judges them (a hand-edited or older dotfile can carry what init refuses).
    super::check_adoption(conn, &df.name, dir_path)?;

    // Unit not in DB — resolve tenant and register
    // Item 356 Q73: a deleted tenant is not a target.
    let tenant = match queries::get_tenant_by_name(conn, &df.tenant)? {
        Some(t) => {
            crate::tenant::refuse_deleted(&t)?;
            t
        }
        None => {
            return Err(crate::error::TapectlError::TenantNotFound(
                df.tenant.clone(),
            ));
        }
    };

    // Resolve the dotfile's own `archive_set` the same way `unit init`
    // does (issue #48 item 3), so discovery and explicit init agree. A
    // dotfile naming an archive set that no longer exists (deleted since
    // the dotfile was written, or hand-edited) surfaces as an `Err` here,
    // which the caller (`discover`) already treats as a per-unit failure —
    // logged and skipped, not fatal to the whole scan.
    let archive_set_id = queries::resolve_archive_set(conn, df.archive_set.as_deref())?;

    // Issue #347: the resolved policy's mode -- the dotfile's own `[policy]
    // checksum_mode` when it sets one (as before), else the archive set's,
    // else `[defaults]` (was: a hardcoded `mtime_size`).
    let checksum_mode =
        super::creation_checksum_mode(conn, config, &df.name, archive_set_id, dir_path)?;

    // Item 356 Q74: the row, its event and its tags commit together; a failed
    // tag leaves no half-registered unit that the next run reads as Unchanged.
    let tx = crate::db::busy::immediate_tx(conn)?;
    let unit_id = queries::insert_unit(
        &tx,
        &df.uuid,
        &df.name,
        tenant.id,
        archive_set_id,
        dir_path,
        &checksum_mode,
        true,
    )?;
    events::log_created(&tx, "unit", unit_id, &df.name, Some(tenant.id))?;

    // Tags
    for tag in &df.tags {
        queries::add_tag_to_unit(&tx, unit_id, tag)?;
    }
    tx.commit()?;

    Ok(SyncAction::Created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fresh_conn() -> Connection {
        crate::db::open_memory().unwrap()
    }

    fn watching(root: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.discovery.watch_roots = vec![root.to_string_lossy().to_string()];
        config
    }

    fn write_test_dotfile(
        dir: &std::path::Path,
        archive_set: Option<&str>,
    ) -> dotfile::UnitDotfile {
        let df = dotfile::UnitDotfile {
            uuid: uuid::Uuid::new_v4().to_string(),
            name: "discovered-unit".to_string(),
            created: chrono::Utc::now().to_rfc3339(),
            tags: vec![],
            tenant: "alice".to_string(),
            archive_set: archive_set.map(|s| s.to_string()),
            checksum_mode: Some("mtime_size".to_string()),
            compression: Some("none".to_string()),
            compression_level: None,
            slice_size: None,
            warehouse_copies: None,
            copies_at: None,
            exclude_patterns: vec![],
        };
        dotfile::write_dotfile(&dir.join(".tapectl-unit.toml"), &df).unwrap();
        df
    }

    fn seed_alice(conn: &Connection) {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
            [],
        )
        .unwrap();
    }

    /// ADR-0012, 2026-10-07 item 24 (#378): a dotfile carrying a known
    /// unit's uuid, found while the unit's recorded directory still exists,
    /// is a copy, not a move: refused, and the unit is not repointed.
    #[test]
    fn discover_refuses_a_copy_of_a_known_unit() {
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let original = tmp.path().join("original");
        std::fs::create_dir_all(&original).unwrap();
        let df = write_test_dotfile(&original, None);
        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 1, "errors: {:?}", report.errors);

        let copy = tmp.path().join("restored");
        std::fs::create_dir_all(&copy).unwrap();
        dotfile::write_dotfile(&copy.join(".tapectl-unit.toml"), &df).unwrap();
        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            report.errors[0].contains("restored") && report.errors[0].contains("copy"),
            "{:?}",
            report.errors
        );
        assert_eq!(report.updated, 0);
        let unit = queries::get_unit_by_uuid(&conn, &df.uuid).unwrap().unwrap();
        assert_eq!(
            unit.current_path.as_deref(),
            Some(original.to_string_lossy().as_ref()),
            "never repointed to the copy"
        );

        // A real move (the original gone) is still followed.
        std::fs::remove_dir_all(&original).unwrap();
        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.updated, 1, "errors: {:?}", report.errors);
    }

    /// Review 15 #47 (B8-6, item 105's rule): a recorded directory that
    /// cannot be looked at is unreadable, never vanished, so a copy found
    /// elsewhere is refused, not followed as a move.
    #[test]
    fn discover_refuses_a_copy_while_the_recorded_directory_cannot_be_looked_at() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            eprintln!("skipping: permission bits do not bind root");
            return;
        }
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let locked = tmp.path().join("locked");
        let original = locked.join("original");
        std::fs::create_dir_all(&original).unwrap();
        let df = write_test_dotfile(&original, None);
        let report = discover(&conn, &watching(&locked)).unwrap();
        assert_eq!(report.created, 1, "errors: {:?}", report.errors);

        let scanned = tmp.path().join("scanned");
        let copy = scanned.join("restored");
        std::fs::create_dir_all(&copy).unwrap();
        dotfile::write_dotfile(&copy.join(".tapectl-unit.toml"), &df).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let report = discover(&conn, &watching(&scanned));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let report = report.unwrap();
        assert_eq!(report.updated, 0, "{:?}", report.errors);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            report.errors[0].contains("cannot be looked at"),
            "{:?}",
            report.errors
        );
        let unit = queries::get_unit_by_uuid(&conn, &df.uuid).unwrap().unwrap();
        assert_eq!(
            unit.current_path.as_deref(),
            Some(original.to_string_lossy().as_ref()),
            "never repointed while the recorded folder cannot be read"
        );
    }

    /// Review 15 #47 (B8-7): a `missing` unit discover follows to its new
    /// folder is `active` again, with a `discover_reactivated` event.
    #[test]
    fn discover_reactivates_a_missing_unit_it_follows() {
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let original = tmp.path().join("original");
        std::fs::create_dir_all(&original).unwrap();
        let df = write_test_dotfile(&original, None);
        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 1, "errors: {:?}", report.errors);
        conn.execute(
            "UPDATE units SET status = 'missing' WHERE uuid = ?1",
            rusqlite::params![df.uuid],
        )
        .unwrap();
        std::fs::rename(&original, tmp.path().join("moved")).unwrap();

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.updated, 1, "errors: {:?}", report.errors);
        let unit = queries::get_unit_by_uuid(&conn, &df.uuid).unwrap().unwrap();
        assert_eq!(unit.status, "active");
        assert!(unit.current_path.unwrap().ends_with("/moved"));
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'discover_reactivated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);
    }

    /// Two directories in one scan carrying one uuid are both refused.
    #[test]
    fn discover_refuses_two_directories_carrying_one_uuid() {
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let df = write_test_dotfile(&one, None);
        dotfile::write_dotfile(&two.join(".tapectl-unit.toml"), &df).unwrap();

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
        assert_eq!(report.created, 0);
        assert!(queries::get_unit_by_uuid(&conn, &df.uuid)
            .unwrap()
            .is_none());
    }

    /// Issue #48 item 3: `sync_discovered_unit` used to never even read
    /// `df.archive_set` — a dotfile-recorded archive set silently vanished
    /// the moment `unit discover` (re)registered a not-yet-known unit,
    /// disagreeing with `unit init`, which (post-fix) persists it.
    #[test]
    fn discover_resolves_archive_set_from_an_existing_dotfile() {
        let conn = fresh_conn();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO archive_sets (name, min_copies) VALUES ('cold', 7)",
            [],
        )
        .unwrap();

        let tmp = TempDir::new().unwrap();
        let unit_dir = tmp.path().join("unitdir");
        std::fs::create_dir_all(&unit_dir).unwrap();
        let df = write_test_dotfile(&unit_dir, Some("cold"));

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 1, "errors: {:?}", report.errors);

        let unit = queries::get_unit_by_uuid(&conn, &df.uuid).unwrap().unwrap();
        let as_id: i64 = conn
            .query_row(
                "SELECT id FROM archive_sets WHERE name = 'cold'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            unit.archive_set_id,
            Some(as_id),
            "discover must resolve and persist archive_set_id from the dotfile"
        );
    }

    /// Discovery must agree with `unit init`'s validation (issue #48 item
    /// 3), but — unlike `unit init`, which is a single explicit operation —
    /// a single bad dotfile must not abort the whole scan: matches the
    /// existing per-unit error handling `discover()` already has for e.g.
    /// an unknown tenant (`sync_discovered_unit`'s `TenantNotFound` path).
    #[test]
    fn discover_rejects_a_dotfile_naming_an_unknown_archive_set_but_keeps_scanning() {
        let conn = fresh_conn();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
            [],
        )
        .unwrap();

        let tmp = TempDir::new().unwrap();
        let unit_dir = tmp.path().join("unitdir");
        std::fs::create_dir_all(&unit_dir).unwrap();
        let df = write_test_dotfile(&unit_dir, Some("does-not-exist"));

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 0);
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(report.errors[0].contains("does-not-exist"));
        assert!(queries::get_unit_by_uuid(&conn, &df.uuid)
            .unwrap()
            .is_none());
    }

    fn rename_in_dotfile(dir: &std::path::Path, mut df: dotfile::UnitDotfile, name: &str) {
        df.name = name.to_string();
        dotfile::write_dotfile(&dir.join(".tapectl-unit.toml"), &df).unwrap();
    }

    /// ADR-0012 item 354 (Q64a), item 297: a unit folder whose path is not
    /// UTF-8 is refused by name, not registered at a lossy path; the rest of
    /// the walk goes on.
    #[test]
    fn discover_refuses_a_non_utf8_unit_folder_by_name_and_goes_on() {
        use std::os::unix::ffi::OsStrExt;
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let bad = tmp.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir_all(&bad).unwrap();
        let bad_df = write_test_dotfile(&bad, None);
        let good = tmp.path().join("good");
        std::fs::create_dir_all(&good).unwrap();
        let good_df = write_test_dotfile(&good, None);
        rename_in_dotfile(&good, good_df.clone(), "good-unit");

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 1, "errors: {:?}", report.errors);
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(
            report.errors[0].contains("not valid UTF-8") && report.errors[0].contains("caf"),
            "{:?}",
            report.errors
        );
        assert!(!report.errors[0].contains('\u{FFFD}'));
        assert!(queries::get_unit_by_uuid(&conn, &bad_df.uuid)
            .unwrap()
            .is_none());
        // Positive control: the UTF-8 folder was registered.
        assert!(queries::get_unit_by_uuid(&conn, &good_df.uuid)
            .unwrap()
            .is_some());
    }

    /// Item 356 Q74: a dotfile's name goes through `validate_unit_name`, and
    /// a folder that fails is refused while the others carry on.
    #[test]
    fn discover_refuses_a_bad_dotfile_name_and_goes_on() {
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let bad = tmp.path().join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        let bad_df = write_test_dotfile(&bad, None);
        rename_in_dotfile(&bad, bad_df.clone(), "../escape");
        let good = tmp.path().join("good");
        std::fs::create_dir_all(&good).unwrap();
        let good_df = write_test_dotfile(&good, None);
        rename_in_dotfile(&good, good_df.clone(), "good-unit");

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 1, "errors: {:?}", report.errors);
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(
            report.errors[0].contains("invalid unit name"),
            "{:?}",
            report.errors
        );
        assert!(queries::get_unit_by_uuid(&conn, &bad_df.uuid)
            .unwrap()
            .is_none());
        assert!(queries::get_unit_by_uuid(&conn, &good_df.uuid)
            .unwrap()
            .is_some());
    }

    /// Item 356 Q74: a dotfile inside another unit is refused as `unit init`
    /// refuses a nested unit.
    #[test]
    fn discover_refuses_a_dotfile_nested_in_a_registered_unit() {
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let outer_df = write_test_dotfile(&outer, None);
        let outer_path = std::fs::canonicalize(&outer).unwrap();
        queries::insert_unit(
            &conn,
            &outer_df.uuid,
            "outer-unit",
            queries::get_tenant_by_name(&conn, "alice")
                .unwrap()
                .unwrap()
                .id,
            None,
            outer_path.to_str().unwrap(),
            "mtime_size",
            true,
        )
        .unwrap();
        let inner_df = write_test_dotfile(&inner, None);
        rename_in_dotfile(&inner, inner_df.clone(), "inner-unit");

        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 0, "errors: {:?}", report.errors);
        assert!(
            report.errors.iter().any(|e| e.contains("inside")),
            "{:?}",
            report.errors
        );
        assert!(queries::get_unit_by_uuid(&conn, &inner_df.uuid)
            .unwrap()
            .is_none());
    }

    /// Item 356 Q73: a deleted tenant is not a target of discovery.
    #[test]
    fn discover_refuses_a_deleted_tenant() {
        let conn = fresh_conn();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'deleted')",
            [],
        )
        .unwrap();
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("u");
        std::fs::create_dir_all(&dir).unwrap();
        let df = write_test_dotfile(&dir, None);
        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 0);
        assert!(
            report.errors[0].contains("is deleted"),
            "{:?}",
            report.errors
        );
        assert!(queries::get_unit_by_uuid(&conn, &df.uuid)
            .unwrap()
            .is_none());
    }

    /// Item 356 Q74: the row, event and tags are one transaction: a tag that
    /// cannot be written leaves no unit row.
    #[test]
    fn discover_registers_row_event_and_tags_together() {
        let conn = fresh_conn();
        seed_alice(&conn);
        conn.execute_batch(
            "CREATE TRIGGER no_tags BEFORE INSERT ON unit_tags
             BEGIN SELECT RAISE(ABORT, 'no tags today'); END;",
        )
        .unwrap();
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("u");
        std::fs::create_dir_all(&dir).unwrap();
        let mut df = write_test_dotfile(&dir, None);
        df.tags = vec!["t".to_string()];
        dotfile::write_dotfile(&dir.join(".tapectl-unit.toml"), &df).unwrap();
        let report = discover(&conn, &watching(tmp.path())).unwrap();
        assert_eq!(report.created, 0);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            queries::get_unit_by_uuid(&conn, &df.uuid)
                .unwrap()
                .is_none(),
            "a half-registered unit was left behind"
        );
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE entity_type = 'unit'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 0);
    }

    /// Item 354 (Q64b): the path is compared and stored resolved, as `unit
    /// init` records it, so reaching a registered unit through a symlinked
    /// watch root is not an update.
    #[test]
    fn discover_through_a_symlinked_root_does_not_update_a_registered_unit() {
        let conn = fresh_conn();
        seed_alice(&conn);
        let tmp = TempDir::new().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let real = base.join("real");
        let unit = real.join("u");
        std::fs::create_dir_all(&unit).unwrap();
        let df = write_test_dotfile(&unit, None);
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let first = discover(&conn, &watching(&real)).unwrap();
        assert_eq!(first.created, 1, "errors: {:?}", first.errors);
        let second = discover(&conn, &watching(&link)).unwrap();
        assert_eq!(second.updated, 0, "errors: {:?}", second.errors);
        assert_eq!(second.unchanged, 1);
        let stored = queries::get_unit_by_uuid(&conn, &df.uuid).unwrap().unwrap();
        assert_eq!(stored.current_path.as_deref(), Some(unit.to_str().unwrap()));

        // Control: a real move still updates.
        let moved = real.join("u2");
        std::fs::rename(&unit, &moved).unwrap();
        let third = discover(&conn, &watching(&link)).unwrap();
        assert_eq!(third.updated, 1, "errors: {:?}", third.errors);
        let stored = queries::get_unit_by_uuid(&conn, &df.uuid).unwrap().unwrap();
        assert_eq!(
            stored.current_path.as_deref(),
            Some(moved.to_str().unwrap())
        );
    }
}
