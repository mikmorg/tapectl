#[cfg(test)]
use std::path::Path;

#[cfg(test)]
use rusqlite::params;
use rusqlite::Connection;

use crate::cli::Globals;
use crate::config::{Config, TapectlPaths};
use crate::db::queries;
#[cfg(test)]
use crate::destructive::BEFORE_THE_COMMIT;
use crate::error::{Result, TapectlError};

// `cli::snapshot`'s dry run asks `snapshot delete`'s own refusals by these
// paths; they live with the command in `destructive::snapshot` (R3, #618).
pub(crate) use crate::destructive::snapshot::{
    snapshot_on_tape_refusal, snapshot_write_hold_refusal,
};

// Moved to their noun's module (A6); the old paths stay for tests/.
pub use crate::cli::cartridge::{cartridge_mark_erased, cartridge_retire, cartridge_unretire};
pub use crate::cli::export::export_unit;
pub use crate::cli::snapshot::{snapshot_mark_reclaimable, snapshot_purge};
pub use crate::cli::volume::{volume_retire, volume_unretire};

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

/// quick-archive's own write flags, `--prewrite-hash` and `--full-confirm`,
/// named by field rather than passed as loose `bool`s beside the globals
/// (review finding A14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuickArchiveOptions {
    /// `--prewrite-hash`; see `volume write --prewrite-hash`.
    pub prewrite_hash: bool,
    /// `--full-confirm`; see `volume write --full-confirm`.
    pub full_confirm: bool,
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
    options: QuickArchiveOptions,
    globals: Globals,
) -> Result<()> {
    let QuickArchiveOptions {
        prewrite_hash,
        full_confirm,
    } = options;
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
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
        crate::volume::write::WriteRequest::new(
            volume,
            crate::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash,
                full_confirm,
                assume_yes,
            },
        ),
        crate::volume::write::WriteDrive::device(device, 512 * 1024),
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
pub(crate) mod tests {
    use super::*;
    use crate::cli::cartridge::command_tests::cartridge_retire;
    use crate::cli::snapshot::command_tests::{
        audit_row_with_its_change, delete_dry_run, insert_volume, insert_write,
        setup_deletable_snapshot, snapshot_rows,
    };
    use crate::cli::snapshot::snapshot_delete;
    use crate::cli::unit::command_tests::status_of_unit;
    use crate::cli::unit::unit_mark_tape_only;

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
            QuickArchiveOptions::default(),
            Globals {
                yes: true,
                ..Globals::default()
            },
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
                QuickArchiveOptions::default(),
                Globals {
                    yes: assume_yes,
                    ..Globals::default()
                },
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

