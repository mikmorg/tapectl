//! Integration tests for tapectl.
//! These test the full command flow using in-memory or temp databases.

use std::path::PathBuf;

use rusqlite::Connection;
use tapectl::cli::Globals;
use tempfile::TempDir;

/// Set up a temp directory with initialized tapectl database.
fn setup() -> (TempDir, Connection, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_path_buf();
    let db_path = home.join("tapectl.db");
    let keys_dir = home.join("keys");
    let config_path = home.join("config.toml");

    std::fs::create_dir_all(&keys_dir).unwrap();

    // Write minimal config
    // Staging lives INSIDE this test's TempDir (issue #111). It used to be a
    // shared absolute `/tmp/tapectl-test-staging`, from a fixture that
    // otherwise isolates itself properly — so two concurrent runs wrote to
    // the same directory and could delete each other's slices.
    let staging_dir = home.join("staging");
    std::fs::create_dir_all(&staging_dir).unwrap();
    std::fs::write(
        &config_path,
        format!(
            r#"
[tar]
binary = "tar"

[staging]
directory = "{staging}"

[defaults]
slice_size = "100M"
compression = "none"
checksum_mode = "mtime_size"
encrypt = true
preserve_xattrs = true
preserve_acls = true
min_copies = 2
min_locations = 2
"#,
            staging = staging_dir.display()
        ),
    )
    .unwrap();

    let conn = tapectl_test_db(&db_path);
    (tmp, conn, home)
}

fn tapectl_test_db(path: &std::path::Path) -> Connection {
    // Use the REAL migration path (db::open runs configure + every registered
    // migration + the orphan sweep). A hand-maintained list of include_str!'d
    // migrations silently rots: it stopped at 003 and broke the moment 004
    // added volumes.uuid. This helper now cannot drift from production.
    tapectl::db::open(path).unwrap()
}

// ── One unit through the real pipeline, onto a MemStore ──

const MEM_DEVICE: &str = "/nonexistent/tapectl-integration-nst";
const MEM_BLOCK: usize = 4096;

/// A home with one unit, `photos` of tenant `alice`, snapshotted and staged
/// by the real `snapshot create` and `stage create` (GNU tar, the cut, age)
/// across several 64 KiB slices. [`StagedHome::write`] then runs the real
/// `cartridge register`, `volume init` and `volume write` onto a MemStore,
/// through the seams `tests/restore_memory.rs` uses.
struct StagedHome {
    conn: Connection,
    paths: tapectl::config::TapectlPaths,
    config: tapectl::config::Config,
    unit_id: i64,
    stage_set_id: i64,
    _tmp: TempDir,
}

/// Incompressible bytes, so the unit spans more than one slice.
fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761) ^ 0x9E37_79B9;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 11) as u8
        })
        .collect()
}

fn staged_home() -> StagedHome {
    use tapectl::config::{Config, LtoBackendConfig, TapectlPaths};

    let tmp = TempDir::new().unwrap();
    let paths = TapectlPaths::new(tmp.path().join("home"));
    paths.ensure_dirs().unwrap();
    let conn = tapectl::db::open(&paths.db_file).unwrap();
    let staging = tmp.path().join("staging");
    let src = tmp.path().join("photos");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("big.bin"), noise(150_000, 7)).unwrap();
    std::fs::write(src.join("small.txt"), noise(3_000, 8)).unwrap();

    let mut config = Config::default();
    config.staging.directory = staging.to_string_lossy().into_owned();
    config.defaults.slice_size = "64K".to_string();
    config.defaults.min_copies = 1;
    config.backends.lto.push(LtoBackendConfig {
        name: "lto6mem".into(),
        device_tape: MEM_DEVICE.into(),
        device_sg: "/nonexistent/tapectl-integration-sg".into(),
        generation: "LTO-6".into(),
        capacity_override: None,
        fill_ceiling: tapectl::config::DEFAULT_FILL_CEILING,
        enospc_buffer: "0".into(),
        post_warning_bytes: Some("256M".into()),
    });
    tapectl::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
    tapectl::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
    tapectl::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();
    let unit_id = tapectl::unit::init_unit_with_config(
        &conn,
        &config,
        src.to_str().unwrap(),
        "alice",
        Some("photos"),
        &[],
        None,
    )
    .unwrap();

    let snapshot = tapectl::staging::snapshot_create(&conn, "photos", &config).unwrap();
    let home = StagedHome {
        conn,
        paths,
        config,
        unit_id,
        stage_set_id: 0,
        _tmp: tmp,
    };
    assert_eq!(home.snapshot_status(1), "created", "snapshot create");
    let stage_set_id =
        tapectl::staging::stage_create(&home.conn, &home.paths, &home.config, snapshot, true)
            .unwrap();
    assert_eq!(home.snapshot_status(1), "staged", "stage create");
    StagedHome {
        stage_set_id,
        ..home
    }
}

