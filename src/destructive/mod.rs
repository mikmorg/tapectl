//! What tapectl's destructive commands share (R3, #618; ADR-0012 items 329
//! and 331): the impact analysis of giving a volume up and the consent tiers
//! it decides (ADR-0008), the floor read again inside the transaction that
//! commits the change, the cartridge's half of a retirement or an erase, and
//! the `--json` shapes the retire family shares.
//!
//! Moved down from `cli::operations` unchanged, so the library
//! (`volume::{write, binding, erase}`) no longer calls up into the
//! CLI for them.
//!
//! The commands follow, one family at a time (R3 step 2), each as a `plan`
//! that reads the facts, takes the locks and decides the tier, writing
//! nothing, and an `apply` that commits; the CLI keeps every print, the
//! `--json` and the prompt: [`volume`] (`volume retire`, `volume
//! unretire`), [`snapshot`] (`snapshot delete`, `snapshot purge`,
//! `snapshot mark-reclaimable`), [`compact`] (`volume
//! compact-finish`), [`cartridge`] (`cartridge retire`, `cartridge
//! mark-erased`, `cartridge unretire`), [`unit`] (`unit
//! mark-tape-only`) and [`remove`] (`unit remove`).

pub(crate) mod cartridge;
mod commit;
pub(crate) mod compact;
mod impacts;
mod json;
pub(crate) mod remove;
pub(crate) mod snapshot;
pub(crate) mod unit;
pub(crate) mod volume;

pub(crate) use cartridge::{record_cartridge_erased, ErasedBy};
#[cfg(test)]
pub(crate) use commit::BEFORE_THE_COMMIT;
pub(crate) use commit::{
    before_the_commit, restate_status, Commit, IfTheRowChanged, StatusTable, Tier,
};
#[cfg(test)]
pub(crate) use impacts::{below_policy_facts, refuse_last_eligible_copy};
pub(crate) use impacts::{
    conflicts_given_up, named_in_doubt, retire_impacts, the_import_in_doubt, RetireImpact,
};
pub(crate) use json::{evidence_json, retire_impacts_json, retire_refusal_json};

/// ADR-0012 item 356 (Q76), finding U3: the destructive commands' lookups
/// pass a busy catalog on (exit 75) instead of calling the entity missing.
#[cfg(test)]
mod busy_lookups {
    use crate::cli::busy_catalog::{assert_busy, pair};

    #[test]
    fn a_busy_catalog_is_not_a_missing_volume_or_cartridge() {
        let (_dir, _writer, conn) = pair();
        assert_busy(
            &super::volume::plan_retire(&conn, "L6-0001", true)
                .err()
                .expect("an error"),
        );
        assert_busy(
            &super::compact::plan_finish(&conn, "L6-0001")
                .err()
                .expect("an error"),
        );
        assert_busy(
            &super::cartridge::plan_retire(&conn, "L6-0001", true)
                .err()
                .expect("an error"),
        );
        assert_busy(
            &super::cartridge::plan_mark_erased(&conn, "L6-0001", true)
                .err()
                .expect("an error"),
        );
    }

    /// The snapshot lookups come after a unit lookup, so a busy catalog
    /// cannot be aimed at them alone: a catalog whose snapshots table is
    /// unreadable stands in (any database error but "no rows").
    #[test]
    fn a_database_error_is_not_a_missing_snapshot() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt,
                                status)
             VALUES ('u', 'u', 1, '/nowhere', 'mtime_size', 1, 'active')",
            [],
        )
        .unwrap();
        // Control: with the table intact, a missing version is "not found".
        let err = super::snapshot::plan_purge(&conn, "u", 7)
            .err()
            .expect("an error");
        assert!(err.to_string().contains("not found"), "{err}");

        conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE snapshots;")
            .unwrap();
        let config = crate::config::Config::default();
        let errs = [
            super::snapshot::plan_purge(&conn, "u", 7)
                .err()
                .expect("an error"),
            super::snapshot::plan_mark_reclaimable(&conn, &config, "u", 7)
                .err()
                .expect("an error"),
        ];
        for err in errs {
            assert!(!err.to_string().contains("not found"), "{err}");
            assert!(
                matches!(err, crate::error::TapectlError::Database(_)),
                "{err:?}"
            );
        }
    }
}
