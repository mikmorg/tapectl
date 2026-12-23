//! `collection status` (`docs/design/v2-open-questions.md` §11): pending
//! (never archived and dirty) / missing / under-copied counts. The staged
//! count and the collection's own problems are read beside this by
//! `cli::collection`, once per command: this is the per-unit scan, and its
//! cost is pinned per unit (`tests/catalog_budget.rs`).

use rusqlite::Connection;

use crate::config::{CollectionConfig, Config};
use crate::error::{PolicyLayer, Result, TapectlError};

use super::fingerprint::{PendingReason, RefusedUnit};

/// One collection's readiness snapshot.
#[derive(Debug, Clone, Default)]
pub struct CollectionStatus {
    /// Pending in its first form (CONTEXT.md, Never Archived): units with
    /// no snapshot at all yet.
    pub never_archived: usize,
    /// Pending in its second form: units with a snapshot, but whose
    /// on-disk fingerprint has since changed.
    pub dirty: usize,
    /// Units whose directory has vanished (`collection sync` sets this; never
    /// auto-deleted or retired).
    pub missing: usize,
    /// Active units with fewer completed tape copies than their resolved
    /// policy requires.
    pub under_copied: usize,
    /// Units refused during pending/dirty detection because their own
    /// dotfile could not be parsed, or the walk of their directory could not
    /// read something (ADR-0012's 2026-09-22 amendment, issue #285; item
    /// 358, Q88) — never counted in `never_archived`/`dirty`, and never archived.
    /// `cli::collection::cmd_status` must report these and exit non-zero
    /// when non-empty.
    pub refused: Vec<RefusedUnit>,
    /// Entries under the root that belong to no unit (issue #382) — see
    /// `collection::outside`. Never archived; `cli::collection::cmd_status`
    /// names them and exits non-zero.
    pub outside: Vec<super::outside::OutsideEntry>,
}

impl CollectionStatus {
    /// Pending as CONTEXT.md means it: never archived or dirty (ADR-0012
    /// item 207).
    pub fn pending(&self) -> usize {
        self.never_archived + self.dirty
    }
}