impl StagedHome {
    fn snapshot_status(&self, version: i64) -> String {
        self.conn
            .query_row(
                "SELECT status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
                rusqlite::params![self.unit_id, version],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// `cartridge register MEM001-STK`, `volume init MEM001` and `volume
    /// write MEM001`, onto a fresh MemStore.
    fn write(&self) -> tapectl::store::MemStore {
        use tapectl::cli::cartridge::CartridgeCommands;
        use tapectl::volume::write::{
            volume_init, volume_write, CartridgeNaming, InitRequest, WriteDrive, WriteFlags,
            WriteRequest,
        };

        tapectl::cli::cartridge::run(
            &self.conn,
            &self.config,
            &CartridgeCommands::Register {
                barcode: "MEM001-STK".into(),
                generation: "LTO-6".into(),
                capacity: None,
                serial: None,
                notes: None,
            },
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        let mut tape = tapectl::store::MemStore::new(MEM_BLOCK);
        // The old seam's `barcode` argument fed `--cartridge`.
        volume_init(
            &self.conn,
            &self.config,
            InitRequest {
                cartridge: CartridgeNaming {
                    cartridge: Some("MEM001-STK"),
                    barcode: None,
                },
                ..InitRequest::new("MEM001")
            },
            WriteDrive::over(MEM_DEVICE, MEM_BLOCK, &mut tape),
        )
        .unwrap();
        volume_write(
            &self.conn,
            &self.paths,
            &self.config,
            WriteRequest::new(
                "MEM001",
                WriteFlags {
                    force: false,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    full_confirm: false,
                    assume_yes: true,
                },
            ),
            WriteDrive::over(MEM_DEVICE, MEM_BLOCK, &mut tape),
        )
        .unwrap();
        tape
    }
}

/// A version's lifecycle through the commands that move it: `snapshot
/// create` makes it `created`, `stage create` `staged`, `volume write`
/// `current`, `snapshot mark-reclaimable --force` `reclaimable`, and
/// `snapshot purge` `purged`, dropping its file list. Each refusal on the
/// way (purging a version not reclaimable; marking the only current version
/// reclaimable without `--force`) is checked to leave the status as it was.
#[test]
fn test_snapshot_lifecycle() {
    use tapectl::cli::snapshot::{snapshot_mark_reclaimable, snapshot_purge};

    let home = staged_home(); // asserts `created`, then `staged`
    let conn = &home.conn;

    let refused = snapshot_purge(conn, "photos", 1, false).unwrap_err();
    assert!(
        refused.to_string().contains("must be \"reclaimable\""),
        "{refused}"
    );
    assert_eq!(home.snapshot_status(1), "staged");

    home.write();
    assert_eq!(home.snapshot_status(1), "current", "volume write");

    // The unit's only current version: not without --force (nor --yes).
    let refused = snapshot_mark_reclaimable(
        conn,
        &home.config,
        "photos",
        1,
        false,
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap_err();
    assert!(refused.to_string().contains("--force"), "{refused}");
    assert_eq!(home.snapshot_status(1), "current");

    snapshot_mark_reclaimable(conn, &home.config, "photos", 1, true, Globals::default()).unwrap();
    assert_eq!(home.snapshot_status(1), "reclaimable", "mark-reclaimable");

    let files = || -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM file_versions fv JOIN snapshots s ON s.id = fv.snapshot_id
             WHERE s.unit_id = ?1",
            [home.unit_id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(files() > 0, "positive control: the version has a file list");
    snapshot_purge(conn, "photos", 1, false).unwrap();
    assert_eq!(home.snapshot_status(1), "purged", "purge");
    assert_eq!(files(), 0, "purge drops the version's file list");
}

/// `volume write` records one `write_positions` row per staged slice, each
/// `written`, at its own position, carrying the slice's ciphertext sha256 as
/// read back from the volume; and the write makes the volume a copy of the
/// unit's version, as `policy::coverage` counts one.
#[test]
fn test_volume_write_positions() {
    let home = staged_home();
    let conn = &home.conn;

    let slices: Vec<(i64, String)> = conn
        .prepare(
            "SELECT id, sha256_encrypted FROM stage_slices WHERE stage_set_id = ?1
              ORDER BY slice_number",
        )
        .unwrap()
        .query_map([home.stage_set_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        slices.len() > 1,
        "the fixture spans several slices: {slices:?}"
    );
    assert_eq!(
        tapectl::policy::coverage::in_service_copy_of_version(conn, home.unit_id, 1).unwrap(),
        None,
        "no copy before the write"
    );

    home.write();

    let (write_id, status): (i64, String) = conn
        .query_row(
            "SELECT w.id, w.status FROM writes w JOIN volumes v ON v.id = w.volume_id
             WHERE v.label = 'MEM001' AND w.stage_set_id = ?1",
            [home.stage_set_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");

    let positions: Vec<(i64, String, String, Option<String>)> = conn
        .prepare(
            "SELECT wp.stage_slice_id, wp.position, wp.status, wp.sha256_on_volume
               FROM write_positions wp JOIN stage_slices ss ON ss.id = wp.stage_slice_id
              WHERE wp.write_id = ?1 ORDER BY ss.slice_number",
        )
        .unwrap()
        .query_map([write_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        positions.len(),
        slices.len(),
        "one position per staged slice: {positions:?}"
    );
    for ((slice_id, sha), (wp_slice, _, wp_status, wp_sha)) in slices.iter().zip(&positions) {
        assert_eq!(wp_slice, slice_id);
        assert_eq!(wp_status, "written");
        assert_eq!(
            wp_sha.as_deref(),
            Some(sha.as_str()),
            "the ciphertext on the volume is the staged slice's"
        );
    }
    let mut distinct: Vec<&String> = positions.iter().map(|p| &p.1).collect();
    distinct.sort();
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        positions.len(),
        "each slice at its own position: {positions:?}"
    );

    assert_eq!(
        tapectl::policy::coverage::in_service_copy_of_version(conn, home.unit_id, 1)
            .unwrap()
            .as_deref(),
        Some("MEM001"),
        "the write is a copy of the version"
    );
}

// ── Cartridge Tests ──

/// Issue #167, ADR-0012 Tier 1: `cartridge edit --generation` is the only
/// repair for a registered cartridge's generation, applied at every status.
/// Driven through `tapectl::cli::cartridge::run` (not raw SQL) because the
/// acceptance criterion names the COMMAND, not the schema.
#[test]
fn test_cartridge_edit_generation_round_trip() {
    use tapectl::cli::cartridge::CartridgeCommands;

    let (_tmp, conn, _home) = setup();

    tapectl::cli::cartridge::run(
        &conn,
        &tapectl::config::Config::default(),
        &CartridgeCommands::Register {
            barcode: "L6-0001".to_string(),
            generation: "LTO-6".to_string(),
            capacity: None,
            serial: Some("EW7VWMVKF6".to_string()),
            notes: None,
        },
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap();

    tapectl::cli::cartridge::run(
        &conn,
        &tapectl::config::Config::default(),
        &CartridgeCommands::Edit {
            barcode: "L6-0001".to_string(),
            generation: Some("LTO-5".to_string()),
            serial: None,
            capacity: None,
        },
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap();

    let (media_type, nominal_capacity, serial_number, operator_serial): (
        String,
        i64,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT media_type, nominal_capacity, serial_number, operator_serial FROM cartridges
             WHERE barcode = 'L6-0001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(media_type, "LTO-5");
    assert_eq!(
        nominal_capacity,
        tapectl::media::Generation::Lto5.native_capacity_bytes() as i64,
        "an unset capacity re-defaults to the corrected generation's table figure"
    );
    // ADR-0012 amendment, 2026-09-16 (issue #197): `register --serial` is an
    // unconfirmed operator CLAIM, stored in `operator_serial` -- never the
    // chip-confirmed `serial_number`. Editing the generation must touch
    // NEITHER.
    assert_eq!(
        serial_number, None,
        "register --serial must never write the chip-confirmed column, and \
         editing the generation must not either"
    );
    assert_eq!(
        operator_serial.as_deref(),
        Some("EW7VWMVKF6"),
        "editing the generation must never touch the claimed serial"
    );

    let events: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = conn
            .prepare(
                "SELECT action, field, old_value, new_value FROM events
                 WHERE entity_type = 'cartridge' AND action = 'updated'
                 ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    assert_eq!(
        events.len(),
        2,
        "media_type + the re-defaulted nominal_capacity: {events:?}"
    );
    assert_eq!(events[0].1, "media_type");
    assert_eq!(events[0].2.as_deref(), Some("LTO-6"));
    assert_eq!(events[0].3.as_deref(), Some("LTO-5"));
    assert_eq!(events[1].1, "nominal_capacity");
}

/// ADR-0012 amendment, 2026-09-16 (issue #197): `cartridge edit --serial` is
/// Tier 2 (gated on consent) while `--generation` stays Tier 1 -- gating is
/// per-flag, not per-command. Driven through the public CLI surface
/// (`tapectl::cli::cartridge::run`) exactly like the generation round-trip
/// above, since `--yes` is what actually exercises the gate.
#[test]
fn test_cartridge_edit_serial_round_trip() {
    use tapectl::cli::cartridge::CartridgeCommands;

    let (_tmp, conn, _home) = setup();

    tapectl::cli::cartridge::run(
        &conn,
        &tapectl::config::Config::default(),
        &CartridgeCommands::Register {
            barcode: "L6-0002".to_string(),
            generation: "LTO-6".to_string(),
            capacity: None,
            serial: None,
            notes: None,
        },
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap();

    // Without --yes, under `cargo test` stdin is never a terminal: the Tier
    // 2 gate refuses rather than silently proceeding, and the row is
    // untouched.
    let refused = tapectl::cli::cartridge::run(
        &conn,
        &tapectl::config::Config::default(),
        &CartridgeCommands::Edit {
            barcode: "L6-0002".to_string(),
            generation: None,
            serial: Some("EW7VWMVKF6".to_string()),
            capacity: None,
        },
        Globals::default(),
    );
    assert!(
        refused.is_err(),
        "the Tier 2 gate must refuse without consent"
    );

    // With --yes, the claim is written.
    tapectl::cli::cartridge::run(
        &conn,
        &tapectl::config::Config::default(),
        &CartridgeCommands::Edit {
            barcode: "L6-0002".to_string(),
            generation: None,
            serial: Some("EW7VWMVKF6".to_string()),
            capacity: None,
        },
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap();

    let (serial_number, operator_serial): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT serial_number, operator_serial FROM cartridges WHERE barcode = 'L6-0002'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        serial_number, None,
        "cartridge edit --serial must never write the chip-confirmed column"
    );
    assert_eq!(operator_serial.as_deref(), Some("EW7VWMVKF6"));

    let updated: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events
             WHERE entity_type = 'cartridge' AND action = 'updated' AND field = 'operator_serial'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        updated, 1,
        "the refused attempt must not have logged anything"
    );
}

// ── Schema rules ──
//
// The `schema_*` tests drive no command: each pins one rule of the baseline
// schema (`src/db/migrations/001_baseline.sql`) that no other test pins, on
// the catalog `db::open` makes. Each refusal is matched by the constraint's
// own message, and each has a positive control (the same insert, with a
// valid value or referent, goes in), so an insert that failed for another
// reason (a NOT NULL column left out) cannot pass for the rule (#616 P-3).

/// Assert `result` is SQLite's refusal by the constraint `kind` names
/// (`FOREIGN KEY`, `UNIQUE`, `CHECK`), and that `detail` is in its text.
fn assert_refused_by(result: rusqlite::Result<usize>, kind: &str, detail: &str) {
    let msg = result
        .expect_err("the constraint must refuse this insert")
        .to_string();
    assert!(
        msg.contains(&format!("{kind} constraint failed")) && msg.contains(detail),
        "expected a {kind} constraint naming {detail:?}, got: {msg}"
    );
}

#[test]
fn schema_has_every_table_and_not_the_ones_027_dropped() {
    let (_tmp, conn, _home) = setup();

    let expected_tables = vec![
        "meta",
        "tenants",
        "encryption_keys",
        "archive_sets",
        "units",
        "tags",
        "unit_tags",
        "unit_path_history",
        "snapshots",
        "paths",
        "file_versions",
        "stage_sets",
        "stage_slices",
        "locations",
        "cartridges",
        "cartridge_volumes",
        "volumes",
        "volume_movements",
        "writes",
        "write_positions",
        "verification_sessions",
        "verification_results",
        "health_logs",
        "events",
    ];

    for table in &expected_tables {
        let count: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='{table}'"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "table '{}' not found", table);
    }

    // Migration 027 (issue #372) dropped the write-only manifest tables.
    for table in ["manifests", "manifest_entries"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "table '{table}' should be gone since 027");
    }
}

/// `db::open` turns foreign keys on: a unit naming no tenant is refused.
#[test]
fn schema_foreign_keys_are_enforced_on_units_tenant_id() {
    let (_tmp, conn, _home) = setup();

    assert_refused_by(
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('bad-uuid', 'bad-unit', 99999, 'mtime_size', 1, 'active')",
            [],
        ),
        "FOREIGN KEY",
        "",
    );

    // Positive control: the same row, naming a tenant that exists.
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('bad-uuid', 'bad-unit', ?1, 'mtime_size', 1, 'active')",
        [conn.last_insert_rowid()],
    )
    .unwrap();
}

#[test]
fn schema_tenant_name_is_unique() {
    let (_tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
        [],
    )
    .unwrap();

    assert_refused_by(
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
            [],
        ),
        "UNIQUE",
        "tenants.name",
    );

    // Positive control: another name goes in.
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('bob', 0, 'active')",
        [],
    )
    .unwrap();
}

// ── Encryption Key Tests ──

/// Rotate the SAME tenant twice through the real `key rotate` code path (not a
/// SQL simulation — replaces the old masking test per #31/T3). Before the H13
/// fix the second rotation errored on the hardcoded `rotated-primary` filename
/// collision *after* committing the deactivation, stranding the tenant with
/// zero active keys.
#[test]
fn test_key_rotate_twice_keeps_tenant_active() {
    use tapectl::cli::key::KeyCommands;
    let (_tmp, conn, home) = setup();
    let paths = tapectl::config::TapectlPaths::new(home);
    paths.ensure_dirs().unwrap();

    // Real setup: operator + tenant, each with generated primary + backup keys.
    tapectl::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
    tapectl::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();

    // `key rotate` refuses without a registered escrow recipient (ADR-0005 /
    // T2) — register one first, same as a real operator would have to.
    let gen_escrow = KeyCommands::Generate {
        tenant: None,
        alias: None,
        key_type: "primary".to_string(),
        description: None,
        escrow: true,
    };
    tapectl::cli::key::run(&conn, &paths, &gen_escrow, Globals::default()).unwrap();

    let active = |name: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
             WHERE t.name = ?1 AND k.is_active = 1",
            [name],
            |r| r.get(0),
        )
        .unwrap()
    };
    let total = |name: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
             WHERE t.name = ?1",
            [name],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(active("alice"), 2, "initial primary + backup active");

    let rotate = KeyCommands::Rotate {
        tenant: "alice".to_string(),
    };
    tapectl::cli::key::run(&conn, &paths, &rotate, Globals::default()).unwrap();
    assert_eq!(
        active("alice"),
        2,
        "exactly one active pair after 1st rotation"
    );

    // The H13 reproduction: a second rotation must not strand the tenant.
    tapectl::cli::key::run(&conn, &paths, &rotate, Globals::default()).unwrap();
    assert_eq!(
        active("alice"),
        2,
        "tenant must keep an active key pair after a second rotation (H13)"
    );
    // Old keys are deactivated, never deleted (decrypt pre-rotation data).
    assert_eq!(total("alice"), 6, "2 initial + 2 + 2 rotated, all retained");
}

// ── Escrow Recipient Tests (ADR-0005 / T2) ──

/// The whole point of the wiring: a fresh ciphertext produced through the
/// real recipient-list helper (`recipient_list_with_escrow`) must be
/// decryptable by the escrow identity alone, not just the tenant it was
/// nominally encrypted for. The escrow identity is generated in-test with
/// the age crate directly (same style as `tests/tenant_isolation.rs`) and
/// never touches tapectl's key store — exactly how the real secret only
/// ever lives on paper.
#[test]
fn escrow_identity_can_decrypt_a_staging_ciphertext() {
    use age::pq::Identity;
    use std::io::Read;
    use tapectl::db::queries;
    use tapectl::staging::encrypt_data;

    let (_tmp, conn, home) = setup();
    let paths = tapectl::config::TapectlPaths::new(home);
    paths.ensure_dirs().unwrap();

    tapectl::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
    let op_id: i64 = conn
        .query_row("SELECT id FROM tenants WHERE name = 'op'", [], |r| r.get(0))
        .unwrap();

    // Stand-in for a tenant's own recipient in a slice's base recipient list.
    let alice_pub = Identity::generate().to_public().to_string();

    let escrow_id = Identity::generate();
    let escrow_pub = escrow_id.to_public().to_string();
    queries::insert_escrow_key(&conn, op_id, "op-escrow", &escrow_pub, &escrow_pub, None).unwrap();

    let recipients = queries::recipient_list_with_escrow(&conn, vec![alice_pub.clone()]).unwrap();
    assert!(recipients.contains(&escrow_pub), "escrow key not appended");
    assert!(recipients.contains(&alice_pub), "original recipient lost");

    let plaintext = b"unit contents that only alice+escrow should read";
    let ciphertext = encrypt_data(plaintext, &recipients).unwrap();

    let decryptor = age::Decryptor::new(&ciphertext[..]).unwrap();
    let mut reader = decryptor
        .decrypt(std::iter::once(&escrow_id as &dyn age::Identity))
        .unwrap();
    let mut out = Vec::new();
    reader.read_to_end(&mut out).unwrap();
    assert_eq!(out, plaintext, "escrow identity could not decrypt");
}

#[test]
fn key_rotate_refuses_without_escrow() {
    use tapectl::cli::key::KeyCommands;
    let (_tmp, conn, home) = setup();
    let paths = tapectl::config::TapectlPaths::new(home);
    paths.ensure_dirs().unwrap();

    tapectl::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();

    let active_count = || -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
             WHERE t.name = 'alice' AND k.is_active = 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(active_count(), 2, "initial primary + backup active");

    let rotate = KeyCommands::Rotate {
        tenant: "alice".to_string(),
    };
    let err = tapectl::cli::key::run(&conn, &paths, &rotate, Globals::default()).unwrap_err();
    assert!(
        format!("{err}").contains("escrow"),
        "expected an escrow-related refusal, got: {err}"
    );

    // The refusal must be a true no-op.
    assert_eq!(
        active_count(),
        2,
        "rotate must not deactivate anything when it refuses"
    );
}

/// The regression this design protects against: the escrow row lives under
/// the operator tenant, so rotating the OPERATOR's own keys is exactly the
/// case that would deactivate the escrow row too without the dedicated
/// `is_escrow = 0` exclusions in `get_active_keys_for_tenant` and the
/// rotate UPDATE.
#[test]
fn key_rotate_with_escrow_present_leaves_escrow_row_untouched() {
    use tapectl::cli::key::KeyCommands;
    let (_tmp, conn, home) = setup();
    let paths = tapectl::config::TapectlPaths::new(home);
    paths.ensure_dirs().unwrap();

    tapectl::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();

    let gen_escrow = KeyCommands::Generate {
        tenant: None,
        alias: None,
        key_type: "primary".to_string(),
        description: None,
        escrow: true,
    };
    tapectl::cli::key::run(&conn, &paths, &gen_escrow, Globals::default()).unwrap();

    let (escrow_id, escrow_pubkey_before): (i64, String) = conn
        .query_row(
            "SELECT id, public_key FROM encryption_keys WHERE is_escrow = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let op_id: i64 = conn
        .query_row("SELECT id FROM tenants WHERE name = 'op'", [], |r| r.get(0))
        .unwrap();

    let rotate = KeyCommands::Rotate {
        tenant: "op".to_string(),
    };
    tapectl::cli::key::run(&conn, &paths, &rotate, Globals::default()).unwrap();

    let (escrow_active, escrow_pubkey_after): (bool, String) = conn
        .query_row(
            "SELECT is_active, public_key FROM encryption_keys WHERE id = ?1",
            [escrow_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(escrow_active, "rotate must never deactivate the escrow row");
    assert_eq!(
        escrow_pubkey_after, escrow_pubkey_before,
        "escrow row must be byte-for-byte untouched by rotation"
    );

    // Meanwhile the operator's own (non-escrow) primary+backup pair WAS
    // rotated: the original 2 deactivated, a fresh 2 active.
    let deactivated_normal: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM encryption_keys
             WHERE tenant_id = ?1 AND is_escrow = 0 AND is_active = 0",
            [op_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        deactivated_normal, 2,
        "operator's original primary+backup should be deactivated by rotation"
    );
    let active_normal: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM encryption_keys
             WHERE tenant_id = ?1 AND is_escrow = 0 AND is_active = 1",
            [op_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        active_normal, 2,
        "operator should have a fresh active primary+backup pair"
    );
}

#[test]
fn second_escrow_registration_refuses() {
    use tapectl::cli::key::KeyCommands;
    let (_tmp, conn, home) = setup();
    let paths = tapectl::config::TapectlPaths::new(home);
    paths.ensure_dirs().unwrap();

    tapectl::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();

    let gen_escrow = KeyCommands::Generate {
        tenant: None,
        alias: None,
        key_type: "primary".to_string(),
        description: None,
        escrow: true,
    };
    tapectl::cli::key::run(&conn, &paths, &gen_escrow, Globals::default()).unwrap();

    let err = tapectl::cli::key::run(&conn, &paths, &gen_escrow, Globals::default()).unwrap_err();
    assert!(
        format!("{err}").contains("already registered"),
        "expected an already-registered refusal, got: {err}"
    );

    let escrow_count = || -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM encryption_keys WHERE is_escrow = 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(escrow_count(), 1, "must still be exactly one escrow row");

    // `key import --escrow` must refuse under the same rule, even with a
    // syntactically valid, freshly-generated public key.
    let fresh_pub = age::pq::Identity::generate().to_public().to_string();
    let import = KeyCommands::Import {
        tenant: None,
        alias: None,
        path: fresh_pub,
        key_type: "primary".to_string(),
        escrow: true,
        reactivate: false,
    };
    let err2 = tapectl::cli::key::run(&conn, &paths, &import, Globals::default()).unwrap_err();
    assert!(
        format!("{err2}").contains("already registered"),
        "expected an already-registered refusal, got: {err2}"
    );
    assert_eq!(
        escrow_count(),
        1,
        "still exactly one escrow row after the import refusal too"
    );
}

// ── Tenant Reassignment Test ──

/// `tenant reassign alice --to bob` moves every unit of `alice`, and only
/// hers, to `bob`; its dry run counts them and moves nothing. Driven through
/// `tapectl::cli::tenant::run`, as the command runs it.
#[test]
fn test_tenant_reassignment() {
    use tapectl::cli::tenant::TenantCommands;

    let (_tmp, conn, home) = setup();
    let paths = tapectl::config::TapectlPaths::new(home);
    for name in ["alice", "bob", "carol"] {
        tapectl::db::queries::insert_tenant(&conn, name, None, false).unwrap();
    }
    let id = |name: &str| tapectl::tenant::require_tenant(&conn, name).unwrap().id;
    for (uuid, unit, tenant) in [
        ("u1", "data1", "alice"),
        ("u2", "data2", "alice"),
        ("u3", "data3", "carol"),
    ] {
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
            rusqlite::params![uuid, unit, id(tenant)],
        )
        .unwrap();
    }
    let units_of = |name: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM units WHERE tenant_id = ?1",
            [id(name)],
            |r| r.get(0),
        )
        .unwrap()
    };
    let counts = || (units_of("alice"), units_of("bob"), units_of("carol"));

    let reassign = TenantCommands::Reassign {
        source: "alice".to_string(),
        to: "bob".to_string(),
    };
    tapectl::cli::tenant::run(
        &conn,
        &paths,
        &reassign,
        Globals {
            dry_run: true,
            ..Globals::default()
        },
    )
    .unwrap();
    assert_eq!(counts(), (2, 0, 1), "a dry run moves nothing");

    tapectl::cli::tenant::run(&conn, &paths, &reassign, Globals::default()).unwrap();
    assert_eq!(
        counts(),
        (0, 2, 1),
        "alice's two units are bob's; carol's stays hers"
    );
}

// ── Import Volume Test ──

/// `volume import` records a tape this catalog has never seen: its label,
/// the canonical generation, the generation's capacity when none is given,
/// and the operator's notes. Its dry run records nothing. Driven through
/// `volume_import` (`cli::volume::import`, reached here by its
/// `cli::volume` path), which `volume import` calls.
#[test]
fn test_import_volume() {
    use rusqlite::OptionalExtension;
    let (_tmp, conn, _home) = setup();
    let config = tapectl::config::Config::default();
    let import = |dry_run: bool| {
        tapectl::cli::volume::volume_import(
            &conn,
            &config,
            "IMPORTED-001",
            "lto6",
            None,
            None,
            Some("Pre-existing tape"),
            Globals {
                dry_run,
                ..Globals::default()
            },
        )
    };
    let row = || {
        conn.query_row(
            "SELECT media_type, capacity_bytes, status, notes FROM volumes
             WHERE label = 'IMPORTED-001'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .unwrap()
    };

    import(true).unwrap();
    assert_eq!(row(), None, "a dry run records nothing");

    import(false).unwrap();
    assert_eq!(
        row(),
        Some((
            "LTO-6".to_string(),
            tapectl::media::Generation::Lto6.native_capacity_bytes() as i64,
            "active".to_string(),
            Some("Pre-existing tape".to_string()),
        ))
    );
}

// ── Schema rules, continued ──

#[test]
fn schema_volume_label_is_unique() {
    let (_tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
         VALUES ('TAPE001', 'lto', 'lto6', 2500000000000, 'initialized')",
        [],
    )
    .unwrap();

    assert_refused_by(
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('TAPE001', 'lto', 'lto6', 2500000000000, 'initialized')",
            [],
        ),
        "UNIQUE",
        "volumes.label",
    );

    // Positive control: another label goes in.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
         VALUES ('TAPE002', 'lto', 'lto6', 2500000000000, 'initialized')",
        [],
    )
    .unwrap();
}

#[test]
fn schema_cartridge_barcode_is_unique() {
    let (_tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
         VALUES ('BC0001', 'LTO-6', 2500000000000)",
        [],
    )
    .unwrap();

    assert_refused_by(
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
             VALUES ('BC0001', 'LTO-6', 2500000000000)",
            [],
        ),
        "UNIQUE",
        "cartridges.barcode",
    );

    // Positive control: another barcode goes in.
    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
         VALUES ('BC0002', 'LTO-6', 2500000000000)",
        [],
    )
    .unwrap();
}

/// The cartridge status CHECK. (The snapshot, volume and unit status CHECKs
/// are pinned by `*_statuses_equal_the_live_check` in `src/cli/`; no such
/// pin reads the cartridge one.)
#[test]
fn schema_cartridge_status_is_checked() {
    let (_tmp, conn, _home) = setup();

    assert_refused_by(
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES ('BC0002', 'LTO-6', 2500000000000, 'not_a_status')",
            [],
        ),
        "CHECK",
        "",
    );

    // Positive control: every status the schema names goes in.
    for (i, status) in ["available", "in_use", "pending_erase", "retired_permanent"]
        .iter()
        .enumerate()
    {
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES (?1, 'LTO-6', 2500000000000, ?2)",
            rusqlite::params![format!("OK{i}"), status],
        )
        .unwrap_or_else(|e| panic!("status {status:?} must be accepted: {e}"));
    }
}

