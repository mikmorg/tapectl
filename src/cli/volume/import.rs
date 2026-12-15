//! `volume import`: a pre-existing volume registered in the catalog, one
//! row and its audit row, the device never opened (moved from
//! `cli/operations.rs`, A6).

use rusqlite::Connection;

use crate::cli::Globals;
use crate::config::Config;
use crate::db::queries;
use crate::error::{Result, TapectlError};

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
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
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
    let taken: Option<i64> = queries::volume_id(conn, label)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::snapshot::command_tests::audit_row_with_its_change;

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
                Globals::default(),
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
                    Globals::default(),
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
                Globals::default(),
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
                Globals::default(),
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
                Globals::default(),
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
                Globals::default(),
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
                Globals::default(),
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
                Globals::default(),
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
                &conn,
                &config,
                "L6-DEF",
                "LTO-6",
                None,
                None,
                None,
                Globals::default(),
            )
            .unwrap();
            assert_eq!(capacity_bytes_of(&conn, "L6-DEF"), 2_500_000_000_000);
        }

        #[test]
        fn omitted_capacity_records_lto7_table_figure() {
            let conn = crate::db::open_memory().unwrap();
            let config = Config::default();
            volume_import(
                &conn,
                &config,
                "L7-DEF",
                "LTO-7",
                None,
                None,
                None,
                Globals::default(),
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
                    &conn,
                    &config,
                    &label,
                    spelling,
                    None,
                    None,
                    None,
                    Globals::default(),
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
}