/// Compute one collection's status.
pub fn status_for_collection(
    conn: &Connection,
    config: &Config,
    lib: &CollectionConfig,
) -> Result<CollectionStatus> {
    let mut status = CollectionStatus::default();

    let scan = super::fingerprint::pending_units_for_collection(
        conn,
        lib,
        &config.defaults.global_excludes,
    )?;
    for p in &scan.pending {
        match p.reason {
            PendingReason::New => status.never_archived += 1,
            // Pending in its second form: a snapshot exists and the newest
            // content is not on tape (#529). Counted with `dirty`, as the
            // collection commands print two forms (cli/collection.rs).
            PendingReason::Dirty | PendingReason::Unstaged => status.dirty += 1,
        }
    }
    status.refused = scan.refused;

    let root = super::canonical_root(lib)?;
    // Issue #382: content under the root that no unit holds, so "nothing
    // pending" cannot be read as "everything archived" while it exists.
    let tracked = super::units_under_root(conn, &root)?;
    status.outside = super::outside::entries_in_no_unit(std::path::Path::new(&root), lib, &tracked);
    status.missing = tracked.iter().filter(|u| u.status == "missing").count();

    // Under-copied: the same copy-count derivation `cli::audit` uses for
    // its "copy_count" violation check (§11: "from the audit derivations")
    // — reused, not reinvented.
    for unit in tracked.iter().filter(|u| u.status == "active") {
        // Review 15 #16 (B8-4): a unit whose OWN dotfile fails to resolve is
        // refused, as `collection plan` refuses it (ADR-0012 2026-09-22: the
        // unit, not the collection), and the scan goes on; it is not judged
        // under-copied. A `[defaults]` or archive-set fault is no one unit's
        // and still ends the command.
        let resolved = match crate::policy::resolve(conn, config, unit) {
            Ok(resolved) => resolved,
            Err(
                e @ TapectlError::PolicyUnresolvable {
                    layer: PolicyLayer::Dotfile,
                    ..
                },
            ) => {
                // The pending scan may have refused it already (a dotfile
                // that does not parse): one row per unit.
                if !status.refused.iter().any(|r| r.unit_name == unit.name) {
                    status.refused.push(RefusedUnit {
                        unit_name: unit.name.clone(),
                        path: std::path::Path::new(unit.current_path.as_deref().unwrap_or(""))
                            .join(crate::unit::dotfile::UNIT_DOTFILE)
                            .display()
                            .to_string(),
                        reason: e.to_string(),
                    });
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        // Routed through `policy::coverage`'s shared expression (issue
        // #73) rather than the hand-written query this used to carry.
        // That query joined only writes/stage_sets/snapshots -- no
        // `volumes` join at all -- so it never applied ADR-0004
        // eligibility and counted quarantined, retired, erased and
        // missing volumes as live copies (the #89 defect, missed here),
        // and it could not see warehouse deposits (ADR-0006). Both are
        // compared against the same `resolved.min_copies` the audit
        // check uses, so the two surfaces have to agree. Since issue #144
        // the comparison itself is `coverage::shortfall`'s, the one
        // `--policy-aware` orders by.
        if crate::policy::coverage::shortfall(conn, config, unit.id, &unit.status, &resolved)?
            .under_copied()
        {
            status.under_copied += 1;
        }
    }

    Ok(status)
}

/// What the patterns (and the socket rule) left out of one unit's newest
/// snapshot (#542's third criterion), by the unit's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedLeftOut {
    pub unit: String,
    pub left: crate::db::snapshot_left_out::UnitLeftOut,
}

/// For each unit under `lib`'s root, in name order, what its newest
/// snapshot left out; a unit whose newest left nothing out, or with no
/// snapshot, is not listed. Read beside [`status_for_collection`] by
/// `cli::collection`, as the staged count is: two statements a collection
/// (the unit list and one read of every unit's rows), whatever its units.
pub fn left_out_for_collection(
    conn: &Connection,
    lib: &CollectionConfig,
) -> Result<Vec<NamedLeftOut>> {
    let root = super::canonical_root(lib)?;
    let mut units = super::units_under_root(conn, &root)?;
    units.sort_by(|a, b| a.name.cmp(&b.name));
    let ids: Vec<i64> = units.iter().map(|u| u.id).collect();
    let names: std::collections::HashMap<i64, String> =
        units.into_iter().map(|u| (u.id, u.name)).collect();
    Ok(crate::db::snapshot_left_out::newest_for_units(conn, &ids)?
        .into_iter()
        .map(|left| NamedLeftOut {
            unit: names[&left.unit_id].clone(),
            left,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    /// Review 15 #16 (B8-4): one active unit whose dotfile `[policy]` cannot
    /// be resolved is refused, named with its dotfile, and the collection's
    /// status is still read (its help: "Every collection is shown"); the
    /// other unit is still judged under-copied.
    #[test]
    fn status_refuses_a_unit_whose_dotfile_policy_is_unresolvable_and_goes_on() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(root_path.join(name)).unwrap();
        }
        let lib = CollectionConfig {
            name: "testlib".into(),
            root: root_path.to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };
        super::super::sync::sync_collection(&conn, &lib, false, &[]).unwrap();
        let beta_dotfile = root_path
            .join("beta")
            .join(crate::unit::dotfile::UNIT_DOTFILE);
        let mut text = std::fs::read_to_string(&beta_dotfile).unwrap();
        text.push_str("\n[policy]\ncompression = \"bogus\"\n");
        std::fs::write(&beta_dotfile, text).unwrap();

        let config = Config::default();
        let status = status_for_collection(&conn, &config, &lib)
            .expect("one unit's [policy] fault must not end `collection status`");
        assert_eq!(status.refused.len(), 1, "{:?}", status.refused);
        assert_eq!(status.refused[0].unit_name, "testlib/beta");
        assert_eq!(
            status.refused[0].path,
            beta_dotfile.to_string_lossy().to_string()
        );
        assert!(
            status.refused[0].reason.contains("compression"),
            "{}",
            status.refused[0].reason
        );
        // Positive control: alpha is still judged.
        assert_eq!(status.under_copied, 1, "alpha alone is judged");
    }

    #[test]
    fn status_counts_a_fresh_sync_as_pending_and_under_copied_not_dirty() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("alpha")).unwrap();

        let lib = CollectionConfig {
            name: "testlib".into(),
            root: root.path().to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };
        super::super::sync::sync_collection(&conn, &lib, false, &[]).unwrap();

        let config = Config::default();
        let status = status_for_collection(&conn, &config, &lib).unwrap();
        assert_eq!(
            status.never_archived, 1,
            "freshly synced unit has no snapshot yet"
        );
        assert_eq!(status.pending(), 1);
        assert_eq!(status.dirty, 0);
        assert_eq!(status.missing, 0);
        assert_eq!(
            status.under_copied, 1,
            "zero completed writes must be under the default min_copies"
        );
    }

    #[test]
    fn status_counts_a_vanished_unit_as_missing() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("alpha")).unwrap();

        let lib = CollectionConfig {
            name: "testlib".into(),
            root: root.path().to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };
        super::super::sync::sync_collection(&conn, &lib, false, &[]).unwrap();
        std::fs::remove_dir_all(root.path().join("alpha")).unwrap();
        super::super::sync::sync_collection(&conn, &lib, false, &[]).unwrap();

        let config = Config::default();
        let status = status_for_collection(&conn, &config, &lib).unwrap();
        assert_eq!(status.missing, 1);
        assert_eq!(
            status.pending(),
            0,
            "a missing unit's vanished directory must not be walked for pending-detection"
        );
    }

    /// #529: a unit whose newest snapshot was never staged is pending in a
    /// collection's status too (counted with the dirty form).
    #[test]
    fn status_counts_a_newest_snapshot_never_staged_as_pending() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("alpha")).unwrap();
        std::fs::write(root.path().join("alpha").join("f.txt"), b"x").unwrap();
        let lib = CollectionConfig {
            name: "testlib".into(),
            root: root.path().to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };
        super::super::sync::sync_collection(&conn, &lib, false, &[]).unwrap();
        let config = Config::default();
        crate::staging::snapshot_create(&conn, "testlib/alpha", &config).unwrap();

        let status = status_for_collection(&conn, &config, &lib).unwrap();
        assert_eq!(status.never_archived, 0);
        assert_eq!(status.pending(), 1, "created, never staged: pending");
    }
}