/// A tenant, a unit and a version 1 snapshot of it, by hand, for the schema
/// tests below that need a real referent. Returns the snapshot's id.
fn seed_snapshot(conn: &Connection) -> i64 {
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'u', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let uid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp')",
        [uid],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// `stage_sets.snapshot_id` is a foreign key. The refused row carries every
/// NOT NULL column (`slice_size` included), so the refusal is the key's.
#[test]
fn schema_stage_set_snapshot_id_is_a_foreign_key() {
    let (_tmp, conn, _home) = setup();

    assert_refused_by(
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size)
             VALUES (99999, 'staging', 104857600)",
            [],
        ),
        "FOREIGN KEY",
        "",
    );

    // Positive control: the same row, naming a snapshot that exists.
    let snap = seed_snapshot(&conn);
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size)
         VALUES (?1, 'staging', 104857600)",
        [snap],
    )
    .unwrap();
}

// ── Catalog search and lookups ──

/// `catalog search` splits its pattern on non-alphanumerics and matches every
/// token, ANDed, as a PREFIX of a word in a path of each unit's newest
/// version: `season episode` finds `season1/episode01.mkv`, whose words
/// `season1` and `episode01` it only begins. Driven through the binary
/// (`--json catalog search`), the search's only public entry point.
#[test]
fn catalog_search_prefix_matches_every_token_of_a_path() {
    let (_tmp, conn, home) = setup();
    let snap_id = seed_snapshot(&conn);
    for path in [
        "season1/episode01.mkv",
        "season1/episode02.mkv",
        "other.txt",
    ] {
        tapectl::db::files::fixture::insert(&conn, snap_id, path, 1000, "regular", None);
    }
    // The subprocess opens the same catalog (as in
    // test_db_backup_json_reports_whether_keys_were_included).
    drop(conn);

    let search = |pattern: &str| -> Vec<String> {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args([
                "--home",
                home.to_str().unwrap(),
                "--config",
                home.join("config.toml").to_str().unwrap(),
                "--json",
                "catalog",
                "search",
                pattern,
            ])
            .output()
            .expect("failed to run the tapectl binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "catalog search {pattern:?}: {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits: serde_json::Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("stdout was not JSON ({e}): {stdout:?}"));
        hits.as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap().to_string())
            .collect()
    };
    let episodes = ["season1/episode01.mkv", "season1/episode02.mkv"];

    assert_eq!(search("season episode"), episodes, "two prefix tokens");
    assert_eq!(search("episode"), episodes, "one prefix token");
    assert_eq!(
        search("season1/episode02"),
        ["season1/episode02.mkv"],
        "a path as typed is split into its tokens"
    );
    assert_eq!(search("other"), ["other.txt"]);
    assert!(
        search("season other").is_empty(),
        "every token must match the same path (AND, not OR)"
    );
    assert!(search("pisode").is_empty(), "a prefix, not a substring");
}

/// The catalog's lookups by name answer `None` for a name it does not hold,
/// never an error, and `require_tenant` turns that `None` into a refusal
/// naming it. The positive control: each answers `Some` for a name it holds,
/// so a lookup that found nothing at all cannot pass.
#[test]
fn test_nonexistent_lookups_return_none() {
    use tapectl::db::queries;
    let (_tmp, conn, _home) = setup();

    assert!(queries::get_tenant_by_name(&conn, "ghost")
        .unwrap()
        .is_none());
    assert!(queries::get_unit_by_name(&conn, "ghost").unwrap().is_none());
    assert!(queries::get_archive_set_id_by_name(&conn, "ghost")
        .unwrap()
        .is_none());
    assert!(queries::find_cartridge(&conn, "GHOST").unwrap().is_none());
    let err = tapectl::tenant::require_tenant(&conn, "ghost").unwrap_err();
    assert!(err.to_string().contains("ghost"), "{err}");

    seed_snapshot(&conn); // tenant `op`, unit `u`
    conn.execute(
        "INSERT INTO archive_sets (name, min_copies) VALUES ('cold', 2)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
         VALUES ('BC0001', 'LTO-6', 2500000000000)",
        [],
    )
    .unwrap();
    assert_eq!(
        queries::get_tenant_by_name(&conn, "op")
            .unwrap()
            .unwrap()
            .name,
        "op"
    );
    assert_eq!(
        queries::get_unit_by_name(&conn, "u").unwrap().unwrap().name,
        "u"
    );
    assert!(queries::get_archive_set_id_by_name(&conn, "cold")
        .unwrap()
        .is_some());
    assert!(queries::find_cartridge(&conn, "BC0001").unwrap().is_some());
    assert_eq!(
        tapectl::tenant::require_tenant(&conn, "op").unwrap().name,
        "op"
    );
}

// ── Schema rules, continued ──