    pub(crate) fn insert_file(
        conn: &Connection,
        snapshot_id: i64,
        path: &str,
        size: i64,
        sha256: &str,
    ) {
        crate::db::files::fixture::insert(conn, snapshot_id, path, size, "regular", Some(sha256));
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

    pub(crate) mod volume_retire_consent {
        use super::*;
        use crate::cli::volume::retire::tests::volume_retire_consent::{
            setup_sealed, volume_status,
        };

        /// tenant + unit + snapshot + stage_set + a volume `label` with a
        /// completed write of that stage_set to it. When `with_other_copy`,
        /// the same stage_set is also completed-written to a second volume,
        /// so the unit keeps one copy after `label` is retired (not at
        /// risk). Returns (conn, retiring_volume_id).
        /// `pub(super)` since ADR-0011: `cartridge_retire`'s tests reuse
        /// this exact shape, and a second copy of it would be a second
        /// coverage fixture that could drift from this one.
        pub(crate) fn setup_volume_with_one_unit(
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
        pub(crate) fn seed_volume_with_one_unit(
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
            let msg = volume_retire(
                &conn,
                &Config::default(),
                "L6-GIVEUP",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("Tier 3 must fire")
            .to_string();
            assert!(msg.contains("There is no --force for this"), "{msg}");
            let line = crate::cli::remedy_commands::named_commands(&msg, &[])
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
                Globals::default(),
            )
            .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
            volume_retire(
                &conn,
                &Config::default(),
                "L6-GIVEUP",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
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

            let msg = volume_retire(
                &conn,
                &Config::default(),
                "L6-OLDER",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("v1's last copy is Tier 3")
            .to_string();
            let line = crate::cli::remedy_commands::named_commands(&msg, &[])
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
                Globals::default(),
            )
            .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
            volume_retire(
                &conn,
                &Config::default(),
                "L6-OLDER",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("with v1 given up, nothing is at stake");
            assert_eq!(volume_status(&conn, vol_id), "retired");
        }
    }

    /// What `main` makes of `err` for the command line `argv` (#618's pins,
    /// owed before R3 moves the command): the exit code its error contract
    /// gives, the JSON payload the error carries (`None` for a plain
    /// error), and the one document `--json` prints on stdout (ADR-0012
    /// item 212), built the way `main` builds it.
    pub(crate) fn as_main_reports_it(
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
    pub(crate) fn json_keys(value: &serde_json::Value) -> Vec<String> {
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
    pub(crate) mod floor_read_again {
        use super::*;
        use crate::cli::volume::retire::tests::floor_read_again::{
            assert_says_what_changed, events_on, retire_the_other_copy_before_the_commit,
            status_of, world,
        };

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
                Globals {
                    yes: true,
                    ..Globals::default()
                },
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
            let run = cartridge_mark_erased(&conn, "BC-RET", true, Globals::default());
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
                Globals {
                    json: true,
                    yes: true,
                    ..Globals::default()
                },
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
            let run = cartridge_mark_erased(
                &conn,
                "BC-RET",
                true,
                Globals {
                    json: true,
                    ..Globals::default()
                },
            );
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

        /// The control: with nothing changed between the prompt and the
        /// commit, each command commits exactly as before.
        #[test]
        fn with_no_change_before_the_commit_each_command_commits_as_before() {
            let (conn, _db, a, other, cart, _tmp) = world();
            volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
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
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");

            let (conn, _db, a, _, cart, _tmp) = world();
            cartridge_mark_erased(&conn, "BC-RET", true, Globals::default()).unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "erased");
            assert_eq!(status_of(&conn, "cartridges", cart), "available");

            let (conn, _db, a, _, cart, _tmp) = world();
            crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
        }
    }

    /// ADR-0012 item 331, "Restate every write": each R3 write is `… WHERE
    /// id = ? AND status = <the status read>`, and refuses, exit 2, when no
    /// row changed, nothing written. Each race changes, on a second
    /// connection between the question and the commit, the status of a row
    /// the command writes, in a way the floor read again at the commit (item
    /// 323) does not catch: the refusal is the row's, not the floor's.
    pub(crate) mod every_write_restates_the_status_it_read {
        use super::*;
        use crate::cli::snapshot::command_tests::every_write_restates_the_status_it_read::snapshot_status;
        use crate::cli::volume::retire::tests::floor_read_again::{status_of, world};

        /// Between the question and the commit: `sql` on a second
        /// connection to the catalog file, which must change a row.
        pub(crate) fn before_the_commit_run(db_file: &Path, sql: &'static str) {
            let db_file = db_file.to_path_buf();
            BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    let changed = other.execute(sql, []).unwrap();
                    assert!(changed >= 1, "the race ran: {sql}");
                }));
            });
        }

        /// Between the question and the commit: `step` with a second
        /// connection to the catalog file, as another terminal would run a
        /// command.
        pub(crate) fn before_the_commit_on_another_connection(
            db_file: &Path,
            step: impl FnOnce(&Connection) + 'static,
        ) {
            let db_file = db_file.to_path_buf();
            BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    step(&other);
                }));
            });
        }

        pub(crate) fn take_the_hook() {
            BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
        }

        pub(crate) fn events(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap()
        }

        pub(crate) fn events_by_action(conn: &Connection, action: &str) -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM events WHERE action = ?1",
                params![action],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The refusal: the act, that the row changed since the question was
        /// answered, the row and the two statuses, and that nothing was
        /// changed; never the floor's words.
        pub(crate) fn assert_the_row_changed(
            msg: &str,
            act: &str,
            row: &str,
            read: &str,
            found: &str,
        ) {
            assert!(
                msg.starts_with(&format!(
                    "cannot {act}: the row changed since the question was answered. {row} (the "
                )),
                "{msg}"
            );
            assert!(
                msg.contains(&format!("was read as {read} and is {found} now")),
                "{msg}"
            );
            assert!(msg.ends_with("Nothing was changed."), "{msg}");
            assert!(!msg.contains("LAST eligible copy"), "not the floor: {msg}");
        }

        /// The exit code `main` gives the refusal, under `--json` (its
        /// document pinned where a test asks for it).
        pub(crate) fn exit_code_of(argv: &[&str], err: TapectlError) -> i32 {
            super::as_main_reports_it(argv, err).0
        }

        #[test]
        fn compact_finish_refuses_when_its_volume_changed_before_the_commit() {
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true);
            take_the_hook();
            let err = run.expect_err("L6-A changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "retire volume \"L6-A\" (compact-finish)",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(events(&conn), 0);
            assert_eq!(
                exit_code_of(
                    &["tapectl", "--json", "volume", "compact-finish", "L6-A"],
                    err
                ),
                2
            );
        }

        /// The control: with a change before the commit that leaves every
        /// status the commands read as it was (another table's row, on
        /// another connection), each command commits as before.
        #[test]
        fn with_the_statuses_unchanged_at_the_commit_each_command_commits() {
            let unrelated = "UPDATE tenants SET status = 'active'";

            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-A",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            before_the_commit_run(&db_file, unrelated);
            volume_unretire(&conn, "L6-A", Globals::default()).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");

            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", a), "retired");
            before_the_commit_run(&db_file, unrelated);
            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");

            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            cartridge_mark_erased(&conn, "BC-RET", true, Globals::default()).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "cartridges", cart), "available");
            assert_eq!(status_of(&conn, "volumes", a), "erased");

            let (conn, db_file, a, _, _, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            crate::volume::write::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
            take_the_hook();
            assert_eq!(status_of(&conn, "volumes", a), "retired");

            let (conn, db_file, _, _, _, _tmp) = world();
            before_the_commit_run(&db_file, unrelated);
            unit_mark_tape_only(&conn, &Config::default(), "unitA", true, false).unwrap();
            take_the_hook();
            assert_eq!(status_of_unit(&conn, "unitA"), "tape_only");
            before_the_commit_run(&db_file, unrelated);
            snapshot_mark_reclaimable(
                &conn,
                &Config::default(),
                "unitA",
                1,
                true,
                Globals::default(),
            )
            .unwrap();
            take_the_hook();
            assert_eq!(snapshot_status(&conn), "reclaimable");
            before_the_commit_run(&db_file, unrelated);
            snapshot_purge(&conn, "unitA", 1, false).unwrap();
            take_the_hook();
            assert_eq!(snapshot_status(&conn), "purged");
        }
    }

    mod cartridge_mark_erased_consent {
        use super::*;
        use crate::cli::cartridge::command_tests::cartridge_mark_erased_consent::{
            cartridge_status, volume_status,
        };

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
            volume_retire(
                &conn,
                &Config::default(),
                "L6-CART",
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("retiring the volume with a copy elsewhere must succeed");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "pending_erase",
                "retiring the cartridge's only live volume must free it via \
                 `free_cartridge_if_last_live`"
            );

            cartridge_mark_erased(&conn, "BC-RET", false, Globals::default()).expect(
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
    }

    pub(crate) mod volume_unretire_inverse {
        use super::*;
        use crate::cli::volume::retire::tests::volume_unretire_inverse::{
            refused, retire, setup, BARCODE, LABEL,
        };

        /// The cartridge was erased or marked erased: the volume is `erased`.
        #[test]
        fn a_volume_whose_cartridge_was_marked_erased_is_refused() {
            let (conn, _, _) = setup("sealed");
            retire(&conn);
            cartridge_mark_erased(&conn, BARCODE, true, Globals::default()).unwrap();
            refused(&conn, "is erased");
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
                Globals {
                    yes: true,
                    ..Globals::default()
                },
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
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            refused(&conn, "cartridge unretire");
        }

        /// What the refusal of an erase tapectl began and did not record
        /// says (ADR-0012 item 339, RV-3).
        pub(crate) const ERASE_BEGAN: &str = "began after the retirement and was not recorded";

        /// A `cartridge erase` contact on cartridge `c`, as
        /// `volume::erase::erase_with_showing` leaves one: opened at
        /// `datetime('now', opened)`; closed with outcome `failed` when
        /// `closed` (a process that died leaves it open); and, when
        /// `reached_the_erase`, with the chip re-read journalled that the
        /// erase takes just before it writes (`cartridge_erase_recheck`).
        /// Returns the contact's id.
        pub(crate) fn erase_contact(
            conn: &Connection,
            c: i64,
            opened: &str,
            closed: bool,
            reached_the_erase: bool,
        ) -> i64 {
            conn.execute(
                "INSERT INTO cartridge_contacts
                     (cartridge_id, operation, device, opened_at, closed_at, outcome, detail)
                 VALUES (?1, 'cartridge erase', '/dev/nst-test', datetime('now', ?2),
                         CASE WHEN ?3 THEN datetime('now', ?2) END,
                         CASE WHEN ?3 THEN 'failed' END,
                         CASE WHEN ?3 THEN 'the erase failed part-way' END)",
                params![c, opened, closed],
            )
            .unwrap();
            let contact = conn.last_insert_rowid();
            if reached_the_erase {
                conn.execute(
                    "INSERT INTO mam_journal
                         (contact_id, device_sg, trigger, hook, ok, tool_argv, tapectl_version)
                     VALUES (?1, '/dev/sg-test', 'cartridge erase', 'cartridge_erase_recheck',
                             1, '[]', 'test')",
                    [contact],
                )
                .unwrap();
            }
            contact
        }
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
        crate::cli::remedy_commands::assert_names_parsing_commands(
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

        volume_retire(
            &conn,
            &Config::default(),
            "VOL-SEALED",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        snapshot_delete(&conn, "unit1", 1, true, false)
            .expect("once that tape is given up, the delete goes through");
        assert_eq!(snapshot_rows(&conn, snap_id), 0);
    }

    /// #606 C-3: `cartridge retire` and `cartridge mark-erased` judge the
    /// last-copy floor per mounted volume. Two open mounts on one cartridge,
    /// whose volumes were each other's only other copy, would each pass. That
    /// cannot arise: one cartridge never has two open mounts. These tests
    /// are the proof, in two halves.
    mod one_open_mount_per_cartridge {
        use super::*;

        /// Every production `.rs` file under `src/` (the files only
        /// `#[cfg(test)]` reaches skipped), every `#[cfg(test)]` module
        /// dropped wherever it stands (issue #654, the shared cut), and
        /// comment lines dropped: only statements count.
        fn production_sources() -> Vec<(String, String)> {
            crate::source_walk::production_sources()
                .into_iter()
                .map(|(path, text)| {
                    let production = text
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    (path, production)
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