/// `writes.volume_id` and `writes.stage_set_id` are each a foreign key. Each
/// refused row carries every NOT NULL column (`snapshot_id` included) and
/// leaves only one referent missing, so each refusal is that key's.
#[test]
fn schema_write_volume_id_and_stage_set_id_are_foreign_keys() {
    let (_tmp, conn, _home) = setup();

    let snap = seed_snapshot(&conn);
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap],
    )
    .unwrap();
    let ss = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
         VALUES ('TAPE001', 'lto', 'lto6', 2500000000000, 'active')",
        [],
    )
    .unwrap();
    let vol = conn.last_insert_rowid();

    let insert = |volume_id: i64, stage_set_id: i64| {
        conn.execute(
            "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
             VALUES (?1, ?2, ?3, 'planned')",
            rusqlite::params![volume_id, stage_set_id, snap],
        )
    };
    assert_refused_by(insert(99999, ss), "FOREIGN KEY", "");
    assert_refused_by(insert(vol, 99999), "FOREIGN KEY", "");

    // Positive control: both referents exist.
    insert(vol, ss).unwrap();
}

#[test]
fn schema_slice_number_is_unique_within_its_stage_set() {
    let (_tmp, conn, _home) = setup();

    let snap = seed_snapshot(&conn);
    let stage_set = || -> i64 {
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
            [snap],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let (ss, other_ss) = (stage_set(), stage_set());
    let slice = |stage_set_id: i64, number: i64| {
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, ?2, 100, 100, 'a', 'b')",
            rusqlite::params![stage_set_id, number],
        )
    };

    slice(ss, 0).unwrap();
    assert_refused_by(
        slice(ss, 0),
        "UNIQUE",
        "stage_slices.stage_set_id, stage_slices.slice_number",
    );

    // Positive controls: the next number in the same set, and the same
    // number in another set.
    slice(ss, 1).unwrap();
    slice(other_ss, 0).unwrap();
}

// ── Audit Trail Tests (Phase 4) ──

fn seed_unit(conn: &Connection) -> i64 {
    conn.execute(
        "INSERT INTO tenants (name, description, is_operator, status)
         VALUES ('t1', '', 0, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (tenant_id, uuid, name, current_path, status)
         VALUES (?1, 'uuid-u1', 'u1', '/tmp/u1', 'active')",
        [tid],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn test_audit_unit_rename_logs_field_change() {
    let (_tmp, conn, _home) = setup();
    let unit_id = seed_unit(&conn);

    tapectl::db::queries::update_unit_name(&conn, unit_id, "u1-renamed").unwrap();

    let (action, field, old, new): (String, String, Option<String>, String) = conn
        .query_row(
            "SELECT action, field, old_value, new_value FROM events
             WHERE entity_type='unit' AND entity_id=?1 AND action='rename'",
            [unit_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(action, "rename");
    assert_eq!(field, "name");
    assert_eq!(old.as_deref(), Some("u1"));
    assert_eq!(new, "u1-renamed");
}

#[test]
fn test_audit_unit_path_change_logs_field_change() {
    let (_tmp, conn, _home) = setup();
    let unit_id = seed_unit(&conn);

    tapectl::db::queries::update_unit_path(&conn, unit_id, "/tmp/u1-new").unwrap();

    let (field, old, new): (String, Option<String>, String) = conn
        .query_row(
            "SELECT field, old_value, new_value FROM events
             WHERE entity_type='unit' AND entity_id=?1 AND action='path_change'",
            [unit_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(field, "current_path");
    assert_eq!(old.as_deref(), Some("/tmp/u1"));
    assert_eq!(new, "/tmp/u1-new");

    // path history table should also have the new row
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM unit_path_history WHERE unit_id = ?1",
            [unit_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn test_audit_crash_recovery_logs_system_event() {
    // Use tapectl::db::open to run migrations, then seed orphaned rows, then
    // re-open to trigger the recovery sweep.
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("tapectl.db");
    let conn = tapectl::db::open(&db_path).unwrap();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('V1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
        [],
    ).unwrap();
    let vid = conn.last_insert_rowid();
    let unit_id = seed_unit(&conn);
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
         VALUES (?1, 1, 'created', '/tmp/u1', 0, 0)",
        [unit_id],
    )
    .unwrap();
    let sid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size)
         VALUES (?1, 'staging', 524288)",
        [sid],
    )
    .unwrap();
    let ssid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
         VALUES (?1, ?2, ?3, 'in_progress')",
        [vid, ssid, sid],
    )
    .unwrap();
    drop(conn);

    // Re-open via the lib entry point so recover_orphaned_sessions runs.
    let conn = tapectl::db::open(&db_path).unwrap();

    let write_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events
             WHERE entity_type='system' AND action='crash_recovery'
               AND field='writes.status'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(write_events, 1);

    let stage_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events
             WHERE entity_type='system' AND action='crash_recovery'
               AND field='stage_sets.status'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stage_events, 1);
}

// ── Export (H11 regression, #37) ──

/// With two stage sets staged for the same unit, `export_unit` must select
/// exactly ONE (the latest) — never interleave slices from both, which would
/// produce duplicate slice numbers and an ambiguous, unrestorable directory.
#[test]
fn test_export_selects_single_stage_set() {
    use sha2::{Digest, Sha256};
    let (tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let uid = conn.last_insert_rowid();

    // Two staged stage sets: v1 (older) and v2 (newer), each with two slices,
    // with real files on disk so the copy succeeds.
    let staging = tmp.path().join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mk_stage_set = |version: i64, tag: &str| -> i64 {
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, ?2, 'full', 'current', '/tmp')",
            rusqlite::params![uid, version],
        )
        .unwrap();
        let snap = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
            [snap],
        )
        .unwrap();
        let ss = conn.last_insert_rowid();
        for num in 1..=2i64 {
            let fname = format!("{tag}_v{version}.{num}.tar.age");
            let path = staging.join(&fname);
            let bytes = format!("{tag}-slice-{num}").into_bytes();
            std::fs::write(&path, &bytes).unwrap();
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let sha = format!("{:x}", hasher.finalize());
            conn.execute(
                "INSERT INTO stage_slices
                    (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted, staging_path)
                 VALUES (?1, ?2, 100, ?3, 'p', ?4, ?5)",
                rusqlite::params![ss, num, bytes.len() as i64, sha, path.to_string_lossy()],
            )
            .unwrap();
        }
        ss
    };
    mk_stage_set(1, "old");
    let ss2 = mk_stage_set(2, "new");

    let dest = tmp.path().join("export-out");
    tapectl::cli::export::export_unit(&conn, "unit1", dest.to_str().unwrap(), Globals::default())
        .unwrap();

    let manifest = std::fs::read_to_string(dest.join("MANIFEST.toml")).unwrap();
    let parsed: toml::Value = manifest.parse().expect("MANIFEST.toml must be valid TOML");
    let export = parsed.get("export").unwrap();

    // Exactly the latest stage set (v2), exactly its two slices — not four.
    assert_eq!(
        export.get("snapshot_version").unwrap().as_integer(),
        Some(2)
    );
    assert_eq!(export.get("stage_set_id").unwrap().as_integer(), Some(ss2));
    assert_eq!(export.get("total_slices").unwrap().as_integer(), Some(2));

    let slices = parsed.get("slices").unwrap().as_array().unwrap();
    assert_eq!(
        slices.len(),
        2,
        "must export one stage set's slices, not both"
    );
    let nums: Vec<i64> = slices
        .iter()
        .map(|s| s.get("number").unwrap().as_integer().unwrap())
        .collect();
    assert_eq!(nums, vec![1, 2], "no duplicate slice numbers");

    // Only the v2 files were copied; no old_* files leaked in.
    let copied: Vec<String> = std::fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tar.age"))
        .collect();
    assert_eq!(copied.len(), 2);
    // Named by number in the stage set's base name (ADR-0012 item 352, Q58),
    // not by the staging file: set 2 of unit "u1" at version 2.
    assert!(
        copied.iter().all(|n| n.starts_with("u1_v2_s2.")),
        "leaked old stage set: {copied:?}"
    );
    assert!(
        copied.iter().all(|n| !n.starts_with("u1_v1_s1.")),
        "leaked old stage set: {copied:?}"
    );
    assert!(dest.join("u1_v2_s2.2.tar.age").exists());

    // The RECOVERY.md verification recipe (#29) must actually work: run the
    // exact `sha256sum -c SHA256SUMS` step an heir would, in the export dir.
    let sums = dest.join("SHA256SUMS");
    assert!(sums.exists(), "SHA256SUMS must be written");
    let status = std::process::Command::new("sha256sum")
        .arg("-c")
        .arg("SHA256SUMS")
        .current_dir(&dest)
        .status()
        .expect("run sha256sum -c");
    assert!(
        status.success(),
        "sha256sum -c SHA256SUMS must pass on the export"
    );

    let recovery = std::fs::read_to_string(dest.join("RECOVERY.md")).unwrap();
    assert!(recovery.contains("sha256sum -c SHA256SUMS"));
    assert!(
        recovery.contains("tar -x") && !recovery.to_lowercase().contains("dar"),
        "RECOVERY.md names tar, never dar: {recovery}"
    );
    assert!(
        !recovery.contains("ARCHIVE_BASE"),
        "placeholder leaked into RECOVERY.md"
    );
}

// ── Capacity gate (#28, #8 silent-bad-copy fix) ──

/// `volume_write` must refuse before writing when the staged data won't fit the
/// tape — the #8 dry-run showed the old path wrote past end-of-tape, reported
/// success, and left dead slices with the snapshot marked current.
/// Give stage set `ss` a one-member file table, as the write now requires
/// of every unit it carries (ADR-0012 item 265): these fixtures make their
/// stage sets by hand, with no tar stream, and test what comes after that
/// check (a capacity, a missing key).
fn give_file_table(conn: &Connection, ss: i64, slice_bytes: u64) {
    use tapectl::volume::filetable::{Kind, Row};
    let end = slice_bytes.div_ceil(512) * 512 + 512;
    let row = Row {
        kind: Kind::File,
        slice: 1,
        start: 0,
        end,
        size: end - 512,
        sha256: Some([1; 32]),
        path: "fixture.bin".to_string(),
        link: None,
    };
    tapectl::db::stage_files::insert(conn, ss, std::iter::once(Ok(row))).unwrap();
    conn.execute(
        "UPDATE stage_sets SET stream_bytes = ?1 WHERE id = ?2",
        rusqlite::params![end as i64, ss],
    )
    .unwrap();
}

#[test]
fn test_volume_write_refuses_over_capacity() {
    use tapectl::config::{Config, LtoBackendConfig, TapectlPaths};
    let (tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    // T8: volume_write now resolves tenant/operator keys (to assemble
    // BuildInputs) BEFORE the pre-flight validate that carries the capacity
    // check, so a keyless tenant/operator would refuse earlier than capacity
    // does — this fixture's tenant doubles as the operator, so one real key
    // covers both lookups and lets the flow reach the capacity gate this
    // test actually probes.
    let key = tapectl::crypto::keys::generate_keypair();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
         VALUES (?1, 'op-primary', ?2, ?3, 'primary', 1)",
        rusqlite::params![tid, key.fingerprint, key.public_key],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'big', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let uid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp')",
        [uid],
    )
    .unwrap();
    let snap = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap],
    )
    .unwrap();
    let ss = conn.last_insert_rowid();
    // One 5 MB encrypted slice, block-padded (512 KiB blocks) to exactly
    // 5,242,880 on-tape bytes. Combined with this fixture's fixed metadata
    // zones (ID thunk, front index, envelope(s), seal marker, ...) the full
    // Layout's real on-tape total for this exact fixture is 9,437,184 bytes
    // (confirmed empirically by running this test with the error message
    // printed — see the row/config figures below, chosen against that
    // number). That total does not depend on which capacity figure the code
    // reads, only on the entries themselves, so it stays a stable boundary
    // even though this test never asserts it directly.
    // A real slice file at its recorded size (sparse): `volume write`
    // refuses a staged set whose files are not on disk before anything
    // this test is about.
    let slice = tmp.path().join("slice.tar.age");
    std::fs::File::create(&slice)
        .unwrap()
        .set_len(5242880)
        .unwrap();
    conn.execute(
        "INSERT INTO stage_slices
            (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted, staging_path)
         VALUES (?1, 1, 5000000, 5242880, 'p', 'e', ?2)",
        rusqlite::params![ss, slice.to_string_lossy()],
    )
    .unwrap();
    give_file_table(&conn, ss, 5000000);

    // ADR-0010 decision 3: the ROW is what must gate this write, and config's
    // `capacity_override` must never be consulted after init. So the two
    // figures below are deliberately far apart AND straddle the fixture's
    // real on-tape total (9,437,184 bytes, see above) from opposite sides:
    //   - the row's capacity_bytes (4 MiB = 4,194,304) is BELOW that total,
    //     so reading the row correctly refuses the write.
    //   - config's capacity_override (50 MiB = 52,428,800) is FAR ABOVE it,
    //     so a regression that reads config instead would see the data as
    //     comfortably fitting and would not refuse for capacity at all.
    // A regression therefore cannot merely cite a different number in the
    // same refusal — it silently accepts data that must be rejected, which
    // is exactly the "no refusal at all" failure mode this test exists to
    // catch (issue #188; the confirmed failure text from the negative-control
    // experiment that proved this is in this change's commit message).
    const ROW_CAPACITY_BYTES: i64 = 4_194_304;
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-CAP', 'lto', 'p', 'LTO-6', ?1, 'initialized')",
        [ROW_CAPACITY_BYTES],
    )
    .unwrap();

    let mut config = Config::default();
    config.backends.lto.push(LtoBackendConfig {
        name: "p".into(),
        device_tape: "/dev/null".into(),
        device_sg: "/dev/null".into(),
        // Must be able to write L6-CAP's own LTO-6 media (issue #166:
        // volume_write now checks this before the pre-write validate this
        // test is aimed at) — an unrelated mismatch here would refuse
        // earlier, for the wrong reason.
        generation: "LTO-6".into(),
        capacity_override: Some("50M".into()),
        fill_ceiling: 1.0,
        enospc_buffer: "0".into(),
        post_warning_bytes: None,
    });
    // build() materializes the Layout's generated zones under
    // config.staging.directory before validate ever runs. `Config::default()`
    // names `<default home>/staging` (issue #140), which this test has never
    // created, so point it at this test's own tmp dir.
    config.staging.directory = tmp.path().join("staging").to_string_lossy().to_string();
    let paths = TapectlPaths::new(tmp.path().to_path_buf());

    // The pre-flight validate (which carries the capacity check) runs before
    // the store is opened, so the bogus device is never touched.
    let err = tapectl::volume::write::volume_write(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::WriteRequest::new(
            "L6-CAP",
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false, // --full-confirm
                assume_yes: true,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/dev/null", 512 * 1024),
    )
    .unwrap_err();
    let msg = format!("{err}");
    // Item 289 (D20): a write is never refused for the staged sets not all
    // fitting; with not one slice fitting under the volume's ceiling it has
    // nothing to put on the tape, says so, and writes nothing.
    assert!(
        msg.contains("no staged slice fits within the fill ceiling")
            && msg.contains("would put nothing on it"),
        "expected the nothing-fits refusal, got: {msg}"
    );
    // The ROW's figure gated it: config's 50M would have taken the slice
    // (this refusal is the "no refusal at all" failure mode's positive
    // control, issue #188 / ADR-0010 decision 3).
    assert!(
        !msg.contains("52428800"),
        "refusal must never name config's capacity_override figure, got: {msg}"
    );

    // Nothing was written: no write rows, volume still 'initialized'.
    let writes: i64 = conn
        .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(writes, 0, "capacity refusal must not create write records");
}

/// Issue #391: the fill ceiling binds. The same fixture as
/// `test_volume_write_refuses_over_capacity` (a layout of 9,961,472 bytes on
/// tape), on a volume of 10,200,000 bytes: it fits at a 100% ceiling and not
/// at the default 97% (9,894,000). The default refuses, naming the
/// ceiling; `--fill-ceiling` (`Config::with_fill_ceiling`, what the flag
/// applies) clears the capacity check for the same write — which is then
/// refused for other reasons this fixture leaves (no escrow), never capacity.
#[test]
fn test_volume_write_refuses_above_the_fill_ceiling_and_the_override_lifts_it() {
    use tapectl::config::{Config, LtoBackendConfig, TapectlPaths};
    let (tmp, conn, _home) = setup();
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    let key = tapectl::crypto::keys::generate_keypair();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
         VALUES (?1, 'op-primary', ?2, ?3, 'primary', 1)",
        rusqlite::params![tid, key.fingerprint, key.public_key],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'big', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let uid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp')",
        [uid],
    )
    .unwrap();
    let snap = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap],
    )
    .unwrap();
    let ss = conn.last_insert_rowid();
    let slice = tmp.path().join("slice.tar.age");
    std::fs::File::create(&slice)
        .unwrap()
        .set_len(5242880)
        .unwrap();
    conn.execute(
        "INSERT INTO stage_slices
            (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted, staging_path)
         VALUES (?1, 1, 5000000, 5242880, 'p', 'e', ?2)",
        rusqlite::params![ss, slice.to_string_lossy()],
    )
    .unwrap();
    give_file_table(&conn, ss, 5000000);
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-CEIL', 'lto', 'p', 'LTO-6', 10200000, 'initialized')",
        [],
    )
    .unwrap();

    let mut config = Config::default();
    config.backends.lto.push(LtoBackendConfig {
        name: "p".into(),
        device_tape: "/dev/null".into(),
        device_sg: "/dev/null".into(),
        generation: "LTO-6".into(),
        capacity_override: None,
        fill_ceiling: tapectl::config::DEFAULT_FILL_CEILING,
        enospc_buffer: "0".into(),
        post_warning_bytes: None,
    });
    config.staging.directory = tmp.path().join("staging").to_string_lossy().to_string();
    let paths = TapectlPaths::new(tmp.path().to_path_buf());
    let write = |config: &Config| {
        tapectl::volume::write::volume_write(
            &conn,
            &paths,
            config,
            tapectl::volume::write::WriteRequest::new(
                "L6-CEIL",
                tapectl::volume::write::WriteFlags {
                    force: false,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    full_confirm: false,
                    assume_yes: true,
                },
            ),
            tapectl::volume::write::WriteDrive::device("/dev/null", 512 * 1024),
        )
        .unwrap_err()
        .to_string()
    };

    let refused = write(&config);
    assert!(
        refused.contains("no staged slice fits within the fill ceiling"),
        "the default 97% ceiling leaves no slice a place that fits only at 100%: {refused}"
    );

    // Positive control: the override lifts the ceiling for this write, and
    // the same write gets past the capacity gate.
    let past = write(&config.with_fill_ceiling(Some(1.0)));
    assert!(
        !past.contains("no staged slice fits"),
        "at a 100% ceiling the slice fits; no nothing-fits refusal may remain: {past}"
    );
}

/// T8: `volume_write` refuses fast (before touching the device or calling
/// `ValidatedLayout::plan`) when this volume already has a non-terminal
/// `writes` row — this is what turns what would otherwise be a raw
/// `UNIQUE(stage_set_id, volume_id)` constraint violation into a clear,
/// actionable error (automatic cross-process resume is not wired; see the
/// T8 report).
#[test]
fn test_volume_write_refuses_when_an_unresolved_write_session_already_exists() {
    use tapectl::config::{Config, LtoBackendConfig, TapectlPaths};
    let (tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let uid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'staged', '/tmp')",
        [uid],
    )
    .unwrap();
    let snap = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap],
    )
    .unwrap();
    let ss = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-BUSY', 'lto', 'p', 'LTO-6', 2_500_000_000_000, 'initialized')",
        [],
    )
    .unwrap();
    let vol_id = conn.last_insert_rowid();

    // Simulate a prior attempt left interrupted (e.g. SIGINT, or a crash
    // swept by `recover_orphaned_sessions`).
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'interrupted')",
        rusqlite::params![ss, snap, vol_id],
    )
    .unwrap();

    let mut config = Config::default();
    config.backends.lto.push(LtoBackendConfig {
        name: "p".into(),
        device_tape: "/dev/null".into(),
        device_sg: "/dev/null".into(),
        generation: "LTO-8".into(),
        capacity_override: Some("2500G".into()),
        fill_ceiling: 1.0,
        enospc_buffer: "0".into(),
        post_warning_bytes: None,
    });
    config.staging.directory = tmp.path().join("staging").to_string_lossy().to_string();
    let paths = TapectlPaths::new(tmp.path().to_path_buf());

    let err = tapectl::volume::write::volume_write(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::WriteRequest::new(
            "L6-BUSY",
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false, // --full-confirm
                assume_yes: true,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/dev/null", 512 * 1024),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("unresolved write session"),
        "expected a clear refusal naming the unresolved session, got: {msg}"
    );

    // Refused before ever calling plan(): still exactly the one pre-existing
    // writes row, not a second one.
    let writes: i64 = conn
        .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(writes, 1, "the guard must not insert a second writes row");
}

/// T8: a tenant with staged data but no active encryption key must refuse
/// clearly (naming the tenant) before `build()` ever attempts to encrypt an
/// envelope to an empty recipient list.
#[test]
fn test_volume_write_refuses_when_a_tenant_has_no_active_key() {
    use tapectl::config::{Config, LtoBackendConfig, TapectlPaths};
    let (tmp, conn, _home) = setup();

    // Operator, WITH a key.
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('operator', 1, 'active')",
        [],
    )
    .unwrap();
    let op_id = conn.last_insert_rowid();
    let op_key = tapectl::crypto::keys::generate_keypair();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
         VALUES (?1, 'op-primary', ?2, ?3, 'primary', 1)",
        rusqlite::params![op_id, op_key.fingerprint, op_key.public_key],
    )
    .unwrap();

    // Content tenant, deliberately WITHOUT any key.
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('keyless', 0, 'active')",
        [],
    )
    .unwrap();
    let tenant_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
        [tenant_id],
    )
    .unwrap();
    let uid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'staged', '/tmp')",
        [uid],
    )
    .unwrap();
    let snap = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap],
    )
    .unwrap();
    let ss = conn.last_insert_rowid();
    // A real slice file at its recorded size (sparse): `volume write`
    // refuses a staged set whose files are not on disk before anything
    // this test is about.
    let slice = tmp.path().join("slice.tar.age");
    std::fs::File::create(&slice).unwrap().set_len(110).unwrap();
    conn.execute(
        "INSERT INTO stage_slices
            (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted, staging_path)
         VALUES (?1, 1, 100, 110, 'p', 'e', ?2)",
        rusqlite::params![ss, slice.to_string_lossy()],
    )
    .unwrap();
    give_file_table(&conn, ss, 100);

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-NOKEY', 'lto', 'p', 'LTO-6', 2_500_000_000_000, 'initialized')",
        [],
    )
    .unwrap();

    let mut config = Config::default();
    config.backends.lto.push(LtoBackendConfig {
        name: "p".into(),
        device_tape: "/dev/null".into(),
        device_sg: "/dev/null".into(),
        generation: "LTO-8".into(),
        capacity_override: Some("2500G".into()),
        fill_ceiling: 1.0,
        enospc_buffer: "0".into(),
        post_warning_bytes: None,
    });
    config.staging.directory = tmp.path().join("staging").to_string_lossy().to_string();
    let paths = TapectlPaths::new(tmp.path().to_path_buf());

    let err = tapectl::volume::write::volume_write(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::WriteRequest::new(
            "L6-NOKEY",
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false, // --full-confirm
                assume_yes: true,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/dev/null", 512 * 1024),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("keyless") && msg.contains("no active key"),
        "expected a refusal naming the keyless tenant, got: {msg}"
    );

    let writes: i64 = conn
        .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        writes, 0,
        "a keyless-tenant refusal must not create write records"
    );
}

// ── Tracing subscriber tests (issue #45/H10) ──
//
// Every other test in this file calls library functions directly
// (`tapectl::cli::...::run`, `tapectl::db::open`, ...) and never goes
// through `fn main()` in src/main.rs — so none of them exercise the
// global tracing subscriber `main()` installs. Proving "warnings land on
// stderr, not stdout" requires observing a real OS-level stream split,
// which only exists once a real process has been spawned. This is
// therefore the one test in the suite that spawns the compiled `tapectl`
// binary itself, via Cargo's CARGO_BIN_EXE_<name> mechanism.

/// Proves the subscriber installed in `main()` (src/main.rs `init_tracing`)
/// writes to stderr and not stdout.
///
/// Trigger: `unit discover` against a `discovery.watch_roots` entry that
/// does not exist on disk hits the pre-existing warn! in
/// `src/unit/discovery.rs` ("watch root does not exist, skipping") with no
/// tar/tape/staging setup required. Run with `--json`: the JSON branch of
/// `unit discover` (src/cli/unit.rs) deliberately omits `skipped_roots`, so
/// stdout is clean of the warning text *by construction* — this test would
/// catch a subscriber regression (e.g. dropping `.with_writer(stderr)`, or
/// its removal) that leaks the line onto stdout, corrupting every --json
/// consumer (the real-world case: `scripts/mhvtl-verify-gate.sh` pipes
/// `volume verify --json` through `tee` then parses the file).
///
/// What this does NOT prove: it does not exercise `volume verify`/`db
/// fsck` themselves (neither currently logs via `tracing`), and it runs at
/// default verbosity only (no `--verbose` case). It proves the specific,
/// load-bearing property this ticket is about: the installed subscriber's
/// writer is stderr, not stdout, for at least one real warn! call site,
/// observed as a real process's real stdout/stderr file descriptors.
#[test]
fn test_tracing_warning_goes_to_stderr_not_stdout() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_path_buf();
    let db_path = home.join("tapectl.db");
    let config_path = home.join("config.toml");
    std::fs::create_dir_all(home.join("keys")).unwrap();

    let bogus_root = home.join("does-not-exist-watch-root");
    let bogus_root_str = bogus_root.to_string_lossy();
    // Inside the TempDir, not a shared /tmp path (issue #111).
    let staging_dir = home.join("staging");
    std::fs::create_dir_all(&staging_dir).unwrap();
    let staging_str = staging_dir.display().to_string();
    assert!(
        !bogus_root.exists(),
        "test fixture bug: bogus watch root must not exist"
    );

    std::fs::write(
        &config_path,
        format!(
            r#"
[tar]
binary = "tar"

[staging]
directory = "{staging_str}"

[defaults]
slice_size = "100M"
compression = "none"
checksum_mode = "mtime_size"
encrypt = true
preserve_xattrs = true
preserve_acls = true
min_copies = 2
min_locations = 2

[discovery]
watch_roots = ["{bogus_root_str}"]
"#
        ),
    )
    .unwrap();

    // Create the schema the same way `tapectl init` would (real migration
    // path via tapectl::db::open, same as `setup()` above), then drop the
    // connection before the subprocess opens the same file — no WAL lock
    // contention between the two processes.
    {
        let _conn = tapectl_test_db(&db_path);
    }

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            // --home, not bare --config (issue #109): --config alone still
            // relocates the whole home to the file's parent, but that is the
            // deprecated warning path. Say what we mean.
            "--home",
            home.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--json",
            "unit",
            "discover",
        ])
        .output()
        .expect("failed to run the tapectl binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "unit discover should exit 0 on a merely-missing watch root \
         (advisory, not fatal); stdout: {stdout:?}, stderr: {stderr:?}"
    );

    // stdout: valid, uncorrupted JSON. This is the exact property a
    // --json consumer depends on.
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout was not valid JSON ({e}): {stdout:?}"));
    assert!(
        parsed.get("created").is_some(),
        "unexpected JSON shape on stdout: {parsed}"
    );
    assert!(
        !stdout.contains("watch root"),
        "warning text leaked onto stdout, corrupting --json output: {stdout:?}"
    );

    // stderr: the tracing::warn! from src/unit/discovery.rs, emitted at
    // default (non-verbose) verbosity — proves both that WARN-level
    // surfaces without --verbose, and that it landed on stderr.
    assert!(
        stderr.contains("watch root does not exist"),
        "expected the discovery warning on stderr, got: {stderr:?}"
    );
}

/// Issue #40: `db backup` without `--include-keys` must not just silently
/// skip the keys — it must say so, somewhere an operator running with
/// `--json` can actually observe deterministically. A tracing log line is
/// easy to miss (and awkward to assert on: prose, a separate stream,
/// subject to log-level filtering); the `--json` stdout payload is the
/// contract a `--json` consumer actually depends on, so that's what this
/// test pins down — real subprocess, real CLI parsing, both flag states.
#[test]
fn test_db_backup_json_reports_whether_keys_were_included() {
    let (_tmp, conn, home) = setup();
    let config_path = home.join("config.toml");
    // The subprocess opens the same sqlite file — drop this connection
    // first so there's no WAL lock contention between the two processes
    // (same reasoning as test_tracing_warning_goes_to_stderr_not_stdout).
    drop(conn);

    let run_backup = |dest: &std::path::Path, include_keys: bool| -> serde_json::Value {
        let mut args = vec![
            "--home".to_string(),
            home.to_str().unwrap().to_string(),
            "--config".to_string(),
            config_path.to_str().unwrap().to_string(),
            "--json".to_string(),
            "db".to_string(),
            "backup".to_string(),
            dest.to_str().unwrap().to_string(),
        ];
        if include_keys {
            args.push("--include-keys".to_string());
        }

        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args(&args)
            .output()
            .expect("failed to run the tapectl binary");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "db backup should exit 0; stdout: {stdout:?}, stderr: {stderr:?}"
        );
        serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("stdout was not valid JSON ({e}): {stdout:?}"))
    };

    let without = run_backup(&home.join("backup-no-keys.db"), false);
    assert_eq!(
        without.get("keys_included"),
        Some(&serde_json::json!(false)),
        "without --include-keys, the JSON output must say keys were not \
         included, not just silently omit them: {without}"
    );

    let with = run_backup(&home.join("backup-with-keys.db"), true);
    assert_eq!(
        with.get("keys_included"),
        Some(&serde_json::json!(true)),
        "with --include-keys, the JSON output must confirm keys were \
         included: {with}"
    );
}

/// Issue #91 / ADR-0004: `volume retire`'s impact analysis must DISPLAY
/// evidence age wherever a destructive operation consumes copy coverage —
/// never gate, never require a flag.
///
/// Scenario: two units both have a copy on the volume being retired
/// (`L6-RETIRE`).
/// - `zero_copy_unit` has NO other copy anywhere, and its one version has
///   been RELEASED (`snapshots.status = 'reclaimable'`) -- so the ADR-0008
///   Tier-3 floor does not protect it (issue #147: the floor is defined by
///   what the act removes, and a released version is one the operator has
///   already given up). It is a Tier-2 at-risk unit and `--yes` waives it.
///   That `reclaimable` is load-bearing: with a `current` version here this
///   retirement would be REFUSED outright and no flag would reach it --
///   which `volume_retire_tier3_refuses_the_last_eligible_copy` below
///   proves against this same binary.
/// - `covered_unit` ALSO has a copy on a second, already-sealed volume
///   (`L6-OTHER`) whose only passing verification is far in the past.
///
/// This mixes the at-risk (Tier 2) and evidence-bearing (Tier 1) cases in
/// one retirement, which is deliberate: the evidence line must appear only
/// for the unit that still has coverage, and the naive "forgot to exclude
/// the retiring volume" bug would cite `L6-RETIRE` itself as the covered
/// unit's remaining evidence -- so the retiring volume's label must be
/// ABSENT from that unit's evidence.
#[test]
fn test_volume_retire_shows_coverage_evidence_age() {
    let (_tmp, conn, home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();

    // Two units.
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'zero_copy_unit', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let zero_unit_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u2', 'covered_unit', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let covered_unit_id = conn.last_insert_rowid();

    // Snapshots + stage sets, one per unit.
    // 'reclaimable', not 'current': see this test's header. A released
    // version is outside ADR-0008's Tier-3 floor, which is what keeps this
    // retirement at Tier 2 where `--yes` can waive it.
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'reclaimable', '/tmp/u1')",
        [zero_unit_id],
    )
    .unwrap();
    let zero_snap_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [zero_snap_id],
    )
    .unwrap();
    let zero_ss_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp/u2')",
        [covered_unit_id],
    )
    .unwrap();
    let covered_snap_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [covered_snap_id],
    )
    .unwrap();
    let covered_ss_id = conn.last_insert_rowid();

    // A second stage_set for covered_unit's copy on the OTHER volume.
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [covered_snap_id],
    )
    .unwrap();
    let covered_ss2_id = conn.last_insert_rowid();

    // Volumes: the one being retired, sealed, plus a second sealed volume
    // that still provides coverage.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-RETIRE', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
        [],
    )
    .unwrap();
    let retire_vol_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-OTHER', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
        [],
    )
    .unwrap();
    let other_vol_id = conn.last_insert_rowid();

    // A third, eligible-but-never-verified volume covering zero_copy_unit
    // would defeat the "zero copies" scenario, so it is NOT added there --
    // instead prove the never-verified rendering via a THIRD unit that has
    // its only other copy on a volume with no passed verification session
    // at all.
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u3', 'never_verified_unit', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let never_unit_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp/u3')",
        [never_unit_id],
    )
    .unwrap();
    let never_snap_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [never_snap_id],
    )
    .unwrap();
    let never_ss_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [never_snap_id],
    )
    .unwrap();
    let never_ss2_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-NEVER', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
        [],
    )
    .unwrap();
    let never_vol_id = conn.last_insert_rowid();

    // Writes: zero_copy_unit only on the retiring volume.
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![zero_ss_id, zero_snap_id, retire_vol_id],
    )
    .unwrap();

    // covered_unit: one write on the retiring volume, one on L6-OTHER.
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![covered_ss_id, covered_snap_id, retire_vol_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![covered_ss2_id, covered_snap_id, other_vol_id],
    )
    .unwrap();

    // never_verified_unit: one write on the retiring volume, one on
    // L6-NEVER (no verification session at all).
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![never_ss_id, never_snap_id, retire_vol_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![never_ss2_id, never_snap_id, never_vol_id],
    )
    .unwrap();

    // A passing verification session on L6-OTHER, far in the past.
    conn.execute(
        "INSERT INTO verification_sessions (volume_id, completed_at, outcome)
         VALUES (?1, '2011-08-01 00:00:00', 'passed')",
        [other_vol_id],
    )
    .unwrap();
    // A FAILED verification session on L6-NEVER -- must not count as
    // evidence (a failed session is not evidence).
    conn.execute(
        "INSERT INTO verification_sessions (volume_id, completed_at, outcome)
         VALUES (?1, '2026-01-01 00:00:00', 'failed')",
        [never_vol_id],
    )
    .unwrap();

    drop(conn); // release the connection before the subprocess opens the same file

    let config_path = home.join("config.toml");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            // --home, not bare --config (issue #109): --config alone still
            // relocates the whole home to the file's parent, but that is the
            // deprecated warning path. Say what we mean.
            "--home",
            home.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--json",
            "--yes",
            "volume",
            "retire",
            "L6-RETIRE",
        ])
        .output()
        .expect("failed to run the tapectl binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "volume retire --yes should exit 0 even with an at-risk unit present \
         (Tier 2, --yes waives it); stdout: {stdout:?}, stderr: {stderr:?}"
    );

    // Parse the WHOLE stdout as JSON -- a stray println! outside the
    // json_output branch is a real defect class here (issue #56).
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout was not valid JSON ({e}): {stdout:?}"));

    let affected = parsed["affected_units"]
        .as_array()
        .expect("affected_units must be an array");

    let covered = affected
        .iter()
        .find(|u| u["unit"] == "covered_unit")
        .expect("covered_unit must appear in affected_units");
    let covered_evidence = covered["evidence"]
        .as_array()
        .expect("covered_unit must carry an evidence array");
    assert_eq!(covered_evidence.len(), 1, "evidence: {covered_evidence:?}");
    assert_eq!(covered_evidence[0]["volume"], "L6-OTHER");
    assert!(
        !covered_evidence.iter().any(|e| e["volume"] == "L6-RETIRE"),
        "the retiring volume must never appear as a unit's own remaining \
         coverage evidence: {covered_evidence:?}"
    );
    let summary = covered["evidence_summary"]
        .as_str()
        .expect("covered_unit must carry a non-null evidence_summary");
    assert!(summary.contains("L6-OTHER"), "summary: {summary}");
    assert!(summary.contains("days ago"), "summary: {summary}");

    let never = affected
        .iter()
        .find(|u| u["unit"] == "never_verified_unit")
        .expect("never_verified_unit must appear in affected_units");
    let never_evidence = never["evidence"]
        .as_array()
        .expect("never_verified_unit must carry an evidence array");
    assert_eq!(never_evidence.len(), 1, "evidence: {never_evidence:?}");
    assert_eq!(never_evidence[0]["volume"], "L6-NEVER");
    assert!(
        never_evidence[0]["last_verified"].is_null(),
        "an eligible-but-never-passed volume must render as never-verified, \
         not be omitted: {never_evidence:?}"
    );
    let never_summary = never["evidence_summary"]
        .as_str()
        .expect("never_verified_unit must carry a non-null evidence_summary");
    assert!(
        never_summary.contains("never verified"),
        "summary: {never_summary}"
    );

    // The zero-copy unit alone must NOT trigger the "unparseable" or
    // evidence machinery -- it has zero remaining copies, so no evidence at
    // all, and it must still be flagged at_risk (Tier 2, which `--yes`
    // waived). Its `last_copy_versions` must be EMPTY: the floor is defined
    // by what the act removes, and this unit's version was already
    // released.
    let zero = affected
        .iter()
        .find(|u| u["unit"] == "zero_copy_unit")
        .expect("zero_copy_unit must appear in affected_units");
    assert_eq!(zero["remaining_copies"], 0);
    let zero_evidence = zero["evidence"]
        .as_array()
        .expect("zero_copy_unit must carry an evidence array (empty)");
    assert!(
        zero_evidence.is_empty(),
        "a zero-copy unit has no remaining-coverage evidence: {zero_evidence:?}"
    );
    assert!(
        zero["evidence_summary"].is_null(),
        "a zero-copy unit's evidence_summary must be null, not a fabricated line: {zero:?}"
    );
    assert_eq!(
        zero["last_copy_versions"].as_array().map(Vec::len),
        Some(0),
        "a RELEASED version is not something the Tier-3 floor protects: {zero:?}"
    );

    // The success-path JSON (this ran with --yes, so it succeeded, not
    // refused) doesn't carry a top-level at_risk_units array -- that's
    // only on the refusal object. Confirm via remaining_copies instead
    // that only zero_copy_unit is at zero and the other two are not.
    assert_eq!(covered["remaining_copies"], 1);
    assert_eq!(never["remaining_copies"], 1);
}

/// ADR-0008 Tier 3 / ADR-0012, issue #147, proved against the real binary:
/// the global `--yes` must not reach the retire family's floor.
///
/// The unit tests prove `refuse_last_eligible_copy` takes no `force`
/// parameter, which is the structural half. This is the other half — clap's
/// GLOBAL `--yes` flows into `volume_retire`'s `assume_yes`, so the only
/// way to know the wiring did not quietly hand it to the floor is to run
/// the binary with it and watch the command fail.
///
/// It doubles as the operator-facing record: this is the exact text and the
/// exact exit status someone sees at the moment they would otherwise have
/// destroyed the last copy of live data.
#[test]
fn volume_retire_tier3_refuses_the_last_eligible_copy() {
    let (_tmp, conn, home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'photos', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 3, 'full', 'current', '/tmp/photos')",
        [unit_id],
    )
    .unwrap();
    let snap_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap_id],
    )
    .unwrap();
    let ss_id = conn.last_insert_rowid();
    // SEALED: the only shape in which retiring it removes a copy.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-SOLE', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
        [],
    )
    .unwrap();
    let vol_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![ss_id, snap_id, vol_id],
    )
    .unwrap();

    drop(conn);

    let config_path = home.join("config.toml");
    let run = |extra: &[&str]| {
        let mut args = vec![
            "--home".to_string(),
            home.to_str().unwrap().to_string(),
            "--config".to_string(),
            config_path.to_str().unwrap().to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        args.extend(
            ["volume", "retire", "L6-SOLE"]
                .iter()
                .map(|s| s.to_string()),
        );
        std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args(&args)
            .output()
            .expect("failed to run the tapectl binary")
    };

    // `--yes` is the strongest waiver the CLI has, and it must get nowhere.
    let output = run(&["--yes"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        !output.status.success(),
        "`--yes volume retire` of the last eligible copy must FAIL; stdout: \
         {stdout:?}, stderr: {stderr:?}"
    );
    for needle in [
        "LAST eligible copy",
        "unit \"photos\" v3",
        "tapectl volume read-slices photos --from L6-SOLE",
        // NOT "tapectl stage create photos --version 3". This fixture staged
        // and wrote, and `volume write` leaves the set `staged` -- which is
        // the state a real operator is in when this refusal fires, and the
        // state where `stage create --version` is REFUSED. The recipe says
        // so and points at the write instead (issue #147). Asserted
        // negatively below; all three shapes are pinned as unit tests in
        // `cli::volume::retire::tests::volume_retire_consent`.
        "slices in staging",
        "tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>",
        "tapectl snapshot mark-reclaimable photos --version 3",
        "tapectl volume verify L6-SOLE",
        "no --force for this",
    ] {
        assert!(
            combined.contains(needle),
            "the operator must be told {needle:?}: {combined}"
        );
    }
    assert!(
        !combined.contains("tapectl stage create photos --version 3"),
        "the recipe must not hand the operator a `stage create` that this very \
         catalog state would refuse: {combined}"
    );

    // And nothing moved.
    let conn = rusqlite::Connection::open(home.join("tapectl.db")).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM volumes WHERE label = 'L6-SOLE'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "sealed", "a refused retirement must change nothing");

    // `--json` must carry the reason too (issue #38's rule): a JSON consumer
    // has to see WHY, not just a non-zero exit.
    let output = run(&["--yes", "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout was not valid JSON ({e}): {stdout:?}"));
    assert_eq!(parsed["consent"], "refused");
    assert!(
        parsed["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("LAST eligible copy"),
        "the JSON refusal must carry the floor's reason: {parsed}"
    );
    assert_eq!(
        parsed["affected_units"][0]["last_copy_versions"][0], 3,
        "the JSON must name the version the floor protects: {parsed}"
    );
}

/// Issue #99: `unit mark-tape-only` surfaces ADR-0004 evidence for the
/// coverage the unit is now relying on, in both text and `--json`, without
/// changing the existing Tier-2/Tier-3 guard behavior or exit code.
#[test]
fn test_unit_mark_tape_only_shows_coverage_evidence() {
    let (_tmp, conn, home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp/u1')",
        [unit_id],
    )
    .unwrap();
    let snap_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap_id],
    )
    .unwrap();
    let ss1_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap_id],
    )
    .unwrap();
    let ss2_id = conn.last_insert_rowid();

    conn.execute("INSERT INTO locations (name) VALUES ('site-a')", [])
        .unwrap();
    let loc_a = conn.last_insert_rowid();
    conn.execute("INSERT INTO locations (name) VALUES ('site-b')", [])
        .unwrap();
    let loc_b = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status, location_id)
         VALUES ('L6-A', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed', ?1)",
        [loc_a],
    )
    .unwrap();
    let vol_a = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status, location_id)
         VALUES ('L6-B', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed', ?1)",
        [loc_b],
    )
    .unwrap();
    let vol_b = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![ss1_id, snap_id, vol_a],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![ss2_id, snap_id, vol_b],
    )
    .unwrap();

    // Only L6-B has a passed verification session -- L6-A must render
    // "never verified" and, being older/weaker (never beats any age), be
    // the volume `describe()` names.
    conn.execute(
        "INSERT INTO verification_sessions (volume_id, completed_at, outcome)
         VALUES (?1, '2020-01-01 00:00:00', 'passed')",
        [vol_b],
    )
    .unwrap();

    drop(conn);

    let config_path = home.join("config.toml");
    // Multiplier 1: this test is about the evidence shown, so the unit must
    // meet its floors. At the default 2x, mark-tape-only asks a tape-only
    // unit for 4 copies in 2 locations (ADR-0012 2026-10-12 items 43, 46).
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[compaction]\ntape_only_safety_multiplier = 1\n");
    std::fs::write(&config_path, config).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            // --home, not bare --config (issue #109): --config alone still
            // relocates the whole home to the file's parent, but that is the
            // deprecated warning path. Say what we mean.
            "--home",
            home.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--json",
            "unit",
            "mark-tape-only",
            "unit1",
        ])
        .output()
        .expect("failed to run the tapectl binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "unit mark-tape-only should succeed with 2 copies/2 locations; \
         stdout: {stdout:?}, stderr: {stderr:?}"
    );

    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout was not valid JSON ({e}): {stdout:?}"));

    assert_eq!(parsed["status"], "tape_only");
    assert_eq!(parsed["copies"], 2);
    assert_eq!(parsed["locations"], 2);

    let evidence = parsed["evidence"]
        .as_array()
        .expect("evidence must be an array");
    let labels: Vec<&str> = evidence
        .iter()
        .map(|e| e["volume"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"L6-A"), "evidence: {labels:?}");
    assert!(labels.contains(&"L6-B"), "evidence: {labels:?}");

    let summary = parsed["evidence_summary"]
        .as_str()
        .expect("mark-tape-only must carry a non-null evidence_summary");
    assert!(summary.contains("unit1"), "summary: {summary}");
    assert!(summary.contains("never verified"), "summary: {summary}");
    assert!(summary.contains("2 copies"), "summary: {summary}");

    // Text mode: re-running mark-tape-only on unit1 (idempotent -- no
    // status precondition beyond the copy/location/dirty guards) must show
    // the same evidence line alongside the existing summary line.
    let text_output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            // --home, not bare --config (issue #109): --config alone still
            // relocates the whole home to the file's parent, but that is the
            // deprecated warning path. Say what we mean.
            "--home",
            home.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "unit",
            "mark-tape-only",
            "unit1",
        ])
        .output()
        .expect("failed to run the tapectl binary");
    assert!(text_output.status.success());
    let text_stdout = String::from_utf8_lossy(&text_output.stdout);
    assert!(
        text_stdout.contains("marked tape-only"),
        "existing summary line must be unchanged: {text_stdout}"
    );
    assert!(
        text_stdout.contains("unit1") && text_stdout.contains("never verified"),
        "text mode must show the evidence line too: {text_stdout}"
    );

    // Guard/exit-code behavior is unaffected: a below-threshold unit still
    // refuses with a non-zero exit and unchanged wording.
    let db_path = home.join("tapectl.db");
    let conn2 = tapectl_test_db(&db_path);
    conn2
        .execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op2', 1, 'active')",
            [],
        )
        .unwrap();
    let tid2 = conn2.last_insert_rowid();
    conn2
        .execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u2', 'unit2', ?1, 'mtime_size', 1, 'active')",
            [tid2],
        )
        .unwrap();
    let unit2_id = conn2.last_insert_rowid();
    // A snapshot but deliberately no writes: snapshotted, with no copy on any
    // tape. The CTO's ruling of 2026-11-24 (#606 C-1) refuses that at ADR-0008
    // Tier 3, as it does a unit with no snapshot (unit3, below): it used to be
    // Tier 2, "insufficient copies". (Issue #462: this unit used to have no
    // snapshot at all and reached Tier 2 only because it had no
    // `current_path`, which let the never-archived refusal be skipped.)
    conn2
        .execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/tmp/u2')",
            [unit2_id],
        )
        .unwrap();
    // Never snapshotted, and no `current_path` either.
    conn2
        .execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u3', 'unit3', ?1, 'mtime_size', 1, 'active')",
            [tid2],
        )
        .unwrap();
    drop(conn2);

    let guard_output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            // --home, not bare --config (issue #109): --config alone still
            // relocates the whole home to the file's parent, but that is the
            // deprecated warning path. Say what we mean.
            "--home",
            home.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "unit",
            "mark-tape-only",
            "unit2",
        ])
        .output()
        .expect("failed to run the tapectl binary");
    assert!(
        !guard_output.status.success(),
        "a unit with no copy on any tape must refuse"
    );
    let guard_stderr = String::from_utf8_lossy(&guard_output.stderr);
    assert!(
        guard_stderr.contains("has no copy on any tape")
            && guard_stderr.contains("cannot be overridden")
            && guard_stderr.contains("ADR-0008 Tier 3"),
        "a snapshot on no tape is refused at Tier 3: {guard_stderr}"
    );

    // Issue #462, through the binary: a unit that was never snapshotted is
    // refused at ADR-0008 Tier 3 although it has no source directory to
    // walk, and neither `--yes` nor `--force` reaches the refusal.
    for flag in ["--yes", "--force"] {
        let tier3 = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args([
                "--home",
                home.to_str().unwrap(),
                "--config",
                config_path.to_str().unwrap(),
                "unit",
                "mark-tape-only",
                "unit3",
                flag,
            ])
            .output()
            .expect("failed to run the tapectl binary");
        assert!(
            !tier3.status.success(),
            "{flag} must not defeat the never-archived refusal"
        );
        let tier3_stderr = String::from_utf8_lossy(&tier3.stderr);
        assert!(
            tier3_stderr.contains("never been archived")
                && tier3_stderr.contains("cannot be overridden"),
            "{flag}: {tier3_stderr}"
        );
    }
}

/// ADR-0012 2026-10-12 items 43 and 46, through the binary at the DEFAULT
/// multiplier (2x) — the contract `scripts/lifecycle-suite.sh`'s
/// `tor.mark_tape_only_photos_passes` relies on, proven without a tape: a
/// unit with 2 copies in 2 places meets `min_copies`/`min_locations` (2, 2)
/// but not a tape-only unit's 4 copies; its 2 places meet the place floor,
/// which the multiplier does not raise. Run as the suite runs it
/// (stdin not a terminal, no `--yes`), the command refuses, leaves the unit
/// active and names the multiplier; the global `--yes` written AFTER the
/// subcommand, as the suite writes it, is the Tier-2 consent that marks it.
#[test]
fn test_unit_mark_tape_only_at_default_multiplier_refuses_then_yes_marks() {
    let (_tmp, conn, home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'photos', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp/u1')",
        [unit_id],
    )
    .unwrap();
    let snap_id = conn.last_insert_rowid();
    for (label, place) in [("L6-A", "vault"), ("L6-B", "offsite")] {
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size)
             VALUES (?1, 'staged', 104857600)",
            [snap_id],
        )
        .unwrap();
        let ss_id = conn.last_insert_rowid();
        conn.execute("INSERT INTO locations (name) VALUES (?1)", [place])
            .unwrap();
        let loc_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status, location_id)
             VALUES (?1, 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed', ?2)",
            rusqlite::params![label, loc_id],
        )
        .unwrap();
        let vol_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            rusqlite::params![ss_id, snap_id, vol_id],
        )
        .unwrap();
    }
    drop(conn);

    // The default config: no `[compaction]` table, so the multiplier is 2.
    let config_path = home.join("config.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        !config.contains("tape_only_safety_multiplier"),
        "this test is about the default multiplier: {config}"
    );
    let run = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args([
                "--home",
                home.to_str().unwrap(),
                "--config",
                config_path.to_str().unwrap(),
                "unit",
                "mark-tape-only",
                "photos",
            ])
            .args(extra)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("failed to run the tapectl binary")
    };
    let status_of_photos = || {
        tapectl_test_db(&home.join("tapectl.db"))
            .query_row("SELECT status FROM units WHERE name = 'photos'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
    };

    let bare = run(&[]);
    let bare_out = format!(
        "{}{}",
        String::from_utf8_lossy(&bare.stdout),
        String::from_utf8_lossy(&bare.stderr)
    );
    assert!(
        !bare.status.success(),
        "2 copies is short of tape-only's 4; a run without consent must refuse: {bare_out}"
    );
    assert!(
        bare_out.contains(
            "insufficient copies: 2 < 4 required by unit \"photos\"'s policy \
             (tape-only 2x)"
        ),
        "the copy fact must give the multiplied floor and name the multiplier: {bare_out}"
    );
    assert!(
        !bare_out.contains("insufficient locations"),
        "2 places meets min_locations 2, which the multiplier does not raise (item 46): \
         {bare_out}"
    );
    assert_eq!(status_of_photos(), "active", "a refusal changes nothing");

    let yes = run(&["--yes"]);
    assert!(
        yes.status.success(),
        "the global --yes after the subcommand is the Tier-2 consent: stdout {:?}, stderr {:?}",
        String::from_utf8_lossy(&yes.stdout),
        String::from_utf8_lossy(&yes.stderr)
    );
    assert_eq!(status_of_photos(), "tape_only");
}

/// Issue #99: `volume compact-finish` surfaces ADR-0004 evidence for a unit
/// that retains coverage on another volume after the source volume retires,
/// without changing the existing no-copy-elsewhere refusal guard or exit
/// code.
#[test]
fn test_compact_finish_shows_coverage_evidence() {
    let (_tmp, conn, home) = setup();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
        [tid],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
         VALUES (?1, 1, 'full', 'current', '/tmp/u1')",
        [unit_id],
    )
    .unwrap();
    let snap_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 104857600)",
        [snap_id],
    )
    .unwrap();
    let ss_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
         VALUES (?1, 1, 100, 100, 'plain', 'enc')",
        [ss_id],
    )
    .unwrap();
    let slice_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-SRC', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
        [],
    )
    .unwrap();
    let vol_src = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES ('L6-DST', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
        [],
    )
    .unwrap();
    let vol_dst = conn.last_insert_rowid();

    // Same stage_slice, written (as two copies) to both volumes -- so
    // compact_finish's own "live slice has no copy elsewhere" guard sees
    // this slice as protected and lets retirement proceed.
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![ss_id, snap_id, vol_src],
    )
    .unwrap();
    let write_src = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![ss_id, snap_id, vol_dst],
    )
    .unwrap();
    let write_dst = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
         VALUES (?1, ?2, '0', 'written')",
        rusqlite::params![write_src, slice_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
         VALUES (?1, ?2, '0', 'written')",
        rusqlite::params![write_dst, slice_id],
    )
    .unwrap();

    // L6-DST has a passed verification session; the evidence line should
    // name it.
    conn.execute(
        "INSERT INTO verification_sessions (volume_id, completed_at, outcome)
         VALUES (?1, '2020-01-01 00:00:00', 'passed')",
        [vol_dst],
    )
    .unwrap();

    drop(conn);

    let config_path = home.join("config.toml");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            // --home, not bare --config (issue #109): --config alone still
            // relocates the whole home to the file's parent, but that is the
            // deprecated warning path. Say what we mean.
            "--home",
            home.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            // `--yes` since issue #147: unit1 ends with ONE copy (L6-DST)
            // against the shipped `min_copies = 2`, which is exactly the
            // below-policy case ADR-0008 puts in Tier 2 and this command
            // had no gate for at all. The Tier-2 waiver is what this flag
            // is; the evidence assertions below are unchanged, and the
            // Tier-3 floor is untouched because L6-DST still carries the
            // version.
            "--yes",
            "--json",
            "volume",
            "compact-finish",
            "L6-SRC",
        ])
        .output()
        .expect("failed to run the tapectl binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "compact-finish must succeed: the live slice has a copy on L6-DST; \
         stdout: {stdout:?}, stderr: {stderr:?}"
    );

    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout was not valid JSON ({e}): {stdout:?}"));

    assert_eq!(parsed["label"], "L6-SRC");
    assert_eq!(parsed["status"], "retired");

    let affected = parsed["affected_units"]
        .as_array()
        .expect("affected_units must be an array");
    let unit1 = affected
        .iter()
        .find(|u| u["unit"] == "unit1")
        .expect("unit1 must appear in affected_units");
    let evidence = unit1["evidence"]
        .as_array()
        .expect("unit1 must carry an evidence array");
    assert_eq!(evidence.len(), 1, "evidence: {evidence:?}");
    assert_eq!(evidence[0]["volume"], "L6-DST");
    assert!(
        !evidence.iter().any(|e| e["volume"] == "L6-SRC"),
        "the retired source volume must never appear as remaining coverage: {evidence:?}"
    );
    let summary = unit1["evidence_summary"]
        .as_str()
        .expect("unit1 must carry a non-null evidence_summary");
    assert!(summary.contains("L6-DST"), "summary: {summary}");
}

// ── Volume Deposit Eligibility Test (issue #255) ──

/// Migration 017 moved quarantine off `volumes.status` onto
/// `observed_condition`, so a volume a failed `volume verify` (or write-time
/// contact check) proved unreadable still reads `status = 'sealed'`.
/// `volume deposit add` used to gate on `status != "sealed"` alone, which no
/// longer sees the quarantine at all — it must route through
/// `policy::coverage::eligible` (both columns), the way every other copy/
/// location derivation does (issue #96).
#[test]
fn volume_deposit_add_refuses_a_sealed_but_quarantined_volume() {
    use tapectl::cli::volume::{DepositCommands, VolumeCommands};
    use tapectl::config::{Config, TapectlPaths};

    let (tmp, conn, _home) = setup();

    conn.execute(
        "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
        [],
    )
    .unwrap();

    // Sealed (so the OLD, single-column predicate would have let this
    // through) but quarantined by a prior verify/contact check.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                              capacity_bytes, status, observed_condition)
         VALUES ('L6-0007', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 'quarantined')",
        [],
    )
    .unwrap();

    let config = Config::default();
    let paths = TapectlPaths::new(tmp.path().to_path_buf());
    let command = VolumeCommands::Deposit {
        command: DepositCommands::Add {
            label: "L6-0007".into(),
            to: "glacier".into(),
            receipt: None,
            storage_class: None,
            notes: None,
        },
    };

    let err = tapectl::cli::volume::run(&conn, &paths, &config, &command, Globals::default())
        .expect_err(
            "a verify-quarantined volume (status='sealed', observed_condition='quarantined') \
             must refuse a warehouse deposit",
        );
    let msg = format!("{err}");
    assert!(
        msg.contains("quarantined") || msg.contains("observed_condition"),
        "expected the refusal to name the quarantine, got: {msg}"
    );

    let deposits: i64 = conn
        .query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r.get(0))
        .unwrap();
    assert_eq!(deposits, 0, "a refused deposit must not be recorded");
}

// ── quick-archive --json: one document on stdout (finding U1) ──

/// Finding U1 (ADR-0012 item 212: under `--json` stdout carries one JSON
/// document, an error included): `quick-archive` printed its three step
/// lines ("unit … initialized", "snapshot created …", "staged …") on stdout
/// whatever `--json` said, so a `--json` run's stdout was three text lines
/// and then the document. Driven through the real binary up to the write's
/// refusal of a sealed volume (exit 2): by then the unit, the snapshot and
/// the stage set exist, so every step line has been printed. Stdout must
/// hold exactly one JSON value, the error document; the step lines go to
/// stderr, as `collection run --init`'s interim line does.
fn quick_archive_json_run(volume_status: &str) -> (std::process::Output, String, String) {
    use tapectl::config::TapectlPaths;

    // The unit is named from its path, and a component may not start with
    // a dot (`TempDir::new()`'s `.tmp…`).
    let tmp = tempfile::Builder::new().prefix("qa").tempdir().unwrap();
    let paths = TapectlPaths::new(tmp.path().join("home"));
    paths.ensure_dirs().unwrap();
    let staging = tmp.path().join("staging");
    let src = tmp.path().join("photos");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"quick archive content").unwrap();
    let device = tmp.path().join("no-such-tape");
    let device = device.to_str().unwrap();
    std::fs::write(
        &paths.config_file,
        format!(
            r#"
[tar]
binary = "tar"

[staging]
directory = "{staging}"

[defaults]
compression = "none"

[[backends.lto]]
name = "lto0"
device_tape = "{device}"
device_sg = "/dev/null"
generation = "LTO-6"
"#,
            staging = staging.display()
        ),
    )
    .unwrap();
    {
        let conn = tapectl::db::open(&paths.db_file).unwrap();
        tapectl::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        tapectl::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        tapectl::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('VOL-Q', 'lto', 'lto0', 'LTO-6', 1, ?1)",
            [volume_status],
        )
        .unwrap();
    }

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            "--home",
            paths.home.to_str().unwrap(),
            "--json",
            "--yes",
            "quick-archive",
            src.to_str().unwrap(),
            "--tenant",
            "alice",
            "--volume",
            "VOL-Q",
            "--device",
            device,
        ])
        .env_remove("TAPECTL_HOME")
        .env_remove("TAPECTL_CONFIG")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to run the tapectl binary");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stdout, stderr)
}

/// Stdout holds exactly one JSON value, and it is an error document.
fn one_error_document(stdout: &str) {
    let values: Vec<serde_json::Value> = serde_json::Deserializer::from_str(stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<_, _>>()
        .unwrap_or_else(|e| panic!("stdout is not JSON alone ({e}): {stdout}"));
    assert_eq!(values.len(), 1, "one document on stdout: {stdout}");
    assert!(
        values[0].get("error").is_some(),
        "the one document is the error: {stdout}"
    );
}

#[test]
fn quick_archive_json_prints_one_document_on_stdout() {
    // An open volume passes step 0; the run stops at the missing drive,
    // after staging, so every step line has been printed.
    let (output, stdout, stderr) = quick_archive_json_run("initialized");
    assert!(
        !output.status.success(),
        "the drive is not there: stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("staged (stage_set="),
        "positive control: the run got as far as staging, so every step line was printed: \
         stderr={stderr}\nstdout={stdout}"
    );
    one_error_document(&stdout);
}

/// ADR-0012 item 354 (Q66): a sealed `--volume` is refused at step 0, exit 2,
/// as one error document, before the unit, snapshot or stage set are made.
#[test]
fn quick_archive_json_refuses_a_sealed_volume_before_staging() {
    let (output, stdout, stderr) = quick_archive_json_run("sealed");
    assert_eq!(
        output.status.code(),
        Some(2),
        "refused at the sealed volume: stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !format!("{stdout}{stderr}").contains("unit \"") && !stderr.contains("staged ("),
        "nothing was made before the refusal: stderr={stderr}\nstdout={stdout}"
    );
    one_error_document(&stdout);
}
