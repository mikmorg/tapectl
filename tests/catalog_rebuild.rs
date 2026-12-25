//! `catalog rebuild --from-volume` (#136) against a volume written by the
//! real write session.
//!
//! The tape here is not a hand-rolled fixture: `build_sealed_volume` runs the
//! production build -> validate -> plan -> execute -> seal -> confirm chain
//! into a `MemStore`, and the rebuild then reads back only what those bytes
//! say. A harness that assembled the envelopes itself would be a fixture
//! simpler than the artifact — it would keep passing after a change to the
//! real packing broke every real tape.
//!
//! The load-bearing assertion is `restore_resolution_query`: the very
//! resolution `volume::restore::restore` performs. A rebuild that inserts rows
//! which merely look plausible but do not satisfy that query has rebuilt
//! nothing an operator can restore from.

use std::path::Path;

use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use tapectl::cli::Globals;
use tapectl::crypto::keys::{generate_keypair, GeneratedKeypair};
use tapectl::db;
use tapectl::staging;
use tapectl::store::{MemStore, Tier};
use tapectl::tape::contact::{ContactSite, Medium, Operation};
use tapectl::tape::mam::MamInfo;

/// A `MemStore` rebuild has no configured drive behind it; these are the
/// long-lived stand-ins the `ContactSite` borrows.
fn cfg() -> &'static tapectl::config::Config {
    static CFG: std::sync::OnceLock<tapectl::config::Config> = std::sync::OnceLock::new();
    CFG.get_or_init(tapectl::config::Config::default)
}

fn backend() -> &'static tapectl::config::LtoBackendConfig {
    static BK: std::sync::OnceLock<tapectl::config::LtoBackendConfig> = std::sync::OnceLock::new();
    BK.get_or_init(|| tapectl::config::LtoBackendConfig {
        name: "lto0".to_string(),
        device_tape: "/nonexistent/tapectl-rebuild-test-nst".to_string(),
        device_sg: "/nonexistent/tapectl-rebuild-test-sg".to_string(),
        generation: "LTO-6".to_string(),
        capacity_override: None,
        fill_ceiling: 0.95,
        enospc_buffer: "1GiB".to_string(),
        post_warning_bytes: None,
    })
}
use tapectl::volume::build::{self, BuildInputs, BuildSlice, BuildUnit, TenantInfo};
use tapectl::volume::layout_model::{KeyAvailability, SliceCheck};
use tapectl::volume::rebuild;
use tapectl::volume::session::{ConfirmOutcome, ExecuteOutcome};

const BS: u64 = 65536;
const LABEL: &str = "REBUILD01";
const VOL_UUID: &str = "11111111-2222-3333-4444-555555555555";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

struct TenantFixture {
    tenant_id: i64,
    name: String,
    public_key: String,
    secret_key: String,
}

/// The units this fixture writes, as `(unit name, tenant name, content)`.
const UNITS: &[(&str, &str, &[u8])] = &[
    ("photos/2019", "alpha", b"alpha photos payload"),
    ("photos/2020", "alpha", b"alpha more photos payload"),
    ("ledgers/fy24", "bravo", b"bravo ledger payload"),
];

/// Which `catalog.db` the operator envelope carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogDb {
    /// None at all: a shape the writer never makes (tapes before #83 had
    /// it), for the test of its refusal.
    None,
    /// What `build_catalog_snapshot` writes.
    New,
}

struct SealedVolume {
    /// File 0's label — [`LABEL`] unless the test wrote a second tape.
    label: String,
    store: MemStore,
    /// The catalog that WROTE this tape, kept open (issue #379: a rebuild
    /// into a live catalog that still holds the stage set). Declared before
    /// its directory so it closes first.
    source_conn: rusqlite::Connection,
    _source_dir: tempfile::TempDir,
    operator_secret: String,
    escrow_secret: String,
    escrow_public: String,
    tenant_secret: String,
    /// Unit name -> the tape positions its slices landed on, in slice order.
    expected_positions: Vec<(String, Vec<i64>)>,
    /// Unit name -> its slice's `sha256_plain`, as staged.
    expected_plain_hashes: Vec<(String, String)>,
}

fn insert_tenant_keyed(
    conn: &rusqlite::Connection,
    name: &str,
    is_operator: bool,
    kp: GeneratedKeypair,
) -> TenantFixture {
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES (?1, ?2, 'active')",
        rusqlite::params![name, is_operator as i64],
    )
    .unwrap();
    let tenant_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
         VALUES (?1, ?2, ?3, ?4, 'primary', 1)",
        rusqlite::params![tenant_id, format!("{name}-primary"), kp.fingerprint, kp.public_key],
    )
    .unwrap();
    TenantFixture {
        tenant_id,
        name: name.to_string(),
        public_key: kp.public_key,
        secret_key: kp.secret_key,
    }
}

/// Run the full production write session into a `MemStore` and return the
/// sealed result. `with_catalog_db` selects whether the operator envelope
/// carries #83's `catalog.db` — false stands in for a tape written before it.
fn build_sealed_volume(with_catalog_db: bool) -> SealedVolume {
    build_sealed_volume_with(if with_catalog_db {
        CatalogDb::New
    } else {
        CatalogDb::None
    })
}

/// How the next fixture tape's cross-volume index (§1.5, #418 R4) is made.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexKind {
    /// None at all: a shape the writer never makes (tapes before 1.3.0 had
    /// it), for the test of its refusal.
    Absent,
    /// What `volume write` makes when the catalog knows no other tape: the
    /// index names this tape alone. Every fixture tape's, unless a test asks
    /// for another.
    ThisTapeOnly,
    /// The catalog also holds two OTHER sealed tapes, `HIST-A` (a later
    /// version of one alpha unit and one bravo unit) and `HIST-Q`
    /// (quarantined, a still later version of the alpha unit); the index
    /// names both beside this tape.
    History,
    /// `History`, but the operator's `units.tsv` is overwritten with a file
    /// that has no `volume` column.
    Unreadable,
}

thread_local! {
    static INDEX_KIND: std::cell::Cell<IndexKind> =
        const { std::cell::Cell::new(IndexKind::ThisTapeOnly) };
}

/// [`build_sealed_volume_with`] with `kind`'s cross-volume index.
fn build_sealed_volume_with_index(kind: IndexKind) -> SealedVolume {
    INDEX_KIND.with(|k| k.set(kind));
    let vol = build_sealed_volume_with(CatalogDb::New);
    INDEX_KIND.with(|k| k.set(IndexKind::ThisTapeOnly));
    vol
}

thread_local! {
    /// When set, the first unit's version also holds a symlink and a special
    /// file ([`link_and_special`]), as the walk records them.
    static WITH_LINK_AND_SPECIAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Two symlinks (one whose target is not UTF-8) and a FIFO in `unit_name`, as
/// the walk records them: the kind, lstat's size, no hash, and the symlink's
/// target in the escaped form.
fn link_and_special(unit_name: &str) -> Vec<db::files::FileEntry> {
    use db::files::{FileEntry, FileKind};
    vec![
        FileEntry {
            path: format!("{unit_name}/latest"),
            kind: FileKind::Symlink,
            size_bytes: 9,
            mtime_ns: Some(1_788_264_000_000_000_000),
            sha256: None,
            link_target: Some("file0.bin".into()),
        },
        FileEntry {
            path: format!("{unit_name}/odd"),
            kind: FileKind::Symlink,
            size_bytes: 7,
            mtime_ns: Some(1_788_264_000_000_000_000),
            sha256: None,
            link_target: Some("\\xfe\\xfdthere".into()),
        },
        FileEntry {
            path: format!("{unit_name}/pipe"),
            kind: FileKind::Special,
            size_bytes: 0,
            mtime_ns: Some(1_788_264_000_000_000_000),
            sha256: None,
            link_target: None,
        },
    ]
}

thread_local! {
    /// When set, the fixture's first tenant (`alpha` in [`UNITS`]) is named
    /// this, and the operator's own tenant row is named `opadmin`: a catalog
    /// whose operator is not called `operator`, with a REAL tenant that is
    /// (issue #459 item 2).
    static ALPHA_TENANT_NAME: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// [`build_sealed_volume_with`], with `alpha` named `operator` — the name
/// the operator envelope's manifest carries as its placeholder tenant.
fn build_sealed_volume_with_a_tenant_named_operator(catalog_db: CatalogDb) -> SealedVolume {
    ALPHA_TENANT_NAME.with(|n| n.set(Some("operator")));
    let vol = build_sealed_volume_with(catalog_db);
    ALPHA_TENANT_NAME.with(|n| n.set(None));
    vol
}

thread_local! {
    /// SQL [`build_sealed_volume_editing_catalog_db`] runs against the
    /// `catalog.db` before it goes into the operator envelope: a value or a
    /// shape today's writer does not make from this fixture's catalog.
    static CATALOG_DB_EDIT: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// [`build_sealed_volume_with`], with `sql` run against its `catalog.db`
/// before the envelope is sealed.
fn build_sealed_volume_editing_catalog_db(catalog_db: CatalogDb, sql: &str) -> SealedVolume {
    assert!(
        catalog_db != CatalogDb::None,
        "there is no catalog.db to edit"
    );
    CATALOG_DB_EDIT.with(|e| *e.borrow_mut() = Some(sql.to_string()));
    build_sealed_volume_with(catalog_db)
}

/// A tape whose `catalog.db` records no escrow receipt
/// (`stage_sets.key_fingerprints` NULL) for any stage set: the column is
/// nullable in the writer's schema, and a staging the source catalog holds
/// no recipient list for is written that way. Its rebuilt rows read
/// `unknown` until attested (#137).
fn build_sealed_volume_without_receipts() -> SealedVolume {
    build_sealed_volume_editing_catalog_db(
        CatalogDb::New,
        "UPDATE stage_sets SET key_fingerprints = NULL;",
    )
}

thread_local! {
    /// When set, the first unit of [`UNITS`] carries this uuid instead of the
    /// fixture's own: another unit that carried the same name (#527, as
    /// `unit rename` and a new unit of the old name, or a catalog of another
    /// generation, leave it).
    static FIRST_UNIT_UUID: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

thread_local! {
    /// When set, the second entry of [`UNITS`] is written as version 8 of the
    /// FIRST unit, not as a unit of its own: one unit in two stage sets on one
    /// tape (#527, B14). The two sets differ in what the catalog records of
    /// them: version 7's receipt lacks the escrow key (staged before one was
    /// registered) and its slice size is another.
    static TWO_VERSIONS_OF_ONE_UNIT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Every existing test in this file wants a `mam`-sourced serial and does
/// not care what it is — `"REBUILDSERIAL"` was always meant to represent one
/// (issue #165's cartridge-binding tests are the first to need the other
/// shapes File 0 can carry).
fn build_sealed_volume_with(catalog_db: CatalogDb) -> SealedVolume {
    build_sealed_volume_full(catalog_db, "REBUILDSERIAL", Some("mam"))
}

/// [`build_sealed_volume_with`], parameterized on the cartridge identity File
/// 0 will carry (issue #165) — the same three shapes `rebuild`'s own
/// resolution distinguishes:
///
/// - `(serial, Some("mam"))` — a chip-reported serial.
/// - `(barcode, Some("operator"))` — an operator-typed barcode.
/// - `(serial_or_empty, None)` — UNKNOWN: a non-empty serial with no identity
///   source recorded, or `""`: what the writer records for a volume whose
///   binding recorded no identity source. A File 0 with no `[media]` table
///   at all is refused (`a_file_0_without_a_media_table_refuses_the_rebuild`).
fn build_sealed_volume_full(
    catalog_db: CatalogDb,
    mam_serial: &str,
    cartridge_identity_source: Option<&str>,
) -> SealedVolume {
    build_tape(TapeSpec {
        catalog_db,
        mam_serial,
        cartridge_identity_source,
        label: LABEL,
        volume_uuid: VOL_UUID,
        keys: &FixtureKeys::fresh(),
        slices_per_unit: 2,
    })
}

/// The four keypairs one fixture tape is written with. Two tapes of the same
/// catalog (issue #379) share one set, so one operator key opens both.
struct FixtureKeys {
    operator: GeneratedKeypair,
    alpha: GeneratedKeypair,
    bravo: GeneratedKeypair,
    escrow: GeneratedKeypair,
}

fn copy_keypair(kp: &GeneratedKeypair) -> GeneratedKeypair {
    GeneratedKeypair {
        public_key: kp.public_key.clone(),
        secret_key: kp.secret_key.clone(),
        fingerprint: kp.fingerprint.clone(),
    }
}

impl FixtureKeys {
    fn fresh() -> Self {
        FixtureKeys {
            operator: generate_keypair(),
            alpha: generate_keypair(),
            bravo: generate_keypair(),
            escrow: generate_keypair(),
        }
    }
}

/// Everything [`build_tape`] varies.
struct TapeSpec<'a> {
    catalog_db: CatalogDb,
    mam_serial: &'a str,
    cartridge_identity_source: Option<&'a str>,
    label: &'a str,
    volume_uuid: &'a str,
    keys: &'a FixtureKeys,
    /// Slices per unit: two everywhere but the one test that pins the
    /// single-slice boundary of `ensure_stage_set`'s step 2.
    slices_per_unit: i64,
}

/// Run the production write session for [`UNITS`] at version 7 into a
/// `MemStore`, in a catalog of its own. Each call stages afresh, so two
/// calls write the same content under different ciphertext — exactly what
/// re-staging a Version for a later copy produces (issue #379).
fn build_tape(spec: TapeSpec<'_>) -> SealedVolume {
    let TapeSpec {
        catalog_db,
        mam_serial,
        cartridge_identity_source,
        label,
        volume_uuid,
        keys,
        slices_per_unit,
    } = spec;
    let db_dir = tempfile::tempdir().unwrap();
    let conn = db::open(&db_dir.path().join("src.db")).unwrap();

    let alpha_name = ALPHA_TENANT_NAME.with(|n| n.get()).unwrap_or("alpha");
    let operator_name = if alpha_name == "operator" {
        "opadmin"
    } else {
        "operator"
    };
    let operator = insert_tenant_keyed(&conn, operator_name, true, copy_keypair(&keys.operator));
    let alpha = insert_tenant_keyed(&conn, alpha_name, false, copy_keypair(&keys.alpha));
    let bravo = insert_tenant_keyed(&conn, "bravo", false, copy_keypair(&keys.bravo));

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000, 'initialized')",
        rusqlite::params![label],
    )
    .unwrap();
    let volume_id = conn.last_insert_rowid();

    // ADR-0005's permanent escrow recipient — a recipient of every SLICE
    // and every envelope, so attestation (trial-decrypting a slice header
    // with the escrow key) has something true to find.
    let escrow = copy_keypair(&keys.escrow);

    let slices_dir = tempfile::tempdir().unwrap();
    let mut build_units = Vec::new();
    let mut stage_set_ids = Vec::new();
    let mut expected_plain_hashes = Vec::new();
    let mut unit_ids = Vec::new();
    let mut unit_uuids: Vec<String> = Vec::new();
    let two_versions = TWO_VERSIONS_OF_ONE_UNIT.with(|t| t.get());

    for (i, (unit_name, tenant_name, content)) in UNITS.iter().enumerate() {
        // [`TWO_VERSIONS_OF_ONE_UNIT`]: the second entry is the first unit's v8.
        let second_version = two_versions && i == 1;
        let (unit_name, tenant_name) = if second_version {
            (&UNITS[0].0, &UNITS[0].1)
        } else {
            (unit_name, tenant_name)
        };
        let version: i64 = if second_version { 8 } else { 7 };
        let tenant = if *tenant_name == "alpha" {
            &alpha
        } else {
            &bravo
        };
        let unit_uuid = match FIRST_UNIT_UUID.with(|u| u.get()).filter(|_| i == 0) {
            _ if second_version => unit_uuids[0].clone(),
            Some(uuid) => uuid.to_string(),
            None => format!("unit-uuid-{i:04}"),
        };
        let unit_id = if second_version {
            unit_ids[0]
        } else {
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                 VALUES (?1, ?2, ?3, ?4, 'active')",
                rusqlite::params![unit_uuid, unit_name, tenant.tenant_id, "/src/data"],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        unit_ids.push(unit_id);
        unit_uuids.push(unit_uuid.clone());

        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, ?4, 'staged', ?2, 2, ?3)",
            rusqlite::params![
                unit_id,
                format!("/src/{unit_name}"),
                content.len() as i64,
                version
            ],
        )
        .unwrap();
        let snapshot_id = conn.last_insert_rowid();

        // Two file rows per snapshot, so the `files` assertion has something
        // to count that the manifest alone could never supply.
        for n in 0..2 {
            db::files::fixture::insert(
                &conn,
                snapshot_id,
                &format!("{unit_name}/file{n}.bin"),
                100 + n,
                "regular",
                Some(&sha256_hex(format!("{unit_name}-{n}").as_bytes())),
            );
        }
        if i == 0 && WITH_LINK_AND_SPECIAL.with(|w| w.get()) {
            for entry in link_and_special(unit_name) {
                db::files::fixture::insert_entry(&conn, snapshot_id, entry);
            }
        }

        let slice_size: i64 = if second_version {
            20_971_520
        } else {
            10_485_760
        };
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', ?2)",
            rusqlite::params![snapshot_id, slice_size],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        stage_set_ids.push(stage_set_id);
        let mut receipt = vec![tenant.public_key.as_str(), operator.public_key.as_str()];
        if !(two_versions && i == 0) {
            receipt.push(escrow.public_key.as_str());
        }
        conn.execute(
            "UPDATE stage_sets SET key_fingerprints = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&receipt).unwrap(), stage_set_id],
        )
        .unwrap();

        // Two slices per unit, so "slice number is not tape position" is a
        // claim the fixture can actually falsify.
        let mut slices = Vec::new();
        for slice_number in 1..=slices_per_unit {
            let mut plaintext = content.to_vec();
            plaintext.extend_from_slice(format!("-slice{slice_number}").as_bytes());
            let recipients = vec![
                tenant.public_key.clone(),
                operator.public_key.clone(),
                escrow.public_key.clone(),
            ];
            let encrypted = staging::encrypt_data(&plaintext, &recipients).unwrap();
            let sha_plain = sha256_hex(&plaintext);
            let sha_enc = sha256_hex(&encrypted);

            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                           sha256_plain, sha256_encrypted)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    stage_set_id,
                    slice_number,
                    plaintext.len() as i64,
                    encrypted.len() as i64,
                    sha_plain,
                    sha_enc
                ],
            )
            .unwrap();
            let slice_id = conn.last_insert_rowid();
            let slice_path = slices_dir.path().join(format!("slice_{slice_id}.age"));
            std::fs::write(&slice_path, &encrypted).unwrap();
            conn.execute(
                "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
                rusqlite::params![slice_path.to_string_lossy(), slice_id],
            )
            .unwrap();

            if slice_number == 1 {
                expected_plain_hashes.push((unit_name.to_string(), sha_plain.clone()));
            }
            slices.push(BuildSlice {
                continues: false,
                slice_id,
                slice_number,
                size_bytes: plaintext.len() as i64,
                encrypted_bytes: encrypted.len() as i64,
                sha256_plain: sha_plain,
                sha256_encrypted: sha_enc,
                staging_path: slice_path,
            });
        }

        build_units.push(BuildUnit {
            stage_set_id,
            snapshot_id,
            unit_name: unit_name.to_string(),
            unit_uuid,
            tenant_id: tenant.tenant_id,
            tar_version: None,
            recorded: Default::default(),
            stream_bytes: 0,
            compression: None,
            snapshot_version: version,
            slices,
            span: None,
        });
    }

    let catalog_dir = tempfile::tempdir().unwrap();
    let catalog_db_path = match catalog_db {
        CatalogDb::None => None,
        CatalogDb::New => {
            let p = catalog_dir.path().join("catalog.db");
            db::catalog_snapshot::build_catalog_snapshot(&conn, &stage_set_ids, &p).unwrap();
            if let Some(sql) = CATALOG_DB_EDIT.with(|e| e.borrow_mut().take()) {
                rusqlite::Connection::open(&p)
                    .unwrap()
                    .execute_batch(&sql)
                    .unwrap();
            }
            Some(p)
        }
    };

    // The cross-volume index, generated where `volume write` generates it.
    let index_kind = INDEX_KIND.with(|k| k.get());
    let index_work = tempfile::tempdir().unwrap();
    let index = (index_kind != IndexKind::Absent).then(|| {
        // Two other sealed tapes the catalog knows about. Versions 8 and 9
        // are later than the 7 this tape carries.
        let history = |label: &str, condition: &str, unit: usize, version: i64| {
            conn.execute(
                "INSERT OR IGNORE INTO volumes (label, backend_type, backend_name, media_type,
                                                capacity_bytes, status, observed_condition, uuid,
                                                sealed_at)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000, 'sealed', ?2, ?3,
                         '2026-09-01 12:00:00')",
                rusqlite::params![label, condition, format!("hist-uuid-{label}")],
            )
            .unwrap();
            let hist_volume: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| r.get(0))
                .unwrap();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path)
                 VALUES (?1, ?2, 'current', '/hist')",
                rusqlite::params![unit_ids[unit], version],
            )
            .unwrap();
            let snapshot = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'cleaned', 1)",
                [snapshot],
            )
            .unwrap();
            let set = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                           sha256_plain, sha256_encrypted)
                 VALUES (?1, 1, 7, 7, 'p', 'e')",
                [set],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                rusqlite::params![set, snapshot, hist_volume],
            )
            .unwrap();
        };
        if index_kind != IndexKind::ThisTapeOnly {
            history("HIST-A", "ok", 0, 8);
            history("HIST-A", "ok", 2, 8);
            history("HIST-Q", "quarantined", 0, 9);
        }
        let files = tapectl::volume::index::generate_files_for_ranges(
            &conn,
            &tapectl::policy::coverage::IndexThisTape {
                label,
                uuid: volume_uuid,
                // As `volume write` says it: an operator-named cartridge's
                // barcode is not a chip serial.
                cartridge_serial: if cartridge_identity_source == Some("operator") {
                    ""
                } else {
                    mam_serial
                },
                generation: "LTO-6",
            },
            &tapectl::policy::coverage::IndexRange::whole_sets(&stage_set_ids),
            &index_work.path().join("index"),
        )
        .unwrap();
        if index_kind == IndexKind::Unreadable {
            std::fs::write(&files.operator_units, "unit\tversion\nphotos/2019\t1\n").unwrap();
        }
        files
    });

    let tenants = [alpha, bravo];
    let inputs = BuildInputs {
        tables: None,
        label: label.to_string(),
        volume_uuid: volume_uuid.to_string(),
        media_type: "LTO-6".to_string(),
        tapectl_version: "0.1.0-test".to_string(),
        created_at: "2026-09-11T00:00:00Z".to_string(),
        block_size: BS,
        usable_bytes: 64 * 1024 * 1024,
        enospc_buffer: 1024 * 1024,
        nominal_capacity: 2_400_000_000,
        mam_capacity: 2_400_000_000,
        mam_manufacturer: "TAPECTL-TEST".to_string(),
        mam_serial: mam_serial.to_string(),
        cartridge_identity_source: cartridge_identity_source.map(str::to_string),
        mam_length: 0,
        mam_loads: 0,
        units: build_units.clone(),
        tenants: tenants
            .iter()
            .map(|t| TenantInfo {
                tenant_id: t.tenant_id,
                tenant_name: t.name.clone(),
                public_keys: vec![t.public_key.clone()],
            })
            .collect(),
        operator_public_keys: vec![operator.public_key.clone()],
        escrow_public_key: Some(escrow.public_key.clone()),
        catalog_db_path,
        index,
    };

    let session_dir = tempfile::tempdir().unwrap();
    let built = build::build(&inputs, session_dir.path()).expect("build succeeds");

    let keys = KeyAvailability {
        tenant_ids: tenants.iter().map(|t| t.tenant_id).collect(),
        tenants_with_active_key: tenants.iter().map(|t| t.tenant_id).collect(),
        operator_key_present: true,
        escrow_recipient_present: None,
        stage_sets_lacking_escrow: None,
    };

    let mut store = MemStore::new(BS as usize);
    let validated = built
        .into_validated(&keys, SliceCheck::Size, &mut store)
        .expect("validate");
    let planned = validated
        .plan(&conn, volume_id, &build_units)
        .expect("plan");
    let ready = match planned.execute(&conn, &mut store).expect("execute") {
        ExecuteOutcome::Ready(r) => r,
        ExecuteOutcome::Interrupted(_) => panic!("harness must reach Ready, got Interrupted"),
        ExecuteOutcome::Aborted(a) => panic!("harness must reach Ready, got Aborted: {}", a.reason),
    };
    let sealed = ready.seal(&mut store).expect("seal");
    match sealed
        .confirm(&conn, &mut store, Tier::Integrity)
        .expect("confirm")
    {
        ConfirmOutcome::Sealed(_) => {}
        ConfirmOutcome::Quarantined(q) => panic!("harness must seal, got {:?}", q.reason),
        ConfirmOutcome::Inconclusive(inc) => panic!(
            "harness must seal, got Inconclusive: {:?}",
            inc.evidence.mismatches
        ),
    }

    // The positions the REAL plan chose, read back from the source catalog —
    // the rebuild must arrive at these same numbers from the tape alone.
    let mut expected_positions = Vec::new();
    for (unit_name, _, _) in UNITS {
        let mut stmt = conn
            .prepare(
                "SELECT CAST(wp.position AS INTEGER)
                 FROM write_positions wp
                 JOIN writes w ON w.id = wp.write_id
                 JOIN stage_slices sl ON sl.id = wp.stage_slice_id
                 JOIN stage_sets ss ON ss.id = sl.stage_set_id
                 JOIN snapshots s ON s.id = ss.snapshot_id
                 JOIN units u ON u.id = s.unit_id
                 WHERE u.name = ?1 ORDER BY sl.slice_number",
            )
            .unwrap();
        let positions: Vec<i64> = stmt
            .query_map(rusqlite::params![unit_name], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        expected_positions.push((unit_name.to_string(), positions));
    }

    SealedVolume {
        label: label.to_string(),
        store,
        source_conn: conn,
        _source_dir: db_dir,
        operator_secret: operator.secret_key,
        escrow_secret: escrow.secret_key,
        escrow_public: escrow.public_key,
        tenant_secret: tenants[0].secret_key.clone(),
        expected_positions,
        expected_plain_hashes,
    }
}

/// Write a secret key to a file in the shape `crypto::keys::read_secret_key`
/// expects, and return its path.
fn key_file(dir: &Path, name: &str, secret: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, format!("# tapectl test key\n{secret}\n")).unwrap();
    p
}

fn fresh_db(dir: &Path) -> rusqlite::Connection {
    db::open(&dir.join("rebuilt.db")).unwrap()
}

/// The resolution `volume::restore::restore` itself performs — called,
/// not copied. The point: a rebuild is only useful if restore's own
/// selection finds the slices. This used to be a verbatim copy of the join;
/// issue #315 put a version selection in front of it
/// (`select_write_positions`), and a copy would have kept passing against a
/// query restore no longer runs.
fn restore_resolution_query(
    conn: &rusqlite::Connection,
    unit_name: &str,
) -> Vec<(i64, String, String)> {
    tapectl::volume::restore::select_write_positions(conn, unit_name, LABEL, None)
        .unwrap_or_else(|e| panic!("restore cannot resolve {unit_name} on {LABEL}: {e}"))
        .positions
        .into_iter()
        .map(|p| (p.slice_number, p.position, p.sha256_plain))
        .collect()
}

fn rebuild(
    conn: &rusqlite::Connection,
    vol: &mut SealedVolume,
    secret: &str,
    scratch: &Path,
) -> tapectl::error::Result<rebuild::RebuildReport> {
    // No medium serial: a `MemStore` has no MAM, and a drive that reports
    // none is an absence, which corroborates against nothing (ADR-0012,
    // issue #193) — the DR shape this suite is about.
    rebuild_observing(conn, vol, secret, scratch, None)
}

/// [`rebuild`], but standing in for a live drive that DID read a medium
/// serial this contact (issue #165's operator-identity resolution: a serial
/// observed now can supersede or corroborate a barcode File 0 recorded at
/// write time). `MemStore` still carries no MAM of its own — this is the
/// caller ASSERTING what a real drive would have reported, exactly as
/// `rebuild_from_volume`'s own `medium_serial` parameter does in production.
fn rebuild_observing(
    conn: &rusqlite::Connection,
    vol: &mut SealedVolume,
    secret: &str,
    scratch: &Path,
    observed_serial: Option<&str>,
) -> tapectl::error::Result<rebuild::RebuildReport> {
    let key_dir = tempfile::tempdir().unwrap();
    let key = key_file(key_dir.path(), "k.age.key", secret);
    let secret_str = tapectl::crypto::keys::read_secret_key(&key)?;
    let identity: tapectl::crypto::identity::AnyIdentity = secret_str.parse().unwrap();
    // The serial the corroboration check takes and the one the contact
    // records are ONE reading (issue #296), so the test supplies it as the
    // MAM reading it is rather than as a bare string.
    let mam = observed_serial.map(|serial| MamInfo {
        serial: Some(serial.to_string()),
        ..MamInfo::default()
    });
    let site = match &mam {
        Some(mam) => ContactSite::new(
            cfg(),
            Operation::CatalogRebuild,
            "memstore",
            Medium::Observed {
                backend: backend(),
                mam,
            },
        ),
        None => ContactSite::new(
            cfg(),
            Operation::CatalogRebuild,
            "memstore",
            Medium::NoBackend,
        ),
    };
    rebuild::rebuild_from_store(
        conn,
        &mut vol.store,
        &[identity],
        Some(&vol.label),
        "recovered",
        Some("lto0"),
        scratch,
        "memstore",
        site,
    )
}

/// Issue #335: a rebuild whose chip serial names no registered cartridge
/// when the contact opens, and which then registers that cartridge itself,
/// leaves its contact row naming the cartridge -- not "medium serial matches
/// no registered cartridge", which stopped being true when it committed.
#[test]
fn a_rebuild_contact_names_the_cartridge_the_rebuild_registered() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    assert_eq!(cartridge_count(&conn), 0, "premise: nothing registered yet");

    let report = rebuild_observing(
        &conn,
        &mut vol,
        &secret,
        scratch.path(),
        Some("REBUILDSERIAL"),
    )
    .unwrap();
    assert!(
        report.cartridge_registered,
        "premise: the rebuild registered it: {report:?}"
    );

    let cartridge_id: i64 = conn
        .query_row(
            "SELECT id FROM cartridges WHERE serial_number = 'REBUILDSERIAL'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let (contact_cartridge, reason): (Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT cartridge_id, identity_reason FROM cartridge_contacts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(contact_cartridge, Some(cartridge_id));
    assert_eq!(
        reason, None,
        "the stale 'matches no registered cartridge' is cleared"
    );
}

/// Issue #296: `catalog rebuild` puts a cartridge in a drive and must say so.
///
/// `operation` and `outcome` are asserted BY VALUE — a row exists either way,
/// and "which command, ending how" is the whole question `cartridge_contacts`
/// was added to answer.
///
/// `volume_id` is NULL by construction and that is the point: the rebuild's
/// premise is that the catalog has no row for this volume yet, so the row it
/// creates is the command's OUTPUT, never an input the contact can reference.
#[test]
fn a_rebuild_records_its_contact_as_catalog_rebuild_ok() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    rebuild(&conn, &mut vol, &secret, scratch.path()).expect("rebuild from a sealed volume");

    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "one command holding the drive is one contact");
    let (operation, outcome, volume_id): (String, Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT operation, outcome, volume_id FROM cartridge_contacts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(operation, "catalog rebuild");
    assert_eq!(outcome.as_deref(), Some("ok"));
    assert_eq!(
        volume_id, None,
        "the volumes row a rebuild creates is its output, not the contact's subject"
    );
}

// ── issue #320: `catalog rebuild` takes ONE post-command health reading ──

/// A log-page source answering from the mhvtl fixture texts: page 0x00
/// lists the three health pages, each read is counted. Written here rather
/// than borrowed because the in-crate `FixtureSource` is `cfg(test)` —
/// which is also a check that the seam is usable from outside the crate.
#[derive(Default)]
struct CountingSource {
    reads: std::collections::BTreeMap<u8, usize>,
}

impl tapectl::tape::log_pages::LogSource for CountingSource {
    fn device_sg(&self) -> &str {
        "/dev/sg-fixture"
    }

    fn read_page(&mut self, page: u8) -> (Vec<String>, std::io::Result<std::process::Output>) {
        use std::os::unix::process::ExitStatusExt;
        *self.reads.entry(page).or_default() += 1;
        let stdout = if page == 0 {
            vec![0x00, 0x00, 0x00, 0x03, 0x02, 0x03, 0x2e]
        } else {
            vec![page, 0x00, 0x00, 0x00]
        };
        (
            vec!["sg_logs".into(), format!("--page=0x{page:02x}")],
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout,
                stderr: Vec::new(),
            }),
        )
    }

    fn decode(&mut self, raw: &[u8]) -> Result<String, String> {
        Ok(match raw[0] & 0x3f {
            0x02 => include_str!("fixtures/sg_logs/mhvtl_td8_sg1/page_0x02.decoded.txt"),
            0x03 => include_str!("fixtures/sg_logs/mhvtl_td8_sg1/page_0x03.decoded.txt"),
            0x2e => include_str!("fixtures/sg_logs/mhvtl_td8_sg1/page_0x2e.decoded.txt"),
            _ => "Supported log pages  [0x0]:\n",
        }
        .to_string())
    }

    fn tool_version(&mut self) -> Option<String> {
        None
    }
}

/// A rebuild through a configured drive takes exactly one sweep and one
/// `restore` reading, both naming its contact — and, like the contact, no
/// volume: the row the rebuild inserts is its output.
#[test]
fn a_rebuild_contact_takes_exactly_one_health_reading() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let key_dir = tempfile::tempdir().unwrap();
    let key = key_file(key_dir.path(), "k.age.key", &secret);
    let identity: tapectl::crypto::identity::AnyIdentity =
        tapectl::crypto::keys::read_secret_key(&key)
            .unwrap()
            .parse()
            .unwrap();

    let mut config = tapectl::config::Config::default();
    let mut bk = backend().clone();
    bk.device_tape = "memstore".to_string();
    config.backends.lto.push(bk);
    let drive = tapectl::tape::drive_identity::DriveIdentity {
        serial: Some("XYZZY_A1".to_string()),
        ..Default::default()
    };
    let src = std::cell::RefCell::new(CountingSource::default());
    rebuild::rebuild_from_store(
        &conn,
        &mut vol.store,
        &[identity],
        Some(LABEL),
        "recovered",
        Some("lto0"),
        scratch.path(),
        "memstore",
        ContactSite::new(
            &config,
            Operation::CatalogRebuild,
            "memstore",
            Medium::NoBackend,
        )
        .with_drive_identity(&drive)
        .with_log_source(&src),
    )
    .expect("rebuild from a sealed volume");

    let reads = src.borrow().reads.clone();
    assert_eq!(
        reads.into_iter().collect::<Vec<_>>(),
        vec![(0x00, 1), (0x02, 1), (0x03, 1), (0x2e, 1)],
        "one sweep: page 0x00 and every page it lists, each once"
    );
    let cid: i64 = conn
        .query_row("SELECT id FROM cartridge_contacts", [], |r| r.get(0))
        .unwrap();
    /// `(contact_id, operation, volume_id, total_uncorrected)`.
    type HealthRow = (Option<i64>, String, Option<i64>, Option<i64>);
    let health: Vec<HealthRow> = conn
        .prepare("SELECT contact_id, operation, volume_id, total_uncorrected FROM health_logs")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        health,
        vec![(Some(cid), "restore".to_string(), None, Some(0))],
        "exactly one reading, of kind 'restore', naming the rebuild's contact"
    );
    let journal: Vec<(Option<i64>, String)> = conn
        .prepare("SELECT contact_id, trigger FROM log_page_journal")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        journal,
        vec![(Some(cid), "catalog rebuild".to_string()); 4],
        "one sweep's journal rows, each naming the contact and the command"
    );
    let drive_serial: Option<String> = conn
        .query_row(
            "SELECT d.serial FROM cartridge_contacts c LEFT JOIN drives d ON d.id = c.drive_id",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(drive_serial.as_deref(), Some("XYZZY_A1"));
}

/// The DR machine this command exists for: keys and no `drive add`. The
/// rebuild SUCCEEDS, and takes no reading — no health row, no journal row —
/// because no configured drive claims the device.
#[test]
fn a_dr_rebuild_with_no_backend_succeeds_and_takes_no_reading() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).expect("the DR rebuild");
    assert!(
        report.volume_inserted,
        "positive control: the rebuild did its work"
    );
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM cartridge_contacts"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM health_logs"), 0);
    assert_eq!(count("SELECT COUNT(*) FROM log_page_journal"), 0);
}

/// The failure half: a rebuild refused because the catalog's cartridge
/// binding disagrees with the drive STILL records the contact, with a
/// non-OK outcome. The contact happened — the tape was read — even though
/// the command then refused.
#[test]
fn a_refused_rebuild_still_records_its_contact_with_a_failed_outcome() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    // A volume row already claiming a DIFFERENT medium serial than the site
    // below reports, so `corroborate_volume` refuses.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
        rusqlite::params![LABEL],
    )
    .unwrap();
    let volume_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('BC-SHELF2', 'LTO-6', 2500000000000, 'SER-SHELF2', 'in_use')",
        [],
    )
    .unwrap();
    let cartridge_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
         VALUES (?1, ?2, 'mam')",
        rusqlite::params![cartridge_id, volume_id],
    )
    .unwrap();

    let key_dir = tempfile::tempdir().unwrap();
    let key = key_file(key_dir.path(), "k.age.key", &secret);
    let secret_str = tapectl::crypto::keys::read_secret_key(&key).unwrap();
    let identity: tapectl::crypto::identity::AnyIdentity = secret_str.parse().unwrap();
    let drive_mam = MamInfo {
        serial: Some("SER-IN-DRIVE".to_string()),
        ..MamInfo::default()
    };
    rebuild::rebuild_from_store(
        &conn,
        &mut vol.store,
        &[identity],
        Some(LABEL),
        "recovered",
        Some("lto0"),
        scratch.path(),
        "memstore",
        ContactSite::new(
            cfg(),
            Operation::CatalogRebuild,
            "memstore",
            Medium::Observed {
                backend: backend(),
                mam: &drive_mam,
            },
        ),
    )
    .expect_err("the catalog's binding and the drive disagree");

    let (operation, outcome, cartridge): (String, Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT operation, outcome, cartridge_id FROM cartridge_contacts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(operation, "catalog rebuild");
    assert_eq!(outcome.as_deref(), Some("failed"));
    assert_eq!(
        cartridge, None,
        "the serial the drive reported matches no registered cartridge, which is an \
         honest absence, not the shelf's belief about which tape this is"
    );
}

#[test]
fn a_rebuilt_catalog_satisfies_the_query_restore_actually_uses() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report =
        rebuild(&conn, &mut vol, &secret, scratch.path()).expect("rebuild from a sealed volume");

    assert_eq!(report.label, LABEL);
    assert!(report.volume_inserted);
    assert!(report.had_catalog_db);
    assert_eq!(report.units, UNITS.len());
    assert!(
        report.units_without_tenant_envelope.is_empty(),
        "every unit is in a tenant envelope on this tape: {:?}",
        report.units_without_tenant_envelope
    );

    for (unit_name, expected) in &vol.expected_positions {
        let rows = restore_resolution_query(&conn, unit_name);
        assert_eq!(
            rows.len(),
            expected.len(),
            "unit {unit_name}: restore's own query found {} slices, expected {}",
            rows.len(),
            expected.len()
        );
        let got: Vec<i64> = rows
            .iter()
            .map(|(_, pos, _)| pos.parse().unwrap())
            .collect();
        assert_eq!(
            &got, expected,
            "unit {unit_name}: rebuilt tape positions disagree with what the write plan chose"
        );
    }
}

/// Issue #158 (revisited for #242): a label that already exists in the
/// catalog with a non-sealed status (an imported `active` row) must not be
/// silently reused as if it were `sealed`, and must not be silently
/// rewritten to `sealed` either. The rebuild still has to attach every row
/// it can — the mismatch is reported, not treated as a reason to stop
/// short.
///
/// This test now covers the `observed_condition` half specifically (ADR-0012's
/// 2026-09-17 amendment, issue #242): a `quarantined` condition a failed
/// `volume verify` produced deliberately, before the database that recorded
/// WHY was lost. Since that amendment a verify-quarantined row's `status`
/// stays `sealed` — so this scenario no longer trips
/// `volume_status_mismatch` at all; `volume_condition_mismatch` is the field
/// that must catch it. See
/// `rebuild_onto_an_active_row_reports_the_status_mismatch_and_leaves_it_alone`
/// just below for the `status` half this test used to cover as a side
/// effect of using `quarantined` as its vehicle.
#[test]
fn rebuild_onto_a_quarantined_row_reports_the_mismatch_and_leaves_the_status_alone() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    // The destination catalog already knows this label, and quarantined its
    // CONDITION — a fact an operator established on purpose (e.g. a prior
    // failed `volume verify`), before the database that recorded WHY was
    // lost. `status` stays `sealed`, per the 2026-09-17 amendment.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, \
         status, observed_condition)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000, 'sealed', 'quarantined')",
        rusqlite::params![LABEL],
    )
    .unwrap();

    let report =
        rebuild(&conn, &mut vol, &secret, scratch.path()).expect("rebuild onto an existing row");

    assert!(
        !report.volume_inserted,
        "the row already existed — rebuild must not insert a second one"
    );
    assert_eq!(
        report.volume_status_mismatch, None,
        "status genuinely did not mismatch here -- it stayed 'sealed' (issue #242)"
    );
    assert_eq!(
        report.volume_condition_mismatch,
        Some("quarantined".to_string()),
        "the pre-existing non-ok condition must be surfaced on the report"
    );

    let (status, condition): (String, String) = conn
        .query_row(
            "SELECT status, observed_condition FROM volumes WHERE label = ?1",
            rusqlite::params![LABEL],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "sealed");
    assert_eq!(
        condition, "quarantined",
        "the ratified minimum is report-only: rebuild must never overwrite an \
         operator-established condition on the strength of its own evidence"
    );

    // The mismatch is reported, but the rebuild still did its job: every
    // unit's slices resolve through the exact join `restore` uses.
    for (unit_name, expected) in &vol.expected_positions {
        let rows = restore_resolution_query(&conn, unit_name);
        assert_eq!(
            rows.len(),
            expected.len(),
            "unit {unit_name}: a status mismatch must not stop the rebuild short"
        );
    }
}

/// The `status` half of issue #158, isolated from `observed_condition`
/// entirely: an imported `active` row is exactly the OTHER pre-existing
/// non-sealed shape the doc comment above names, and it must still be
/// surfaced via `volume_status_mismatch` and left alone, the same as before
/// issue #242 split the two facts apart.
#[test]
fn rebuild_onto_an_active_row_reports_the_status_mismatch_and_leaves_it_alone() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    // The destination catalog already knows this label as an IMPORTED
    // volume (`tapectl import`), never sealed by a v2 write session here.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000, 'active')",
        rusqlite::params![LABEL],
    )
    .unwrap();

    let report =
        rebuild(&conn, &mut vol, &secret, scratch.path()).expect("rebuild onto an existing row");

    assert!(
        !report.volume_inserted,
        "the row already existed — rebuild must not insert a second one"
    );
    assert_eq!(
        report.volume_status_mismatch,
        Some("active".to_string()),
        "the pre-existing non-sealed status must be surfaced on the report"
    );
    assert_eq!(
        report.volume_condition_mismatch, None,
        "the condition genuinely did not mismatch here -- it stayed 'ok'"
    );

    let (status, condition): (String, String) = conn
        .query_row(
            "SELECT status, observed_condition FROM volumes WHERE label = ?1",
            rusqlite::params![LABEL],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        status, "active",
        "the ratified minimum is report-only: rebuild must never overwrite an \
         operator-established status on the strength of its own evidence"
    );
    assert_eq!(condition, "ok");

    for (unit_name, expected) in &vol.expected_positions {
        let rows = restore_resolution_query(&conn, unit_name);
        assert_eq!(
            rows.len(),
            expected.len(),
            "unit {unit_name}: a status mismatch must not stop the rebuild short"
        );
    }
}

/// The trap the #72 retrieval guide names: slice number is not tape position,
/// and slices do not start at 0. A rebuild that stored the slice number in
/// `write_positions.position` would restore the wrong files, and every other
/// assertion here would still pass.
#[test]
fn write_positions_record_the_tape_position_not_the_slice_number() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let rows = restore_resolution_query(&conn, UNITS[0].0);
    assert_eq!(rows.len(), 2);
    for (slice_number, position, _) in &rows {
        let pos: i64 = position.parse().unwrap();
        assert!(
            pos > *slice_number,
            "slice {slice_number} landed at position {pos}: data slices sit after the \
             envelopes, so a position equal to the slice number means the two were confused"
        );
    }
}

/// `sha256_plain` is on NEITHER the front index (sacred invariant) nor the
/// on-tape `catalog.db` — only the envelope manifest has it. If a rebuild
/// ever sourced slices from the front index, this is what would go missing.
#[test]
fn slice_plaintext_hashes_survive_the_rebuild() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    for (unit_name, expected) in &vol.expected_plain_hashes {
        let rows = restore_resolution_query(&conn, unit_name);
        let (_, _, sha_plain) = &rows[0];
        assert_eq!(
            sha_plain, expected,
            "unit {unit_name}: slice 1's sha256_plain did not survive the rebuild"
        );
    }
}

/// The operator manifest files every unit under the placeholder tenant
/// `"operator"`. Real ownership is only in the tenant envelopes, so a rebuild
/// that read the operator envelope alone would file the whole tape under one
/// invented tenant.
#[test]
fn units_are_filed_under_their_real_tenants_not_the_operator_placeholder() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    for (unit_name, tenant_name, _) in UNITS {
        let got: String = conn
            .query_row(
                "SELECT t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
                 WHERE u.name = ?1",
                rusqlite::params![unit_name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(&got, tenant_name, "unit {unit_name} was filed under {got}");
    }
    let operator_tenant: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tenants WHERE name = 'operator'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        operator_tenant, 0,
        "\"operator\" is the manifest's placeholder for the all-units envelope, \
         not a tenant a rebuild should create"
    );
}

/// #383 review: a rebuilt catalog files units under tenants it holds no key
/// rows for (`ensure_tenant`), while each stage set comes back with its
/// recipient list. "The catalog holds none of the tenant's keys" is not "the
/// tenant cannot open the copy": `tenancy` must not judge it, or `audit`
/// tells the operator after a disaster to re-stage every copy in the
/// archive, when the fix is `key import`. Positive control: a key row that
/// is NOT in the list is judged (the path is exercised), and importing the
/// tenant's real public key clears it.
#[test]
fn a_rebuilt_catalog_with_no_tenant_keys_reports_no_tenancy_disagreement() {
    use tapectl::policy::tenancy::{
        disagreements, tenant_directory, written_stage_sets, Disagreement,
    };
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let key_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
             WHERE t.name IN ('alpha', 'bravo')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(key_rows, 0, "the shape this test is about: keyless tenants");
    let stage_set_disagreements = |conn: &rusqlite::Connection, unit_name: &str| -> usize {
        let unit = db::queries::get_unit_by_name(conn, unit_name)
            .unwrap()
            .unwrap();
        let tenants = tenant_directory(conn).unwrap();
        let (name, keys) = &tenants[&unit.tenant_id];
        let written = written_stage_sets(conn, None).unwrap();
        let mine = written.get(&unit.id).map(Vec::as_slice).unwrap_or_default();
        disagreements(&unit, name, keys, mine)
            .into_iter()
            .filter(|d| matches!(d, Disagreement::StageSet { .. }))
            .count()
    };
    for (unit_name, _, _) in UNITS {
        assert_eq!(
            stage_set_disagreements(&conn, unit_name),
            0,
            "{unit_name}: a keyless tenant is not judged"
        );
    }

    // Positive control: alpha now holds a key, and not the one its copies
    // were encrypted to.
    let alpha: i64 = conn
        .query_row("SELECT id FROM tenants WHERE name = 'alpha'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let stranger = generate_keypair();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key)
         VALUES (?1, 'alpha-other', ?2, ?3)",
        rusqlite::params![alpha, stranger.fingerprint, stranger.public_key],
    )
    .unwrap();
    assert_eq!(stage_set_disagreements(&conn, "photos/2019"), 1);

    // `key import` of alpha's real public key: the copy is alpha's again.
    let alpha_public: String = vol
        .source_conn
        .query_row(
            "SELECT k.public_key FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
             WHERE t.name = 'alpha'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key)
         VALUES (?1, 'alpha-imported', 'fp-alpha-imported', ?2)",
        rusqlite::params![alpha, alpha_public],
    )
    .unwrap();
    assert_eq!(stage_set_disagreements(&conn, "photos/2019"), 0);
}

/// The per-file index exists only in the operator envelope's `catalog.db`.
#[test]
fn the_file_index_comes_back_from_the_operator_catalog_db() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(report.files, UNITS.len() * 2);
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_versions fv JOIN snapshots s ON s.id = fv.snapshot_id
             JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
            rusqlite::params![UNITS[0].0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);

    // `source_path` is NOT NULL and lives only in catalog.db — a rebuild
    // without it must say so rather than invent one.
    let source: String = conn
        .query_row(
            "SELECT s.source_path FROM snapshots s JOIN units u ON u.id = s.unit_id
             WHERE u.name = ?1",
            rusqlite::params![UNITS[0].0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(source, format!("/src/{}", UNITS[0].0));
}

/// ADR-0012 2026-10-12 item 48 (#381's on-tape half): a rebuilt catalog
/// keeps each entry's kind and link target, so a symlink and a FIFO come
/// back as what the walk recorded, not as regular files with data.
#[test]
fn a_rebuilt_catalog_keeps_each_kind_and_link_target() {
    use db::files::FileKind;
    let unit = UNITS[0].0;
    {
        WITH_LINK_AND_SPECIAL.with(|w| w.set(true));
        let mut vol = build_sealed_volume_with(CatalogDb::New);
        WITH_LINK_AND_SPECIAL.with(|w| w.set(false));
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        let scratch = tempfile::tempdir().unwrap();
        let secret = vol.operator_secret.clone();
        let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
        assert_eq!(report.files, UNITS.len() * 2 + 3, "every row came back");

        let rows: Vec<(String, FileKind, Option<String>, bool)> = conn
            .prepare(
                "SELECT p.path, fv.kind, fv.link_target, fv.sha256 IS NOT NULL
                 FROM file_versions fv JOIN paths p ON p.id = fv.path_id
                 WHERE p.path LIKE ?1 || '/%' ORDER BY p.path",
            )
            .unwrap()
            .query_map(rusqlite::params![unit], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (format!("{unit}/file0.bin"), FileKind::Regular, None, true),
                (format!("{unit}/file1.bin"), FileKind::Regular, None, true),
                (
                    format!("{unit}/latest"),
                    FileKind::Symlink,
                    Some("file0.bin".to_string()),
                    false
                ),
                (
                    format!("{unit}/odd"),
                    FileKind::Symlink,
                    Some("\\xfe\\xfdthere".to_string()),
                    false
                ),
                (format!("{unit}/pipe"), FileKind::Special, None, false),
            ]
        );
    }
}

/// Issue #381: a rebuilt version re-staged from source content-validates its
/// regular files. Rebuild used to leave `files.file_type` NULL, and staging
/// validates only `file_type = 'regular'`, so it planned zero files: the
/// size check and the sha256 baseline from the tape were both skipped and
/// the stage went ahead on whatever the source held. Driven through
/// `stage_create` itself, so the check is the one an operator runs.
#[test]
fn a_rebuilt_version_restaged_from_source_validates_its_regular_files() {
    let err = restage_a_rebuilt_version(|_| ());
    assert!(
        err.contains("BITROT") && err.contains(&format!("{}/file", UNITS[0].0)),
        "the refusal names the file whose bytes changed: {err}"
    );
}

/// Review 18 F2 on a rebuilt version: the target the tape's catalog gave back
/// is what a link is compared with. A link that leads where it did, one that
/// is not UTF-8 among them, passes the scan (the files' own bytes are refused
/// after it, as above); one that leads elsewhere is refused.
#[test]
fn a_rebuilt_version_restaged_from_source_holds_a_link_to_its_target() {
    use std::os::unix::ffi::OsStrExt;
    let unit = UNITS[0].0;
    let with = |latest: &str| {
        WITH_LINK_AND_SPECIAL.with(|w| w.set(true));
        let err = restage_a_rebuilt_version(|src| {
            let at = |name: &str| src.join(format!("{unit}/{name}"));
            let odd = std::ffi::OsStr::from_bytes(b"\xfe\xfdthere");
            std::os::unix::fs::symlink(latest, at("latest")).unwrap();
            std::os::unix::fs::symlink(odd, at("odd")).unwrap();
            assert!(std::process::Command::new("mkfifo")
                .arg(at("pipe"))
                .status()
                .unwrap()
                .success());
        });
        WITH_LINK_AND_SPECIAL.with(|w| w.set(false));
        err
    };
    let same = with("file0.bin");
    assert!(same.contains("BITROT"), "{same}");
    let moved = with("file1.bin");
    assert!(
        moved.contains(&format!(
            "DIRTY: symbolic link changed since the snapshot: {unit}/latest leads to file1.bin, \
             and led to file0.bin"
        )),
        "{moved}"
    );
}

/// The refusal of `stage create` for a version rebuilt from a tape alone,
/// staged from a source whose files have the recorded sizes and other bytes,
/// and what `more` puts there.
fn restage_a_rebuilt_version(more: impl Fn(&std::path::Path)) -> String {
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    let home = tempfile::tempdir().unwrap();
    let paths = tapectl::config::TapectlPaths::new(home.path().join("home"));
    paths.ensure_dirs().unwrap();
    let conn = db::open(&paths.db_file).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let unit = UNITS[0].0;
    let (snapshot_id, tenant_id): (i64, i64) = conn
        .query_row(
            "SELECT s.id, u.tenant_id FROM snapshots s JOIN units u ON u.id = s.unit_id
                 WHERE u.name = ?1",
            rusqlite::params![unit],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    // The source, at the recorded paths and sizes, holding other bytes
    // than the tape's baseline hashes describe.
    let src = tempfile::tempdir().unwrap();
    for n in 0..2u8 {
        let p = src.path().join(format!("{unit}/file{n}.bin"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, vec![b'x'; 100 + n as usize]).unwrap();
    }
    more(src.path());

    // What a rebuild cannot give back and a stage needs (#137: no tape
    // records a recipient list): the tenant's key, an operator and the
    // escrow recipient, as the operator registers them again. The
    // version's source is where the operator put it back.
    let key = |tenant: i64, alias: &str| {
        let kp = generate_keypair();
        conn.execute(
            "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key,
                                              key_type, is_active)
                 VALUES (?1, ?2, ?3, ?4, 'primary', 1)",
            rusqlite::params![tenant, alias, kp.fingerprint, kp.public_key],
        )
        .unwrap();
    };
    key(tenant_id, "tenant-again");
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('op-again', 1, 'active')",
        [],
    )
    .unwrap();
    key(conn.last_insert_rowid(), "op-again");
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('escrow-again', 0, 'active')",
        [],
    )
    .unwrap();
    let escrow = generate_keypair();
    db::queries::insert_escrow_key(
        &conn,
        conn.last_insert_rowid(),
        "escrow-again",
        &escrow.fingerprint,
        &escrow.public_key,
        None,
    )
    .unwrap();
    // The fixture's tape counts its two files whatever else it lists.
    conn.execute(
        "UPDATE snapshots SET source_path = ?1,
                file_count = (SELECT COUNT(*) FROM file_versions WHERE snapshot_id = ?2)
          WHERE id = ?2",
        rusqlite::params![src.path().to_str().unwrap(), snapshot_id],
    )
    .unwrap();
    let mut config = tapectl::config::Config::default();
    config.staging.directory = home.path().join("staging").to_string_lossy().into_owned();
    std::fs::create_dir_all(&config.staging.directory).unwrap();

    staging::stage_create(&conn, &paths, &config, snapshot_id, true)
        .err()
        .unwrap_or_else(|| {
            panic!(
                "a rebuilt version must be content-validated against the tape's \
                     sha256 baseline, so changed bytes are refused"
            )
        })
        .to_string()
}

/// ADR-0012 item 258(d): every operator envelope this tapectl writes carries
/// `catalog.db` (§1.4). A tape whose envelope has none (tapes before #83) is
/// refused, naming what is missing, and nothing of it is recorded.
#[test]
fn a_tape_without_a_catalog_db_refuses_the_rebuild() {
    let mut vol = build_sealed_volume(false);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a tape without catalog.db is refused")
        .to_string();
    assert!(
        err.contains("carries no catalog.db") && err.contains("§1.4"),
        "{err}"
    );
    assert!(
        !err.contains("cross-volume index"),
        "only what is missing is named: {err}"
    );
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "nothing was written, but {table} has {n} row(s)");
    }
}

/// The front index of a `MemStore` tape, parsed from its recorded bytes.
fn front_index_of(vol: &SealedVolume) -> Vec<tapectl::volume::format::ParsedIndexEntry> {
    let raw = &vol.store.files[3];
    let text = String::from_utf8_lossy(raw);
    tapectl::volume::format::parse_front_index(text.trim_end_matches('\0'))
        .expect("front index parses")
}

/// Flip one byte in the middle of tape file `pos`'s ciphertext: age still
/// matches the key from the header, and the payload no longer authenticates.
fn damage_file(vol: &mut SealedVolume, pos: i32, size: u64) {
    vol.store.files[pos as usize][size as usize / 2] ^= 0xff;
}

/// `volume-format-v2.md` §1.3 (#418 item 2): a damaged tenant envelope falls
/// back to its backup copy, so the rebuild lists no envelope as unreadable
/// and finds every unit's tenant envelope.
#[test]
fn a_damaged_tenant_envelope_is_read_from_its_backup() {
    let mut vol = build_sealed_volume(true);
    let fi = front_index_of(&vol);
    let primaries: Vec<_> = fi
        .iter()
        .filter(|e| e.type_label == "tenant_envelope")
        .cloned()
        .collect();
    assert_eq!(primaries.len(), 2, "alpha and bravo");
    for p in &primaries {
        let backup = fi
            .iter()
            .find(|e| {
                e.type_label == "tenant_envelope_backup" && e.sha256_encrypted == p.sha256_encrypted
            })
            .expect("every tenant envelope has a backup on tape");
        assert!(backup.position > p.position);
        damage_file(&mut vol, p.position, p.size_bytes.unwrap());
    }

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("both tenant envelopes are damaged, and both backups are whole");
    assert!(
        report.unreadable_tenant_envelopes.is_empty(),
        "every backup was read: {:?}",
        report.unreadable_tenant_envelopes
    );
    assert!(
        report.units_without_tenant_envelope.is_empty(),
        "{:?}",
        report.units_without_tenant_envelope
    );
    for (unit_name, tenant_name, _) in UNITS {
        let got: String = conn
            .query_row(
                "SELECT t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
                 WHERE u.name = ?1",
                rusqlite::params![unit_name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(&got, tenant_name, "unit {unit_name}");
    }
}

/// Damage every `-> mlkem768x25519` recipient stanza in tape file `pos`'s
/// age header (item 336: everything is sealed to post-quantum recipients):
/// the first base64 character of each stanza body (the wrapped file key) is
/// swapped for another valid one. The header still parses, but no key
/// unwraps — and age 0.13 reports a stanza whose wrapped key fails to open
/// exactly as it reports a stanza for someone else, `NoMatchingKeys`. So the only
/// thing that tells this damage from "not your envelope" is the front
/// index's hash of the bytes.
fn damage_stanzas(vol: &mut SealedVolume, pos: i32) {
    let file = &mut vol.store.files[pos as usize];
    let header_end = file
        .windows(5)
        .position(|w| w == b"\n--- ")
        .expect("an age header ends in its MAC line");
    let mut flipped = 0;
    let mut at = 0;
    while let Some(off) = file[at..header_end]
        .windows(18)
        .position(|w| w == b"-> mlkem768x25519 ")
    {
        let stanza = at + off;
        let body = stanza
            + file[stanza..header_end]
                .iter()
                .position(|b| *b == b'\n')
                .expect("a stanza line ends in a newline")
            + 1;
        file[body] = if file[body] == b'A' { b'B' } else { b'A' };
        flipped += 1;
        at = body;
    }
    assert!(
        flipped > 0,
        "tape file {pos} has no mlkem768x25519 stanza to damage"
    );
}

/// The envelope of `kind` and its backup (same front-index hash).
fn envelope_pair(
    vol: &SealedVolume,
    kind: &str,
) -> (
    tapectl::volume::format::ParsedIndexEntry,
    tapectl::volume::format::ParsedIndexEntry,
) {
    let fi = front_index_of(vol);
    let primary = fi
        .iter()
        .find(|e| e.type_label == kind)
        .unwrap_or_else(|| panic!("no {kind} on tape"))
        .clone();
    let backup = fi
        .iter()
        .find(|e| {
            e.type_label == format!("{kind}_backup")
                && e.sha256_encrypted == primary.sha256_encrypted
        })
        .unwrap_or_else(|| panic!("no backup of the {kind} on tape"))
        .clone();
    (primary, backup)
}

fn assert_tenant_ownership(conn: &rusqlite::Connection) {
    for (unit_name, tenant_name, _) in UNITS {
        let got: String = conn
            .query_row(
                "SELECT t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
                 WHERE u.name = ?1",
                rusqlite::params![unit_name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(&got, tenant_name, "unit {unit_name}");
    }
}

/// `volume-format-v2.md` §1.3: a copy that "does not match the front index's
/// hash" falls back to its backup. Damage to the operator envelope's
/// recipient stanzas reads, to age, like a key that is not a recipient — and
/// a rebuild that believed age would refuse the operator key as a tenant key
/// instead of reading `operator_envelope_backup`.
#[test]
fn an_operator_envelope_damaged_in_its_stanzas_is_read_from_its_backup() {
    let mut vol = build_sealed_volume(true);
    let (primary, _) = envelope_pair(&vol, "operator_envelope");
    damage_stanzas(&mut vol, primary.position);

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("the primary's stanzas are damaged, and its backup is whole");
    assert_tenant_ownership(&conn);
    assert_restorable_from(&conn, &mut vol);
}

/// The same stanza damage on every tenant envelope's primary: each is read
/// from its backup, not quietly counted as an envelope the operator key does
/// not open, nor listed as unreadable.
#[test]
fn a_tenant_envelope_damaged_in_its_stanzas_is_read_from_its_backup() {
    let mut vol = build_sealed_volume(true);
    let primaries: Vec<_> = front_index_of(&vol)
        .into_iter()
        .filter(|e| e.type_label == "tenant_envelope")
        .collect();
    assert_eq!(primaries.len(), 2, "alpha and bravo");
    for p in &primaries {
        damage_stanzas(&mut vol, p.position);
    }

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("both primaries' stanzas are damaged, and both backups are whole");
    assert!(
        report.unreadable_tenant_envelopes.is_empty(),
        "every backup was read: {:?}",
        report.unreadable_tenant_envelopes
    );
    assert!(
        report.units_without_tenant_envelope.is_empty(),
        "{:?}",
        report.units_without_tenant_envelope
    );
    assert_tenant_ownership(&conn);
}

/// Positive control for the two above: a primary that does not read whole
/// and a backup whose stanzas are damaged leave no good copy. The backup's
/// "no matching key" must not clear the primary's failure, nor read as a
/// tenant key — the rebuild fails, naming both copies.
#[test]
fn a_damaged_primary_and_a_backup_damaged_in_its_stanzas_fail_the_rebuild() {
    let mut vol = build_sealed_volume(true);
    let (primary, backup) = envelope_pair(&vol, "operator_envelope");
    damage_file(&mut vol, primary.position, primary.size_bytes.unwrap());
    damage_stanzas(&mut vol, backup.position);

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("no whole copy of the operator envelope is left");
    let msg = err.to_string();
    assert!(
        msg.contains(&format!(
            "the operator_envelope at position {} could not be opened, \
             and neither could its backup copy at position {}",
            primary.position, backup.position
        )),
        "the error names both copies: {msg}"
    );
    assert!(
        msg.contains("does not match the front index"),
        "the backup's damage is named as damage: {msg}"
    );
    assert!(
        !msg.contains("neither an operator key nor the escrow key"),
        "damage is not a tenant key: {msg}"
    );
}

/// Review 15 Q12 (SC2-1, ADR-0012 item 365): a tape that gives a unit the
/// catalog holds (by uuid) another name or owner is reported, both sides,
/// and the catalog is left as it is; the control, a re-run over an
/// unchanged catalog, reports nothing.
#[test]
fn a_tape_that_disagrees_on_a_units_name_or_owner_is_reported_not_applied() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    let again = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(again.units_disagreeing.is_empty(), "{again:?}");

    let (uuid, name, tenant): (String, String, String) = conn
        .query_row(
            "SELECT u.uuid, u.name, t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
             ORDER BY u.id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('newowner', 0, 'active')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE units SET name = 'renamed', tenant_id = (SELECT id FROM tenants
                                                        WHERE name = 'newowner')
         WHERE uuid = ?1",
        rusqlite::params![uuid],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(report.units_disagreeing.len(), 1, "{report:?}");
    let d = &report.units_disagreeing[0];
    assert_eq!(
        (
            d.uuid.as_str(),
            d.catalog_name.as_str(),
            d.tape_name.as_str(),
            d.catalog_tenant.as_str(),
            d.tape_tenant.as_deref()
        ),
        (
            uuid.as_str(),
            "renamed",
            name.as_str(),
            "newowner",
            Some(tenant.as_str())
        )
    );
    assert!(
        d.describe().contains("tapectl tenant reassign"),
        "{}",
        d.describe()
    );
    // Left as the catalog has it.
    let kept: (String, String) = conn
        .query_row(
            "SELECT u.name, t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
             WHERE u.uuid = ?1",
            rusqlite::params![uuid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(kept, ("renamed".to_string(), "newowner".to_string()));
}

/// Idempotence is the property that makes a rebuild safe to run across a
/// shelf of cartridges, twice, in any order.
#[test]
fn rebuilding_the_same_volume_twice_changes_nothing_the_second_time() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let first = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(!first.is_noop());

    let counts_after_first = row_counts(&conn);
    let second = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert!(
        second.is_noop(),
        "a second rebuild inserted rows: {second:?}"
    );
    assert_eq!(
        counts_after_first,
        row_counts(&conn),
        "a second rebuild changed the catalog"
    );
    assert!(
        second.volume_status_mismatch.is_none(),
        "the first rebuild's row is already sealed — a second run must not \
         report a mismatch against itself: {second:?}"
    );
    assert!(
        second.volume_sealed_at_mismatch.is_none(),
        "the first rebuild recorded the tape's own seal time — a second run must \
         not report it as disagreeing with itself: {second:?}"
    );
}

// ---- issue #305: a rebuilt tape is dated by its own bytes -----------------

/// The seal marker's `sealed_at` exactly as the tape carries it, in the
/// catalog's form — read from the last file the write session left in the
/// store, not from anything the rebuild computed.
fn tape_sealed_at(vol: &SealedVolume) -> String {
    let seal = String::from_utf8_lossy(vol.store.files.last().expect("a sealed tape"));
    let parsed = tapectl::volume::format::parse_seal_marker(&seal).expect("the seal parses");
    tapectl::volume::format::catalog_timestamp(&parsed.sealed_at).expect("RFC 3339")
}

type VolumeDates = (String, Option<String>, Option<String>, Option<String>, i64);

fn volume_dates(conn: &rusqlite::Connection, label: &str) -> VolumeDates {
    conn.query_row(
        "SELECT created_at, first_write, last_write, sealed_at, num_data_files
         FROM volumes WHERE label = ?1",
        rusqlite::params![label],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

/// Issue #305: a volume row a rebuild INSERTS takes its dates from the tape —
/// File 0's `created_at` (when the write was planned) for `created_at` and
/// `first_write`, the seal marker's `sealed_at` for `sealed_at` and
/// `last_write` — and its data-file count from the front index. Before, it
/// read as created on the day of the rebuild, never written, never sealed.
#[test]
fn a_rebuilt_volume_is_dated_by_its_own_file_0_and_seal_marker() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let sealed = tape_sealed_at(&vol);

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(report.volume_inserted);

    let (created, first, last, sealed_at, data_files) = volume_dates(&conn, LABEL);
    // `build_tape` writes File 0 with created_at = "2026-09-11T00:00:00Z".
    assert_eq!(created, "2026-09-11 00:00:00");
    assert_eq!(first.as_deref(), Some("2026-09-11 00:00:00"));
    assert_eq!(sealed_at.as_deref(), Some(sealed.as_str()));
    assert_eq!(last.as_deref(), Some(sealed.as_str()));
    let slices: usize = vol.expected_positions.iter().map(|(_, p)| p.len()).sum();
    assert_eq!(data_files, slices as i64, "one per data slice on the tape");

    // The report carries what the tape said, for the operator to read.
    assert_eq!(report.written_at.as_deref(), Some("2026-09-11 00:00:00"));
    assert_eq!(report.sealed_at.as_deref(), Some(sealed.as_str()));
    // The fixture writes `mam_loads: 0`, the writer's "unknown".
    assert_eq!(report.load_count_at_write, None);
}

/// #548 (D18): a rebuilt volume row names the script its tape carries at
/// file 2, read from the front index entry the rebuild already holds (no
/// extra tape read), so a drill on a rebuilt catalog is not blind.
#[test]
fn a_rebuilt_volume_records_the_script_its_front_index_names() {
    use sha2::{Digest, Sha256};
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    // File 2 is RESTORE.sh, zero-padded to the store's block on the store.
    let script = tapectl::volume::heir::RESTORE_SH.as_bytes();
    assert_eq!(&vol.store.files[2][..script.len()], script);
    let want = format!("{:x}", Sha256::digest(&vol.store.files[2][..script.len()]));

    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let got: Option<String> = conn
        .query_row(
            "SELECT restore_sh_sha256 FROM volumes WHERE label = ?1",
            rusqlite::params![LABEL],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(got, Some(want));
}

/// The control: a tape whose File 0 carries no `created_at` and which has
/// no seal marker still rebuilds — the dates are simply absent (`created_at`
/// falls back to the row's own default, the rebuild time), never invented.
/// Without this, the test above could not tell "read the tape" from "wrote
/// a plausible constant".
#[test]
fn a_tape_without_the_dates_rebuilds_with_them_absent() {
    let mut vol = build_sealed_volume(true);
    // File 0 without its created_at line (same length, so nothing else in
    // the file moves), and no seal marker: an unsealed tape.
    let thunk = String::from_utf8(vol.store.files[0].clone()).unwrap();
    let line = thunk
        .lines()
        .find(|l| l.starts_with("created_at = "))
        .expect("File 0 carries created_at")
        .to_string();
    vol.store.files[0] = thunk
        .replacen(&line, &" ".repeat(line.len()), 1)
        .into_bytes();
    vol.store.files.pop();
    vol.store.syncs.pop();

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("a missing date is an absence, never a reason to refuse");

    let (created, first, last, sealed_at, _) = volume_dates(&conn, LABEL);
    assert_ne!(created, "2026-09-11 00:00:00");
    assert_eq!(first, None);
    assert_eq!(last, None);
    assert_eq!(sealed_at, None);
    assert_eq!(report.written_at, None);
    assert_eq!(report.sealed_at, None);
}

/// A row the rebuild merely FINDS is never edited (#158): when its recorded
/// seal time disagrees with the tape's, the report says so and the row
/// keeps its own.
#[test]
fn rebuild_onto_a_row_with_another_seal_time_reports_it_and_leaves_it_alone() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status, sealed_at)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000, 'sealed', '2020-01-01 00:00:00')",
        rusqlite::params![LABEL],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(!report.volume_inserted);
    assert_eq!(
        report.volume_sealed_at_mismatch.as_deref(),
        Some("2020-01-01 00:00:00")
    );
    assert_eq!(
        report.sealed_at.as_deref(),
        Some(tape_sealed_at(&vol).as_str())
    );
    let (_, _, _, sealed_at, _) = volume_dates(&conn, LABEL);
    assert_eq!(sealed_at.as_deref(), Some("2020-01-01 00:00:00"));
}

fn row_counts(conn: &rusqlite::Connection) -> Vec<(String, i64)> {
    [
        "tenants",
        "units",
        "snapshots",
        "stage_sets",
        "stage_slices",
        "volumes",
        "writes",
        "write_positions",
        "paths",
        "file_versions",
        // Issue #165: without these two, the idempotence test below proves
        // nothing about the cartridge writes a rebuild now makes.
        "cartridges",
        "cartridge_volumes",
    ]
    .iter()
    .map(|t| {
        let n: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
            .unwrap();
        (t.to_string(), n)
    })
    .collect()
}

// ── Issue #165: catalog rebuild binds the cartridge it observed ──────────

fn cartridge_row(
    conn: &rusqlite::Connection,
    barcode: &str,
) -> (String, Option<String>, String, String, i64) {
    conn.query_row(
        "SELECT barcode, serial_number, status, media_type, nominal_capacity
         FROM cartridges WHERE barcode = ?1",
        rusqlite::params![barcode],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap_or_else(|e| panic!("no cartridge row \"{barcode}\": {e}"))
}

fn open_mount_cartridge(conn: &rusqlite::Connection, volume_label: &str) -> Option<String> {
    conn.query_row(
        "SELECT c.barcode FROM cartridge_volumes cv
         JOIN cartridges c ON c.id = cv.cartridge_id
         JOIN volumes v ON v.id = cv.volume_id
         WHERE v.label = ?1 AND cv.unmounted_at IS NULL",
        rusqlite::params![volume_label],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}

fn cartridge_count(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM cartridges", [], |r| r.get(0))
        .unwrap()
}

/// The defect itself, fixed: before issue #165, `insert_all` wrote a
/// `volumes` row and its unit chain and NOTHING else — no `cartridges` row,
/// no `cartridge_volumes` mount, so a recovered tape could never be
/// re-bound. This is the `mam`-identity path (ADR-0012): File 0's own chip
/// serial names a cartridge nothing in the catalog knows yet.
#[test]
fn a_rebuild_registers_the_cartridge_file_0_names_and_binds_the_volume_to_it() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    // ADR-0012 item 226: File 0's volume label is the barcode, as at
    // `volume init` (item 219); the chip serial stays the identity.
    let (barcode, serial, status, media_type, capacity) = cartridge_row(&conn, LABEL);
    assert_eq!(barcode, LABEL);
    assert_eq!(serial.as_deref(), Some("REBUILDSERIAL"));
    assert_eq!(status, "in_use");
    assert_eq!(media_type, "LTO-6");
    // Issue #210: the generation table's native LTO-6 figure, never the
    // volume's resolved capacity (2_400_000_000, mhvtl's fiction) that File
    // 0's `nominal_capacity_bytes` carries here.
    assert_eq!(
        capacity,
        tapectl::media::Generation::Lto6.native_capacity_bytes() as i64
    );
    assert_eq!(cartridge_count(&conn), 1);
    assert_eq!(
        open_mount_cartridge(&conn, LABEL).as_deref(),
        Some(LABEL),
        "the rebuilt volume must carry an open mount onto the registered cartridge"
    );

    assert!(report.cartridge_registered, "{report:?}");
    assert!(report.cartridge_bound, "{report:?}");
    assert_eq!(report.cartridge_barcode.as_deref(), Some(LABEL));
    assert!(report.cartridge_label_taken.is_none(), "{report:?}");
    assert!(report.unbound_reason.is_none());

    // Recorded as `volume init` records its first barcode: a `renamed`
    // change from the chip-serial placeholder to the label.
    let (old, new, why): (String, String, String) = conn
        .query_row(
            "SELECT old_value, new_value, details FROM events
             WHERE entity_type = 'cartridge' AND action = 'renamed' AND field = 'barcode'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((old.as_str(), new.as_str()), ("REBUILDSERIAL", LABEL));
    assert!(why.contains("item 226"), "{why}");
}

/// ADR-0012 item 226: when another cartridge already wears File 0's volume
/// label as its barcode, the cartridge the rebuild registers keeps its chip
/// serial as the placeholder, the report names the label, and the other
/// cartridge's barcode is untouched.
#[test]
fn a_rebuild_keeps_the_serial_placeholder_when_the_label_is_another_cartridges_barcode() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES (?1, 'LTO-6', 2400000000, 'OTHERSERIAL', 'available')",
        rusqlite::params![LABEL],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(cartridge_count(&conn), 2);
    let (barcode, serial, ..) = cartridge_row(&conn, "REBUILDSERIAL");
    assert_eq!(barcode, "REBUILDSERIAL", "the placeholder is kept");
    assert_eq!(serial.as_deref(), Some("REBUILDSERIAL"));
    let (_, other_serial, ..) = cartridge_row(&conn, LABEL);
    assert_eq!(
        other_serial.as_deref(),
        Some("OTHERSERIAL"),
        "the other cartridge keeps its barcode"
    );
    assert_eq!(
        open_mount_cartridge(&conn, LABEL).as_deref(),
        Some("REBUILDSERIAL")
    );
    assert!(report.cartridge_registered, "{report:?}");
    assert_eq!(report.cartridge_barcode.as_deref(), Some("REBUILDSERIAL"));
    assert_eq!(report.cartridge_label_taken.as_deref(), Some(LABEL));
}

/// The other half of the same path: a serial File 0 names that the catalog
/// ALREADY has, registered by hand (an operator who registered the
/// cartridge, with its real serial, before ever loading it for a rebuild).
/// No second row, and the existing barcode is kept — rebuild binds to what
/// it finds rather than re-registering under the serial.
#[test]
fn a_rebuild_binds_to_a_cartridge_already_registered_by_serial() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('L6-0001', 'LTO-6', 2400000000, 'REBUILDSERIAL', 'available')",
        [],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(cartridge_count(&conn), 1, "no second row registered");
    let (barcode, serial, status, _, _) = cartridge_row(&conn, "L6-0001");
    assert_eq!(barcode, "L6-0001", "the existing barcode is kept");
    assert_eq!(serial.as_deref(), Some("REBUILDSERIAL"));
    assert_eq!(status, "in_use");
    assert_eq!(
        open_mount_cartridge(&conn, LABEL).as_deref(),
        Some("L6-0001")
    );

    assert!(!report.cartridge_registered, "no new row this run");
    assert!(report.cartridge_bound);
    assert_eq!(report.cartridge_barcode.as_deref(), Some("L6-0001"));
}

/// ADR-0012 item 226: a rebuild never overwrites a barcode. A row it finds
/// by serial keeps the barcode it has, even one still wearing its chip
/// serial as the placeholder; only a cartridge it registers takes the label.
#[test]
fn a_rebuild_leaves_a_found_cartridges_placeholder_barcode_alone() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('REBUILDSERIAL', 'LTO-6', 2400000000, 'REBUILDSERIAL', 'available')",
        [],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(cartridge_count(&conn), 1);
    let (barcode, ..) = cartridge_row(&conn, "REBUILDSERIAL");
    assert_eq!(barcode, "REBUILDSERIAL");
    assert!(!report.cartridge_registered, "{report:?}");
    assert!(report.cartridge_label_taken.is_none(), "{report:?}");
    assert_eq!(report.cartridge_barcode.as_deref(), Some("REBUILDSERIAL"));
}

/// Displacement is recorded (never refused) exactly when the serial PROVES
/// the medium — a `mam` identity match is always that proof: the row was
/// found BY the serial File 0 itself carries. The same ADR-0010 record used
/// at `volume init`, now reachable from `catalog rebuild` too.
#[test]
fn a_rebuild_records_the_displacement_the_serial_proves() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('L6-0001', 'LTO-6', 2400000000, 'REBUILDSERIAL', 'in_use')",
        [],
    )
    .unwrap();
    let cartridge_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status)
         VALUES ('L6-STALE', 'lto', 'lto0', 'LTO-6', 2400000000, 'sealed')",
        [],
    )
    .unwrap();
    let stale_vol = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
         VALUES (?1, ?2, 'mam')",
        rusqlite::params![cartridge_id, stale_vol],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(
        report
            .displaced
            .iter()
            .map(|d| d.label.as_str())
            .collect::<Vec<_>>(),
        vec!["L6-STALE"],
        "{report:?}"
    );
    let stale_status: String = conn
        .query_row(
            "SELECT status FROM volumes WHERE id = ?1",
            rusqlite::params![stale_vol],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_status, "erased");
    let displaced_event: String = conn
        .query_row(
            "SELECT details FROM events WHERE entity_type = 'cartridge' AND action = 'displaced'",
            [],
            |r| r.get(0),
        )
        .expect("a displaced event");
    assert!(
        displaced_event.contains("catalog rebuild"),
        "{displaced_event}"
    );
    assert!(displaced_event.contains("L6-STALE"), "{displaced_event}");
    assert_eq!(
        open_mount_cartridge(&conn, LABEL).as_deref(),
        Some("L6-0001")
    );
}

/// The un-witnessed-displacement refusal (issue #155's rule, rebuild's own
/// version of it, item 3): an `operator`-identity barcode with no serial to
/// prove it, bound in the catalog to a DIFFERENT live volume, must be
/// refused before any write rather than silently displacing it.
#[test]
fn a_rebuild_refuses_a_barcode_bound_to_another_live_volume_without_serial_proof() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "OPBARCODE", Some("operator"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
         VALUES ('OPBARCODE', 'LTO-6', 2400000000, 'in_use')",
        [],
    )
    .unwrap();
    let cartridge_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status)
         VALUES ('L6-LIVE', 'lto', 'lto0', 'LTO-6', 2400000000, 'sealed')",
        [],
    )
    .unwrap();
    let live_vol = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
         VALUES (?1, ?2, 'operator')",
        rusqlite::params![cartridge_id, live_vol],
    )
    .unwrap();

    let before = row_counts(&conn);
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .unwrap_err()
        .to_string();

    assert!(err.contains("OPBARCODE"), "{err}");
    assert!(err.contains("L6-LIVE"), "{err}");
    assert!(err.contains("no --force"), "{err}");
    assert_eq!(before, row_counts(&conn), "a refusal must write nothing");
}

/// A rebuild that ALREADY has an open mount recorded to a DIFFERENT
/// cartridge than the one this tape's own identity now names — item 3: "a
/// row it finds" is never edited. Reachable only by hand-seeding a
/// contradiction no ordinary sequence of rebuilds could produce; the
/// defence exists anyway.
#[test]
fn a_rebuild_refuses_a_volume_the_catalog_mounts_elsewhere() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2400000000, 'sealed')",
        rusqlite::params![LABEL],
    )
    .unwrap();
    let volume_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
         VALUES ('WRONG-CART', 'LTO-6', 2400000000, 'in_use')",
        [],
    )
    .unwrap();
    let wrong_cart = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
         VALUES (?1, ?2, 'operator')",
        rusqlite::params![wrong_cart, volume_id],
    )
    .unwrap();

    let before = row_counts(&conn);
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .unwrap_err()
        .to_string();

    assert!(err.contains("WRONG-CART"), "{err}");
    assert!(err.contains("never edits a row it finds"), "{err}");
    assert_eq!(before, row_counts(&conn), "a refusal must write nothing");
}

/// ADR-0012 item 258(d): every File 0 this tapectl writes carries a
/// `[media]` table (§1.1). A File 0 without one (tapes before ADR-0010) is
/// refused, naming the table, and nothing of the tape is recorded.
#[test]
fn a_file_0_without_a_media_table_refuses_the_rebuild() {
    let mut vol = build_sealed_volume(true);
    let file0 = String::from_utf8(vol.store.files[0].clone()).unwrap();
    let at = file0
        .find("\n[media]\n")
        .expect("premise: File 0 has [media]");
    let end = at + file0[at..].trim_end_matches('\0').len();
    let mut without = file0[..at].to_string();
    without.push('\n');
    without.push_str(&file0[end..]);
    assert!(!without.contains("[media]") && without.contains("[layout]"));
    vol.store.files[0] = without.into_bytes();

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a File 0 without [media] is refused")
        .to_string();
    assert!(err.contains("no readable [media] table"), "{err}");
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "nothing was written, but {table} has {n} row(s)");
    }
}

/// Review 15 B4b-6: a File 0 whose `[volume]` identity does not parse is
/// refused as the `[media]` refusal is, naming the ways on (a raw dump, the
/// tape's own RESTORE.sh), never with the parser's bare error alone.
#[test]
fn a_file_0_without_a_readable_identity_names_the_ways_on() {
    let mut vol = build_sealed_volume(true);
    let file0 = String::from_utf8(vol.store.files[0].clone()).unwrap();
    let uuid_line = file0
        .lines()
        .find(|l| l.starts_with("uuid"))
        .expect("premise: File 0's [volume] has a uuid");
    let damaged = file0.replacen(&format!("{uuid_line}\n"), "", 1);
    assert_ne!(damaged, file0);
    vol.store.files[0] = damaged.into_bytes();

    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a File 0 without its uuid is refused")
        .to_string();
    assert!(err.contains("restore raw-volume"), "{err}");
    assert!(err.contains("RESTORE.sh (tape file 2)"), "{err}");
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "nothing was written, but {table} has {n} row(s)");
    }
}

/// The explicit trap (item 3): a File 0 recording NO cartridge identity at
/// all (`cartridge_serial = ""`, what the writer records for a volume bound
/// to no cartridge with no chip serial read) must not fail the rebuild. The
/// volume rebuilds unbound, and the report says why.
#[test]
fn a_legacy_file_0_with_no_serial_rebuilds_unbound_and_says_so() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "", None);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert!(report.volume_inserted, "{report:?}");
    assert!(!report.cartridge_registered, "{report:?}");
    assert!(!report.cartridge_bound, "{report:?}");
    assert!(report.cartridge_barcode.is_none(), "{report:?}");
    assert!(
        report.unbound_reason.is_some(),
        "the report must say why it could not bind: {report:?}"
    );
    assert_eq!(cartridge_count(&conn), 0);
    assert_eq!(open_mount_cartridge(&conn, LABEL), None);
}

/// The SAME outcome, but for the OTHER shape `classify_media` treats as
/// unknown: a non-empty `cartridge_serial` with no
/// `cartridge_identity_source` recorded at all — what the writer still
/// records for a volume whose binding recorded no identity source (and what
/// tapes of the ADR-0010-to-#192 window carry). Distinct code path from the empty-serial case above; both must
/// land here, and the report should say which.
#[test]
fn a_serial_with_no_identity_source_also_rebuilds_unbound_and_says_so() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "PRE192SERIAL", None);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert!(!report.cartridge_bound, "{report:?}");
    assert_eq!(cartridge_count(&conn), 0);
    let reason = report
        .unbound_reason
        .as_deref()
        .expect("the report must say why");
    assert!(
        reason.contains("PRE192SERIAL"),
        "the reason should name the serial nobody can vouch for: {reason}"
    );
}

/// The recipe `volume_init`'s `AlreadySealed` refusal prints — "retire its
/// current volume, erase the tape IN THE DRIVE …, then run `tapectl
/// cartridge mark-erased`" — must reach a rebuilt tape rather than dead-end on a
/// missing row. Before issue #165 there was no cartridge row to name at all.
///
/// Issue #289 changed what "runnable" means here, and the change is the
/// point. `cartridge mark-erased` now runs the ADR-0008 Tier-3 floor, so
/// calling it DIRECTLY on a rebuilt tape — skipping the `volume retire` the
/// recipe names first — is refused while that tape is some unit's last
/// eligible copy. That is the recipe working, not failing: a catalog
/// rebuilt from one tape necessarily believes that tape is the only copy,
/// and erasing it is exactly the data loss Tier 3 is absolute about. The
/// other half of the same printed recipe, `volume retire`, has refused this
/// case since issue #147; until #289 `mark-erased` was the ungated door,
/// and this test passed only because of it.
///
/// So both halves are asserted. The refusal must be the FLOOR talking and
/// not a missing row (that is #165's actual claim, and `cartridge
/// "{barcode}" not found` would also contain the barcode — so the barcode
/// alone proves nothing). And once the versions are given up on purpose,
/// the recipe must complete.
#[test]
fn the_already_sealed_recipe_reaches_a_rebuilt_tape_and_completes_once_coverage_is_released() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    // Half 1: the rebuilt row IS reachable, and the Tier-3 floor is what
    // stops the erase -- with `force = true`, which reaches nothing here.
    let err = tapectl::cli::cartridge::cartridge_mark_erased(
        &conn,
        &tapectl::config::Config::default(),
        LABEL,
        true,
        Globals::default(),
    )
    .expect_err(
        "erasing a rebuilt tape that is a unit's last eligible copy must be refused (issue #289)",
    )
    .to_string();
    assert!(
        err.contains("LAST eligible copy"),
        "the refusal must come from the ADR-0008 Tier-3 floor: {err}"
    );
    assert!(
        !err.contains("not found"),
        "the rebuilt cartridge must be NAMEABLE -- a `not found` here would be issue #165 \
         regressing, not the floor firing: {err}"
    );
    assert!(
        err.contains(LABEL),
        "the floor's recovery commands name the VOLUME whose slices must be copied off: {err}"
    );

    // Give the versions up on purpose -- the act the refusal itself names,
    // `tapectl snapshot mark-reclaimable <unit> --version N`, applied here
    // directly because that command's own preconditions (tape-only 2x
    // multiplier, staging state) are a different subject under test.
    // `versions_at_stake` only considers `status = 'current'` snapshots, so
    // this is precisely what the operator's release does to the floor.
    conn.execute("UPDATE snapshots SET status = 'reclaimable'", [])
        .unwrap();

    // Half 2: with nothing live at stake, the recipe completes.
    tapectl::cli::cartridge::cartridge_mark_erased(
        &conn,
        &tapectl::config::Config::default(),
        LABEL,
        true,
        Globals::default(),
    )
    .expect("once no live version is at stake the rebuilt cartridge must be erasable");
    let status: String = conn
        .query_row(
            "SELECT status FROM cartridges WHERE serial_number = 'REBUILDSERIAL'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "available");
    let vol_status: String = conn
        .query_row(
            "SELECT status FROM volumes WHERE label = ?1",
            rusqlite::params![LABEL],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(vol_status, "erased");
}

/// The `operator`-identity path (ADR-0012's other half): File 0 carries a
/// barcode, not a chip serial. A live drive reading a serial THIS contact
/// separately corroborates it — the row learns that serial (`NULL` →
/// value, once).
#[test]
fn a_rebuild_registers_under_the_operator_barcode_and_learns_the_serial() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "OPBARCODE", Some("operator"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report =
        rebuild_observing(&conn, &mut vol, &secret, scratch.path(), Some("SER-LIVE")).unwrap();

    let (barcode, serial, status, _, _) = cartridge_row(&conn, "OPBARCODE");
    assert_eq!(barcode, "OPBARCODE");
    assert_eq!(serial.as_deref(), Some("SER-LIVE"));
    assert_eq!(status, "in_use");
    assert!(report.cartridge_registered, "{report:?}");
    assert!(report.cartridge_bound, "{report:?}");
    assert_eq!(report.cartridge_barcode.as_deref(), Some("OPBARCODE"));
}

/// Issue #210: the cartridge row a rebuild auto-registers must record the
/// GENERATION TABLE's native figure for the medium (`media::Generation`),
/// never File 0's `nominal_capacity_bytes` — which is whatever
/// `resolve_capacity` decided at write time, drive `capacity_override`
/// first (ADR-0010 decision 3, issue #183). This is the `operator`-identity
/// auto-register arm (`resolve_operator_identity`'s `None` match on
/// `select_cartridge(tx, "barcode", ...)`) — the practically reachable one,
/// since the documented override case is mhvtl, which exposes no medium
/// serial and so takes `--cartridge` at init, landing here rather than in
/// `resolve_mam_identity`.
///
/// The fixture's `BuildInputs.nominal_capacity` (2_400_000_000 — mhvtl's
/// 2400 MB fiction; `binding.rs`'s own issue #183 tests use the identical
/// stand-in) is nowhere near LTO-6's real native capacity, so the two
/// figures are trivially distinguishable.
#[test]
fn a_rebuild_registers_the_cartridge_at_the_generation_table_capacity_not_the_resolved_one() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "OPBARCODE", Some("operator"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let (_, _, _, media_type, capacity) = cartridge_row(&conn, "OPBARCODE");
    assert_eq!(media_type, "LTO-6");
    assert_eq!(
        capacity,
        tapectl::media::Generation::Lto6.native_capacity_bytes() as i64,
        "the cartridge row must record the generation table's native capacity for LTO-6, \
         never the volume's resolved figure"
    );
    assert_ne!(
        capacity, 2_400_000_000,
        "the resolved (possibly override-inflated) figure File 0 carries must not leak onto \
         the cartridge row"
    );
}

/// Issue #221: a SECOND contact is where a serial is often learnt, not the
/// first. The first rebuild here registers "OPBARCODE" with no serial at
/// all (no live drive observed one); the second contact is where a drive
/// first reports "SER-LIVE" — `rebuild_from_store`'s pre-transaction
/// `binding::corroborate_volume` call (rebuild.rs) records it onto the row
/// (and its `events` row) via `record_medium_serial` BEFORE
/// `resolve_operator_identity` ever runs, so `resolve_operator_identity`'s
/// own learn branch never fires and every write-counter would read zero.
/// The report must say so anyway: it must not read `no_changes: true`
/// about a run that changed `cartridges.serial_number` and said so on its
/// own stderr.
#[test]
fn a_rebuild_that_learns_a_serial_at_contact_reports_it_changed_the_catalog() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "OPBARCODE", Some("operator"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let first = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(!first.is_noop(), "{first:?}");
    let (_, serial_before, _, _, _) = cartridge_row(&conn, "OPBARCODE");
    assert_eq!(
        serial_before, None,
        "the first rebuild observed no serial and must not have recorded one"
    );

    let second =
        rebuild_observing(&conn, &mut vol, &secret, scratch.path(), Some("SER-LIVE")).unwrap();

    let (_, serial_after, _, _, _) = cartridge_row(&conn, "OPBARCODE");
    assert_eq!(
        serial_after.as_deref(),
        Some("SER-LIVE"),
        "the contact must have recorded the serial this drive reported"
    );
    assert!(
        second.serial_learned,
        "the report must say this run learnt a serial: {second:?}"
    );
    assert!(
        !second.is_noop(),
        "a run that wrote cartridges.serial_number and an events row must not report \
         no_changes: true: {second:?}"
    );
}

/// The corroboration half stated as a refusal: an `operator`-identity
/// barcode whose row ALREADY carries a DIFFERENT serial than what this
/// contact observed means another cartridge is wearing that sticker.
#[test]
fn a_rebuild_refuses_an_operator_barcode_whose_row_carries_another_serial() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "OPBARCODE", Some("operator"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('OPBARCODE', 'LTO-6', 2400000000, 'SER-RECORDED', 'available')",
        [],
    )
    .unwrap();

    let before = row_counts(&conn);
    let err = rebuild_observing(&conn, &mut vol, &secret, scratch.path(), Some("SER-LIVE"))
        .unwrap_err()
        .to_string();

    assert!(err.contains("OPBARCODE"), "{err}");
    assert!(err.contains("SER-RECORDED"), "{err}");
    assert!(err.contains("SER-LIVE"), "{err}");
    // Review 15 G2-4: the refusal names the way on: relabel the row holding
    // the recorded serial to the sticker that cartridge wears now, then
    // rebuild again.
    assert!(
        err.contains(
            "tapectl cartridge relabel OPBARCODE <the sticker cartridge SER-RECORDED wears now>"
        ),
        "{err}"
    );
    assert!(err.contains("then run the rebuild again"), "{err}");
    assert_eq!(before, row_counts(&conn), "a refusal must write nothing");
}

/// ADR-0012: "the loaded tape *is* that other cartridge" — a live serial
/// this contact observed can match a DIFFERENT row than the barcode File 0
/// recorded. The medium's own serial outranks a sticker; the superseded
/// barcode is reported, not silently dropped.
#[test]
fn a_live_serial_supersedes_the_operator_barcode_when_it_matches_another_row() {
    let mut vol = build_sealed_volume_full(CatalogDb::New, "OPBARCODE", Some("operator"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('REAL-CART', 'LTO-6', 2400000000, 'SER-LIVE', 'available')",
        [],
    )
    .unwrap();

    let report =
        rebuild_observing(&conn, &mut vol, &secret, scratch.path(), Some("SER-LIVE")).unwrap();

    assert_eq!(cartridge_count(&conn), 1, "no second row registered");
    assert_eq!(
        open_mount_cartridge(&conn, LABEL).as_deref(),
        Some("REAL-CART")
    );
    assert_eq!(
        report.cartridge_barcode_superseded.as_deref(),
        Some("OPBARCODE")
    );
    assert_eq!(report.cartridge_barcode.as_deref(), Some("REAL-CART"));
}

/// Item 3's `retired_permanent` carve-out: the mount is recorded as a
/// physical fact, but the cartridge's status is left exactly as found — no
/// amount of contact makes a medium declared permanently unfit fit again
/// (ADR-0011), and rebuild must never call anything resembling
/// `refuse_retired`.
#[test]
fn a_rebuild_mounts_onto_a_retired_permanent_cartridge_without_reviving_it() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('REBUILDSERIAL', 'LTO-6', 2400000000, 'REBUILDSERIAL', 'retired_permanent')",
        [],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("a retired_permanent cartridge must not refuse the rebuild");

    let (_, _, status, _, _) = cartridge_row(&conn, "REBUILDSERIAL");
    assert_eq!(
        status, "retired_permanent",
        "rebuild must never revive a retired_permanent cartridge's status"
    );
    assert_eq!(
        open_mount_cartridge(&conn, LABEL).as_deref(),
        Some("REBUILDSERIAL"),
        "the mount is a physical fact and is still recorded"
    );
    assert!(report.cartridge_retired, "{report:?}");
    assert!(report.cartridge_bound, "{report:?}");
}

/// The access-control boundary, and the reason it needs no key introspection:
/// the operator envelope's recipients are operator + escrow only, so a tenant
/// key simply cannot open it.
#[test]
fn a_tenant_key_is_refused_and_pointed_at_the_heir_path() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.tenant_secret.clone();

    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a tenant key must not rebuild the operator's catalog");
    let msg = err.to_string();
    assert!(
        msg.contains("neither an operator key nor the escrow key"),
        "the refusal must name the reason: {msg}"
    );
    assert!(
        msg.contains("RESTORE.sh"),
        "a refused tenant must be pointed at the path that does serve them: {msg}"
    );

    assert_eq!(
        row_counts(&conn).iter().map(|(_, n)| *n).sum::<i64>(),
        0,
        "a refused rebuild must leave the catalog untouched"
    );
}

/// A rebuild is a claim about where rows came from, and ADR-0001 has the
/// catalog as a ledger of claims — so provenance is an `events` row, not a
/// column on every table.
#[test]
fn the_rebuild_records_its_provenance_as_an_event() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let details: String = conn
        .query_row(
            "SELECT details FROM events WHERE action = 'catalog_rebuild'",
            [],
            |r| r.get(0),
        )
        .expect("a catalog_rebuild event");
    assert!(details.contains(LABEL), "{details}");
    assert!(details.contains(VOL_UUID), "{details}");
    assert!(details.contains("catalog.db present"), "{details}");
}

/// The defect this test exists for: `audit` scopes every per-unit check to
/// `status = 'active'` (`cli::audit`'s `list_units(conn, None, Some("active"))`).
/// Rebuilt units were first written as `tape_only`, which made a catalog
/// rebuilt after a disaster report ZERO violations where the catalog it
/// replaced reported three `copy_count` violations for the same units on the
/// same single tape. Under-reporting risk to someone who has just lost their
/// database is the worst direction for this to fail in.
///
/// Pinned through the exact call `audit` makes, not through a status string,
/// so it keeps testing the real scoping if that scoping ever moves.
#[test]
fn rebuilt_units_are_visible_to_the_scope_audit_checks() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let audited = tapectl::db::queries::list_units(&conn, None, Some("active")).unwrap();
    let mut names: Vec<&str> = audited.iter().map(|u| u.name.as_str()).collect();
    names.sort_unstable();
    let mut expected: Vec<&str> = UNITS.iter().map(|(n, _, _)| *n).collect();
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "every rebuilt unit must fall inside the scope audit checks, or a \
         rebuilt catalog silently reports fewer violations than the truth"
    );

    // `tape_only` is a policy state `unit mark-tape-only` sets deliberately
    // after checking enforced preconditions. A rebuild has read a tape, not
    // looked at anyone's disk, and must not claim it.
    let tape_only: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM units WHERE status = 'tape_only'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tape_only, 0);
}

/// The `volumes` row must name a backend the config actually declares — an
/// invented name would put a backend in the catalog that nothing can resolve.
#[test]
fn the_rebuilt_volume_names_the_configured_backend() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let (btype, bname): (String, String) = conn
        .query_row(
            "SELECT backend_type, backend_name FROM volumes WHERE label = ?1",
            rusqlite::params![LABEL],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(btype, "lto");
    assert_eq!(bname, "lto0", "the caller's configured backend name");
}

/// The other half of the ratified access rule. `with_escrow` puts the escrow
/// recipient on every envelope (ADR-0005), so the escrow key must rebuild
/// exactly as the operator key does — this is the key an heir actually holds,
/// printed on the kit `key escrow-kit` generates.
#[test]
fn the_escrow_key_rebuilds_as_well_as_the_operator_key() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.escrow_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("the escrow key must open the operator envelope");
    assert_eq!(report.units, UNITS.len());
    assert!(report.had_catalog_db);

    for (unit_name, expected) in &vol.expected_positions {
        let rows = restore_resolution_query(&conn, unit_name);
        let got: Vec<i64> = rows
            .iter()
            .map(|(_, pos, _)| pos.parse().unwrap())
            .collect();
        assert_eq!(&got, expected, "unit {unit_name}");
    }
}

/// #137: rebuilt stage sets carry `origin = 'rebuilt'`, which is what lets
/// the escrow predicate say "unknown — attest it" instead of "no recorded
/// recipient list" — the same verdict, a different explanation.
#[test]
fn rebuilt_stage_sets_are_marked_as_such() {
    // No receipt on purpose: a tape that carries the receipt makes the
    // predicate answer "yes", not "?" — see `receipts_ride_the_tape...`.
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let (rebuilt, total): (i64, i64) = conn
        .query_row(
            "SELECT SUM(origin = 'rebuilt'), COUNT(*) FROM stage_sets",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(total, UNITS.len() as i64);
    assert_eq!(rebuilt, total, "every rebuilt stage set must say so");

    // And through the predicate: unknown, not a gap.
    let fp: Option<String> = conn
        .query_row("SELECT key_fingerprints FROM stage_sets LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        tapectl::policy::escrow::marker(
            fp.as_deref(),
            tapectl::policy::escrow::Origin::Rebuilt,
            Some("age1anything"),
        ),
        "?"
    );
}

/// Review finding 2, option (a): the escrow receipt rides the tape in
/// `catalog.db`, so a rebuild of a new-shape tape records coverage rather
/// than reporting it unknown. This is #137 closed for every tape written
/// after 2026-09-11 — and it is proven through the same predicate `audit`
/// and `catalog locate` use.
#[test]
fn receipts_ride_the_tape_so_a_rebuilt_new_tape_is_escrow_covered() {
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert!(report.tenants_from_catalog_db);
    assert_eq!(report.receipts_from_tape, UNITS.len());

    let mut stmt = conn
        .prepare("SELECT key_fingerprints, origin FROM stage_sets")
        .unwrap();
    let rows: Vec<(Option<String>, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(rows.len(), UNITS.len());
    for (fp, origin) in &rows {
        assert_eq!(origin, "rebuilt");
        assert_eq!(
            tapectl::policy::escrow::marker(
                fp.as_deref(),
                tapectl::policy::escrow::Origin::Rebuilt,
                Some(&vol.escrow_public),
            ),
            "yes",
            "a rebuilt stage set with its receipt on the tape is covered, not unknown"
        );
    }
}

/// ADR-0012 item 258(d): a tape whose `catalog.db` is a shape tapectl wrote
/// before 1.1.0 (`files` for the per-file rows; before 2026-09-11 also no
/// `tenants`, no `key_fingerprints`, no `sha256_plain`) is refused, naming
/// what was found, and nothing of it is recorded. This tapectl reads one
/// shape, the one it writes.
#[test]
fn an_older_shape_catalog_db_refuses_the_rebuild_naming_what_was_found() {
    let mut vol = build_sealed_volume_editing_catalog_db(
        CatalogDb::New,
        "DROP TABLE file_versions; DROP TABLE paths; DROP TABLE tenants;
         ALTER TABLE stage_sets DROP COLUMN key_fingerprints;
         ALTER TABLE stage_slices DROP COLUMN sha256_plain;
         CREATE TABLE files (id INTEGER PRIMARY KEY, snapshot_id INTEGER NOT NULL,
                             path TEXT NOT NULL, size_bytes INTEGER, sha256 TEXT,
                             modified_at TEXT, is_directory INTEGER);",
    );
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a catalog.db of another shape is refused")
        .to_string();
    for needle in [
        "catalog.db is not the shape this tapectl writes",
        "no `tenants` table",
        "no `stage_sets.key_fingerprints` column",
        "no `paths` table",
        "a `files` table",
    ] {
        assert!(err.contains(needle), "{needle:?} not in {err}");
    }
    for table in ["volumes", "units", "stage_sets"] {
        let n: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "nothing of a refused tape is recorded ({table})");
    }
}

/// Register `public_key` as this catalog's escrow recipient — what
/// `key import --escrow <original>` does, and step one of the DR procedure.
fn register_escrow(conn: &rusqlite::Connection, public_key: &str) {
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('operator', 1, 'active')",
        [],
    )
    .unwrap();
    let tid = conn.last_insert_rowid();
    tapectl::db::queries::insert_escrow_key(conn, tid, "escrow", public_key, public_key, None)
        .unwrap();
}

fn markers(conn: &rusqlite::Connection, escrow_pub: &str) -> Vec<&'static str> {
    let mut stmt = conn
        .prepare("SELECT key_fingerprints, origin FROM stage_sets ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
    })
    .unwrap()
    .map(|r| {
        let (fp, origin) = r.unwrap();
        tapectl::policy::escrow::marker(
            fp.as_deref(),
            tapectl::policy::escrow::Origin::parse(&origin),
            Some(escrow_pub),
        )
    })
    .collect()
}

/// #137, grilling Q2: with the REGISTERED escrow key in hand, a rebuild of
/// a tape that carries no receipt proves coverage by decrypting a slice header, and
/// records it. Proof, not a receipt.
#[test]
fn the_registered_escrow_key_attests_coverage_on_a_tape_without_receipts() {
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    register_escrow(&conn, &vol.escrow_public);
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.escrow_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(report.key_is_escrow);
    assert_eq!(
        report.receipts_from_tape, 0,
        "premise: this tape carries no receipt"
    );
    assert_eq!(report.attested, UNITS.len());
    assert_eq!(report.unknown_remaining, 0);
    assert!(markers(&conn, &vol.escrow_public)
        .iter()
        .all(|m| *m == "yes"));
}

/// The operator key opens every slice too — and that proves operator
/// coverage, which is not the claim. It must not attest.
#[test]
fn the_operator_key_does_not_attest() {
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    register_escrow(&conn, &vol.escrow_public);
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(!report.key_is_escrow);
    assert_eq!(report.attested, 0);
    assert_eq!(report.unknown_remaining, UNITS.len() as i64);
    assert!(markers(&conn, &vol.escrow_public).iter().all(|m| *m == "?"));
}

/// Review finding 4 made load-bearing: the escrow key attests only when it
/// is the escrow recipient this catalog has REGISTERED. A post-disaster
/// `init` mints a replacement identity; until the original is imported,
/// nothing attests — and the report says the key was not recognised.
#[test]
fn an_unregistered_escrow_key_does_not_attest() {
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path()); // nothing registered
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.escrow_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(!report.key_is_escrow);
    assert_eq!(report.attested, 0);
    assert_eq!(report.unknown_remaining, UNITS.len() as i64);
}

/// Q10: attestation lives in `catalog rebuild`, so a second run with the
/// escrow key fills in what the first (operator-key) run left unknown —
/// "insert what is missing", applied to a column — and a third run is a
/// no-op again.
#[test]
fn a_second_run_with_the_escrow_key_fills_what_the_first_left_unknown() {
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    register_escrow(&conn, &vol.escrow_public);
    let scratch = tempfile::tempdir().unwrap();

    let op = vol.operator_secret.clone();
    let first = rebuild(&conn, &mut vol, &op, scratch.path()).unwrap();
    assert_eq!(first.unknown_remaining, UNITS.len() as i64);

    let esc = vol.escrow_secret.clone();
    let second = rebuild(&conn, &mut vol, &esc, scratch.path()).unwrap();
    assert_eq!(second.units, 0, "nothing new to insert");
    assert_eq!(second.attested, UNITS.len());
    assert!(!second.is_noop(), "attesting is a change worth reporting");
    assert_eq!(second.unknown_remaining, 0);

    let third = rebuild(&conn, &mut vol, &esc, scratch.path()).unwrap();
    assert!(third.is_noop(), "{third:?}");
}

/// Review 15 Q4 (B4b-5, ADR-0012 item 365; r24-delta staging-audit-2): the
/// rebuild's event names what the whole run did, attestation included. A
/// re-run whose only change is attesting receipts is a `catalog_rebuild`,
/// as its own report says; a re-run that changes nothing is
/// `catalog_rebuild_unchanged`.
#[test]
fn a_rerun_that_only_attests_is_logged_as_a_rebuild() {
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    register_escrow(&conn, &vol.escrow_public);
    let scratch = tempfile::tempdir().unwrap();

    let op = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &op, scratch.path()).unwrap();
    let esc = vol.escrow_secret.clone();
    let second = rebuild(&conn, &mut vol, &esc, scratch.path()).unwrap();
    assert_eq!(second.units, 0, "premise: nothing new to insert");
    assert_eq!(second.attested, UNITS.len(), "premise: it attests");
    let third = rebuild(&conn, &mut vol, &esc, scratch.path()).unwrap();
    assert!(third.is_noop(), "positive control: {third:?}");

    let actions: Vec<String> = conn
        .prepare("SELECT action FROM events WHERE action LIKE 'catalog_rebuild%' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        actions,
        [
            "catalog_rebuild",
            "catalog_rebuild",
            "catalog_rebuild_unchanged"
        ]
    );
}

// ── Contact corroboration on the rebuild path (ADR-0012, issues #193/#158) ──
//
// `catalog rebuild` is a contact under CONTEXT.md's definition, and the one
// where issue #193's absence rule matters most: rebuild exists FOR the catalog
// that does not know this tape, so "no claim to corroborate" is the normal
// case, not a failure.

/// The acceptance criterion in as many words: **the DR path works with no
/// catalog row at all.** A rebuilt machine has keys, a fresh database and no
/// `drive add`, so there is no volume row, no cartridge row and no medium
/// serial — three absences, and an absence never refuses.
///
/// Every other test in this file relies on this; it is stated once on its own
/// so that a corroboration change that broke it fails by NAME rather than as
/// nineteen unrelated-looking failures.
#[test]
fn the_dr_path_rebuilds_with_no_catalog_row_at_all() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let existing: i64 = conn
        .query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(existing, 0, "the DR case is a catalog that knows nothing");

    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("a rebuild with no catalog claim must proceed");
    assert!(report.volume_inserted);
}

/// ...and the contradiction it CAN refuse: a catalog that already binds this
/// volume to a cartridge whose serial is not the one in the drive. Proves the
/// rebuild contact actually calls the rule — "a contact that skips
/// corroboration is the defect returning".
#[test]
fn rebuild_refuses_when_the_catalog_binds_that_volume_to_another_cartridge() {
    // The tape's OWN File 0 must agree with what the drive reports below
    // (`"SER-DRIVE"`) — this test is about the CATALOG's cartridge binding
    // (`SER-SHELF`) disagreeing with the drive, a different contradiction
    // from issue #165 item 4's File-0-vs-drive check. Using the shared
    // `"REBUILDSERIAL"` default here would trip that check first, on a
    // string this test never intended to be a claim about anything.
    let mut vol = build_sealed_volume_full(CatalogDb::New, "SER-DRIVE", Some("mam"));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
        rusqlite::params![LABEL],
    )
    .unwrap();
    let volume_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('BC-SHELF', 'LTO-6', 2500000000000, 'SER-SHELF', 'in_use')",
        [],
    )
    .unwrap();
    let cartridge_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
         VALUES (?1, ?2, 'mam')",
        rusqlite::params![cartridge_id, volume_id],
    )
    .unwrap();

    let key_dir = tempfile::tempdir().unwrap();
    let key = key_file(key_dir.path(), "k.age.key", &vol.operator_secret);
    let secret_str = tapectl::crypto::keys::read_secret_key(&key).unwrap();
    let identity: tapectl::crypto::identity::AnyIdentity = secret_str.parse().unwrap();
    let drive_mam = MamInfo {
        serial: Some("SER-DRIVE".to_string()),
        ..MamInfo::default()
    };

    let err = rebuild::rebuild_from_store(
        &conn,
        &mut vol.store,
        &[identity],
        Some(LABEL),
        "recovered",
        Some("lto0"),
        scratch.path(),
        "memstore",
        ContactSite::new(
            cfg(),
            Operation::CatalogRebuild,
            "memstore",
            Medium::Observed {
                backend: backend(),
                mam: &drive_mam,
            },
        ),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("wrong cartridge"), "{err}");
    assert!(
        err.contains("SER-SHELF"),
        "must name the catalog's claim: {err}"
    );
    assert!(
        err.contains("SER-DRIVE"),
        "must name what the drive holds: {err}"
    );
}

/// Seed one unit whose single stage set has a completed write on every
/// volume in `volume_ids` — the shape `retire_impacts` counts (unit →
/// snapshot → stage_set → writes.status = 'completed', and the OTHER
/// volume's own `status` decides whether it still contributes a copy).
fn seed_unit_written_to(
    conn: &rusqlite::Connection,
    tenant_id: i64,
    name: &str,
    volume_ids: &[i64],
) {
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, current_path, status)
         VALUES (?1, ?2, ?3, ?4, 'tape_only')",
        rusqlite::params![
            format!("displaced-uuid-{name}"),
            name,
            tenant_id,
            format!("/src/{name}")
        ],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
         VALUES (?1, 1, 'current', ?2, 1, 10)",
        rusqlite::params![unit_id, format!("/src/{name}")],
    )
    .unwrap();
    let snapshot_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, slice_size, status)
         VALUES (?1, 524288, 'staged')",
        rusqlite::params![snapshot_id],
    )
    .unwrap();
    let stage_set_id = conn.last_insert_rowid();
    for vid in volume_ids {
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            rusqlite::params![stage_set_id, snapshot_id, vid],
        )
        .unwrap();
    }
}

/// The fixture both issue #235 tests share: a cartridge the tape's own
/// serial matches, already bound to a live sealed volume `L6-STALE` that
/// this rebuild will displace. `photos` has its ONLY completed write there;
/// `archive` has a second one on another sealed volume, so it still has a
/// copy when `L6-STALE` is erased. Returns the stale volume's row id.
fn seed_displaced_volume_with_units(conn: &rusqlite::Connection) -> i64 {
    conn.execute(
        "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
         VALUES ('L6-0001', 'LTO-6', 2400000000, 'REBUILDSERIAL', 'in_use')",
        [],
    )
    .unwrap();
    let cartridge_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status)
         VALUES ('L6-STALE', 'lto', 'lto0', 'LTO-6', 2400000000, 'sealed')",
        [],
    )
    .unwrap();
    let stale_vol = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
         VALUES (?1, ?2, 'mam')",
        rusqlite::params![cartridge_id, stale_vol],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status)
         VALUES ('L6-ELSEWHERE', 'lto', 'lto0', 'LTO-6', 2400000000, 'sealed')",
        [],
    )
    .unwrap();
    let other_vol = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('displaced-op', 1, 'active')",
        [],
    )
    .unwrap();
    let tenant_id = conn.last_insert_rowid();

    seed_unit_written_to(conn, tenant_id, "photos", &[stale_vol]);
    seed_unit_written_to(conn, tenant_id, "archive", &[stale_vol, other_vol]);
    stale_vol
}

fn rebuild_event_detail(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT details FROM events
         WHERE entity_type = 'volume' AND action = 'catalog_rebuild'",
        [],
        |r| r.get(0),
    )
    .expect("a catalog_rebuild event")
}

/// Issue #235, the ADR-0004 Tier-1 promise on the disaster-recovery path:
/// `mount_and_record` computes, BEFORE it flips the row, which units the
/// displacement leaves at zero copies — and `catalog rebuild` discarded it
/// in the same statement that received it, keeping only the label. A unit
/// could reach ZERO copies during an irreversible step and nothing said so.
///
/// Two units on the displaced volume on purpose: naming both would be as
/// wrong as naming neither.
#[test]
fn a_rebuild_names_the_unit_a_displacement_takes_to_zero_copies() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    seed_displaced_volume_with_units(&conn);

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    // --- the structured evidence the report now carries ------------------
    assert_eq!(report.displaced.len(), 1, "{report:?}");
    let d = &report.displaced[0];
    assert_eq!(d.label, "L6-STALE");
    assert_eq!(
        d.units
            .iter()
            .map(|u| (u.unit_name.as_str(), u.other_copies))
            .collect::<Vec<_>>(),
        vec![("archive", 1), ("photos", 0)],
        "`archive` keeps its copy on L6-ELSEWHERE; `photos` has none left"
    );
    assert_eq!(d.zero_copy_units(), vec!["photos"]);

    // --- the text `catalog rebuild` prints, from the one renderer --------
    // Exactly the lines `volume init` prints for the same displacement.
    assert_eq!(
        d.warning,
        vec![
            "warning: cartridge L6-0001 previously held volume \"L6-STALE\"; it is now marked \
             erased because these bytes are being overwritten (ADR-0010)."
                .to_string(),
            "         unit \"archive\" [tape_only]: 1 other copy/copies remain (coverage for \
             unit \"archive\" rests on L6-ELSEWHERE, never verified)"
                .to_string(),
            "         *** unit \"photos\" [tape_only] now has ZERO copies ***".to_string(),
        ]
    );

    // The events row is the ledger of claims (ADR-0001): it must record the
    // zero-copy fact, not merely the displaced label.
    let detail = rebuild_event_detail(&conn);
    assert!(
        detail.contains("L6-STALE"),
        "the events detail must still name the displaced volume: {detail}"
    );
    assert!(
        detail.contains("unit \"photos\"") && detail.contains("ZERO copies"),
        "the events detail must name the unit this displacement took to zero: {detail}"
    );
    assert!(
        !detail.contains("unit \"archive\" [tape_only] now has ZERO copies"),
        "`archive` still has a copy on L6-ELSEWHERE; it must not be called zero: {detail}"
    );
}

/// The other half of #235, and the reason the fixture stages two units: a
/// displaced volume whose units still have coverage elsewhere must NOT be
/// called zero. A warning that names every unit is as useless as one that
/// names none — ADR-0004 Tier 1 is about the fact that matters, not about
/// volume of output.
#[test]
fn a_rebuild_does_not_call_a_still_covered_unit_zero() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let stale_vol = seed_displaced_volume_with_units(&conn);
    // `photos` gets a second completed write on the same eligible sealed
    // volume `archive` already uses, so NOTHING on L6-STALE is at zero.
    let other_vol: i64 = conn
        .query_row(
            "SELECT id FROM volumes WHERE label = 'L6-ELSEWHERE'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let photos_stage_set: i64 = conn
        .query_row(
            "SELECT ss.id FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             WHERE u.name = 'photos'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let photos_snapshot: i64 = conn
        .query_row(
            "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
            rusqlite::params![photos_stage_set],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        rusqlite::params![photos_stage_set, photos_snapshot, other_vol],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    // The displacement still happened and is still reported — this test is
    // about the CLASSIFICATION, not about suppressing the warning.
    assert_eq!(report.displaced.len(), 1, "{report:?}");
    let d = &report.displaced[0];
    assert_eq!(d.label, "L6-STALE");
    let stale_status: String = conn
        .query_row(
            "SELECT status FROM volumes WHERE id = ?1",
            rusqlite::params![stale_vol],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_status, "erased");

    assert!(
        d.zero_copy_units().is_empty(),
        "both units still have a copy on L6-ELSEWHERE: {:?}",
        d.units
    );
    assert!(
        !d.warning.iter().any(|l| l.contains("ZERO copies")),
        "{:?}",
        d.warning
    );
    let detail = rebuild_event_detail(&conn);
    assert!(detail.contains("L6-STALE"), "{detail}");
    assert!(
        !detail.contains("ZERO copies"),
        "nothing went to zero here: {detail}"
    );
}

// ── Issue #379: two stage sets of one Version on two tapes ───────────────

const LABEL_B: &str = "REBUILD02";
const VOL_UUID_B: &str = "66666666-7777-8888-9999-000000000000";

/// Version 7 of every unit, staged and written to tape A, then staged AGAIN
/// and written to tape B — what re-staging a Version for a later copy
/// produces. Same content, same unit uuids, same keys; fresh age file keys,
/// so different ciphertext. Different chip serials: these are two
/// cartridges, and one serial would make tape B's rebuild displace tape A.
fn two_tapes_of_one_version() -> (SealedVolume, SealedVolume) {
    let keys = FixtureKeys::fresh();
    let a = build_tape(TapeSpec {
        catalog_db: CatalogDb::New,
        mam_serial: "SERIAL-A",
        cartridge_identity_source: Some("mam"),
        label: LABEL,
        volume_uuid: VOL_UUID,
        keys: &keys,
        slices_per_unit: 2,
    });
    let b = build_tape(TapeSpec {
        catalog_db: CatalogDb::New,
        mam_serial: "SERIAL-B",
        cartridge_identity_source: Some("mam"),
        label: LABEL_B,
        volume_uuid: VOL_UUID_B,
        keys: &keys,
        slices_per_unit: 2,
    });
    (a, b)
}

/// Restore's own selection for every unit on `vol`, then restore's own
/// ciphertext check on every slice it selects: read the tape file at the
/// catalog's position, bound it to the catalog's `encrypted_bytes`, and
/// compare its sha256 with the catalog's `sha256_encrypted` — what
/// `volume::restore`'s `read_slice_inner` does before anything is
/// decrypted. A catalog whose rows belong to another tape fails here exactly
/// as a restore from that tape would.
fn assert_restorable_from(conn: &rusqlite::Connection, vol: &mut SealedVolume) {
    use tapectl::store::Store;
    for (unit_name, _, _) in UNITS {
        let selection =
            tapectl::volume::restore::select_write_positions(conn, unit_name, &vol.label, None)
                .unwrap_or_else(|e| {
                    panic!("restore cannot resolve {unit_name} on {}: {e}", vol.label)
                });
        assert_eq!(selection.version, 7);
        assert_eq!(selection.positions.len(), 2, "{unit_name} on {}", vol.label);
        for p in &selection.positions {
            let mut bytes = Vec::new();
            vol.store
                .read_file(p.position.parse().unwrap(), &mut bytes)
                .unwrap();
            bytes.truncate(p.encrypted_bytes as usize);
            assert_eq!(
                sha256_hex(&bytes),
                p.sha256_encrypted,
                "{unit_name} slice {} on {}: the tape's ciphertext does not match the catalog's \
                 hash, so a restore would refuse it as corrupt",
                p.slice_number,
                vol.label
            );
        }
    }
}

fn unit_id(conn: &rusqlite::Connection, unit_name: &str) -> i64 {
    conn.query_row(
        "SELECT id FROM units WHERE name = ?1",
        rusqlite::params![unit_name],
        |r| r.get(0),
    )
    .unwrap()
}

/// The unit's copy count through the one shared expression (per Version:
/// a unit is as covered as its least-covered live version).
fn copies(conn: &rusqlite::Connection, unit_name: &str) -> i64 {
    let sql = format!(
        "SELECT {}",
        tapectl::policy::coverage::copy_count_expr(
            &tapectl::policy::coverage::CoverageQuery::current_unit("?1")
        )
    );
    conn.query_row(&sql, rusqlite::params![unit_id(conn, unit_name)], |r| {
        r.get(0)
    })
    .unwrap()
}

fn stage_sets_of_v7(conn: &rusqlite::Connection, unit_name: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
         WHERE s.unit_id = ?1 AND s.version = 7",
        rusqlite::params![unit_id(conn, unit_name)],
        |r| r.get(0),
    )
    .unwrap()
}

fn assert_two_tapes_rebuilt(
    conn: &rusqlite::Connection,
    a: &mut SealedVolume,
    b: &mut SealedVolume,
) {
    assert_restorable_from(conn, a);
    assert_restorable_from(conn, b);
    for (unit_name, _, _) in UNITS {
        assert_eq!(
            stage_sets_of_v7(conn, unit_name),
            2,
            "{unit_name}: each tape carries its own stage set of v7"
        );
        assert_eq!(
            copies(conn, unit_name),
            2,
            "{unit_name}: v7 is on two tapes"
        );
    }
}

/// Issue #379: the catalog is lost and rebuilt from both tapes, tape A
/// first. Keyed on the snapshot alone, tape B's positions attached to tape
/// A's slice rows, and every slice of tape B then failed its ciphertext
/// hash against the catalog.
#[test]
fn two_stage_sets_of_one_version_rebuild_apart_a_then_b() {
    let (mut a, mut b) = two_tapes_of_one_version();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();

    rebuild(&conn, &mut a, &secret, scratch.path()).expect("rebuild tape A");
    let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("rebuild tape B");
    assert_eq!(
        report.stage_sets,
        UNITS.len(),
        "tape B's stage sets are new: {report:?}"
    );
    assert_two_tapes_rebuilt(&conn, &mut a, &mut b);

    // And a re-run of either tape is still a no-op: the key that told the
    // two stage sets apart also finds each one again.
    assert!(rebuild(&conn, &mut a, &secret, scratch.path())
        .unwrap()
        .is_noop());
    assert!(rebuild(&conn, &mut b, &secret, scratch.path())
        .unwrap()
        .is_noop());
}

/// The same, tape B first.
#[test]
fn two_stage_sets_of_one_version_rebuild_apart_b_then_a() {
    let (mut a, mut b) = two_tapes_of_one_version();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();

    rebuild(&conn, &mut b, &secret, scratch.path()).expect("rebuild tape B");
    rebuild(&conn, &mut a, &secret, scratch.path()).expect("rebuild tape A");
    assert_two_tapes_rebuilt(&conn, &mut a, &mut b);
}

/// Issue #379: tape B rebuilt into the LIVE catalog that wrote tape A and
/// still holds tape A's stage set of the same Version.
#[test]
fn a_second_stage_set_rebuilds_beside_the_live_one_it_shares_a_version_with() {
    let (mut a, mut b) = two_tapes_of_one_version();
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    // Tape A's live catalog, as the real write session and confirm left it.
    let live = std::mem::replace(
        &mut a.source_conn,
        rusqlite::Connection::open_in_memory().unwrap(),
    );
    for (unit_name, _, _) in UNITS {
        assert_eq!(stage_sets_of_v7(&live, unit_name), 1);
    }

    let report = rebuild(&live, &mut b, &secret, scratch.path()).expect("rebuild tape B");
    assert_eq!(report.stage_sets, UNITS.len(), "{report:?}");
    assert_two_tapes_rebuilt(&live, &mut a, &mut b);
}

/// Issue #379's second criterion: a slice row whose number matches but
/// whose ciphertext does not is never silently reused. Here the catalog's
/// stage set is tape A's (found by its write to this volume), but its second slice
/// row has been altered — the rebuild refuses and changes nothing.
#[test]
fn a_slice_row_with_the_same_number_but_other_ciphertext_is_refused() {
    let (mut a, _) = two_tapes_of_one_version();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    rebuild(&conn, &mut a, &secret, scratch.path()).expect("first rebuild");

    conn.execute(
        "UPDATE stage_slices SET sha256_encrypted = 'feedface' WHERE slice_number = 2",
        [],
    )
    .unwrap();
    let before = row_counts(&conn);

    let err = rebuild(&conn, &mut a, &secret, scratch.path())
        .expect_err("a slice row with other ciphertext must not be reused");
    let msg = err.to_string();
    assert!(
        msg.contains("feedface") && msg.contains("rolled back"),
        "the refusal names both hashes: {msg}"
    );
    assert_eq!(
        before,
        row_counts(&conn),
        "a refused rebuild changes nothing"
    );
}

/// Issue #379's asymmetry, closed: a stage set used to be found only by its
/// FIRST slice's ciphertext, so a catalog whose slice 1 disagreed with the
/// tape did not refuse as a slice-2 disagreement does (above) -- it missed
/// the stage set, minted a sibling of the same Version and wrote the
/// Version to this volume a second time. Now the stage set already written
/// to this volume is the one this tape's slices are compared with, every
/// slice of it, and any mismatch refuses naming the slice.
#[test]
fn a_first_slice_row_with_other_ciphertext_is_refused_and_mints_no_sibling() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).expect("first rebuild");

    let original: Vec<(i64, String)> = conn
        .prepare("SELECT id, sha256_encrypted FROM stage_slices WHERE slice_number = 1")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(original.len(), UNITS.len(), "positive control");
    conn.execute(
        "UPDATE stage_slices SET sha256_encrypted = 'feedface' WHERE slice_number = 1",
        [],
    )
    .unwrap();
    let before = row_counts(&conn);

    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a first slice row with other ciphertext must not be bypassed");
    let msg = err.to_string();
    assert!(
        msg.contains("slice 1 of stage set") && msg.contains("feedface"),
        "the refusal names the slice and both hashes: {msg}"
    );
    assert!(msg.contains("rolled back"), "{msg}");
    assert_eq!(
        before,
        row_counts(&conn),
        "a refused rebuild changes nothing"
    );
    for (unit_name, _, _) in UNITS {
        assert_eq!(
            stage_sets_of_v7(&conn, unit_name),
            1,
            "{unit_name}: no sibling stage set"
        );
    }

    // The positive control: put the hashes back and the same rebuild is the
    // no-op it was.
    for (id, sha) in &original {
        conn.execute(
            "UPDATE stage_slices SET sha256_encrypted = ?1 WHERE id = ?2",
            rusqlite::params![sha, id],
        )
        .unwrap();
    }
    assert!(rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("restored hashes rebuild")
        .is_noop());
}

/// The same refusal into the LIVE catalog that wrote the tape: its stage
/// set is found by the write that put it on this volume, not by a hash the
/// catalog no longer agrees with.
#[test]
fn a_first_slice_mismatch_in_the_writing_catalog_is_refused() {
    let mut vol = build_sealed_volume(true);
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let live = std::mem::replace(
        &mut vol.source_conn,
        rusqlite::Connection::open_in_memory().unwrap(),
    );
    live.execute(
        "UPDATE stage_slices SET sha256_encrypted = 'feedface' WHERE slice_number = 1",
        [],
    )
    .unwrap();
    let before = row_counts(&live);

    let err = rebuild(&live, &mut vol, &secret, scratch.path())
        .expect_err("the writing catalog's own stage set disagrees with the tape");
    assert!(err.to_string().contains("slice 1 of stage set"), "{err}");
    assert_eq!(
        before,
        row_counts(&live),
        "a refused rebuild changes nothing"
    );
}

/// `ensure_stage_set`'s step 2: with no write row on this volume to find
/// the stage set by (step 1), it is found by ANY of this tape's slices whose
/// ciphertext the catalog shares -- here slice 2, slice 1 having been
/// altered -- and then every slice of it is compared with the tape, so the
/// slice-1 disagreement refuses rather than minting a sibling.
#[test]
fn a_first_slice_mismatch_with_no_write_row_is_found_by_a_later_slice_and_refused() {
    let (mut a, _) = two_tapes_of_one_version();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    rebuild(&conn, &mut a, &secret, scratch.path()).expect("first rebuild");
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF; DELETE FROM write_positions; DELETE FROM writes; \
         PRAGMA foreign_keys = ON; \
         UPDATE stage_slices SET sha256_encrypted = 'feedface' WHERE slice_number = 1;",
    )
    .unwrap();
    // The precondition: no write row for step 1 to find the stage set by.
    let writes: i64 = conn
        .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(writes, 0);
    let before = row_counts(&conn);

    let err = rebuild(&conn, &mut a, &secret, scratch.path()).expect_err("refused");
    assert!(err.to_string().contains("slice 1 of stage set"), "{err}");
    assert!(err.to_string().contains("feedface"), "{err}");
    assert_eq!(
        before,
        row_counts(&conn),
        "a refused rebuild changes nothing"
    );
    for (unit_name, _, _) in UNITS {
        assert_eq!(
            stage_sets_of_v7(&conn, unit_name),
            1,
            "{unit_name}: no sibling stage set"
        );
    }
}

/// The known boundary of step 2: a stage set is matched by a slice whose
/// ciphertext it shares with the tape, so a ONE-slice unit whose only slice
/// disagrees, with no write row on this volume to find it by, shares
/// nothing -- indistinguishable from a different staging of the same
/// Version (issue #379). A new stage set is minted beside the altered one
/// rather than refused. Pinned so a change to that is a decision, not a
/// surprise.
#[test]
fn known_boundary_a_single_slice_mismatch_with_no_write_row_mints_a_new_stage_set() {
    let keys = FixtureKeys::fresh();
    let mut vol = build_tape(TapeSpec {
        catalog_db: CatalogDb::New,
        mam_serial: "SERIAL-A",
        cartridge_identity_source: Some("mam"),
        label: LABEL,
        volume_uuid: VOL_UUID,
        keys: &keys,
        slices_per_unit: 1,
    });
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).expect("first rebuild");
    let slices: i64 = conn
        .query_row("SELECT COUNT(*) FROM stage_slices", [], |r| r.get(0))
        .unwrap();
    assert_eq!(slices, UNITS.len() as i64, "one slice per unit");
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF; DELETE FROM write_positions; DELETE FROM writes; \
         PRAGMA foreign_keys = ON; \
         UPDATE stage_slices SET sha256_encrypted = 'feedface' WHERE slice_number = 1;",
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("nothing on this tape names the altered stage set, so nothing refuses");
    assert_eq!(report.stage_sets, UNITS.len(), "{report:?}");
    for (unit_name, _, _) in UNITS {
        assert_eq!(
            stage_sets_of_v7(&conn, unit_name),
            2,
            "{unit_name}: the altered stage set and a new one beside it"
        );
    }
    // The new stage set is the tape's: restore resolves it and its
    // ciphertext checks out.
    use tapectl::store::Store;
    for (unit_name, _, _) in UNITS {
        let selection =
            tapectl::volume::restore::select_write_positions(&conn, unit_name, &vol.label, None)
                .unwrap();
        assert_eq!(selection.positions.len(), 1, "{unit_name}");
        let p = &selection.positions[0];
        let mut bytes = Vec::new();
        vol.store
            .read_file(p.position.parse().unwrap(), &mut bytes)
            .unwrap();
        bytes.truncate(p.encrypted_bytes as usize);
        assert_eq!(sha256_hex(&bytes), p.sha256_encrypted, "{unit_name}");
    }
}

/// A `MemStore` that, before every read, checks from a SECOND connection
/// whether the catalog's write lock is free (`BEGIN IMMEDIATE` with no busy
/// wait). Issue #413: a rebuild must never hold the write lock across tape
/// I/O, which on a real drive takes seconds per positioning and would stall
/// every other tapectl command for that long.
struct LockProbeStore {
    inner: MemStore,
    db: std::path::PathBuf,
    reads: usize,
    locked_reads: Vec<u32>,
}

impl LockProbeStore {
    fn probe(&mut self, position: u32) {
        self.reads += 1;
        let other = rusqlite::Connection::open(&self.db).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        match other.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => other.execute_batch("ROLLBACK").unwrap(),
            Err(_) => self.locked_reads.push(position),
        }
    }
}

impl tapectl::store::Store for LockProbeStore {
    tapectl::delegate_store!(inner: capacity, execute, reposition_for_resume);
    fn read_file(
        &mut self,
        position: u32,
        sink: &mut dyn std::io::Write,
    ) -> tapectl::error::Result<u64> {
        self.probe(position);
        self.inner.read_file(position, sink)
    }
    fn read_file_head(
        &mut self,
        position: u32,
        max_bytes: u64,
        sink: &mut dyn std::io::Write,
    ) -> tapectl::error::Result<u64> {
        self.probe(position);
        self.inner.read_file_head(position, max_bytes, sink)
    }
}

/// Issue #413: no tape read happens while the rebuild holds the catalog's
/// write lock. Attestation reads one slice header per unit, and it used to
/// run inside the rebuild's one IMMEDIATE transaction.
#[test]
fn a_rebuild_reads_no_tape_while_it_holds_the_write_lock() {
    let vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rebuilt.db");
    let conn = fresh_db(dir.path());
    register_escrow(&conn, &vol.escrow_public);
    let scratch = tempfile::tempdir().unwrap();

    let key_dir = tempfile::tempdir().unwrap();
    let key = key_file(key_dir.path(), "k.age.key", &vol.escrow_secret);
    let identity: tapectl::crypto::identity::AnyIdentity =
        tapectl::crypto::keys::read_secret_key(&key)
            .unwrap()
            .parse()
            .unwrap();
    let mut store = LockProbeStore {
        inner: vol.store,
        db: db_path,
        reads: 0,
        locked_reads: Vec::new(),
    };

    // Positive control: the probe sees the rebuild connection's write lock.
    let held = db::busy::immediate_tx(&conn).unwrap();
    store.probe(u32::MAX);
    held.rollback().unwrap();
    assert_eq!(
        store.locked_reads,
        vec![u32::MAX],
        "positive control: the probe must see a held write lock on this catalog"
    );
    store.locked_reads.clear();
    store.reads = 0;

    let site = ContactSite::new(
        cfg(),
        Operation::CatalogRebuild,
        "memstore",
        Medium::NoBackend,
    );
    let report = rebuild::rebuild_from_store(
        &conn,
        &mut store,
        &[identity],
        Some(LABEL),
        "recovered",
        Some("lto0"),
        scratch.path(),
        "memstore",
        site,
    )
    .unwrap();

    assert_eq!(
        report.attested,
        UNITS.len(),
        "positive control: attestation read a slice header per unit"
    );
    assert!(
        store.reads > UNITS.len(),
        "positive control: {} reads",
        store.reads
    );
    assert!(
        store.locked_reads.is_empty(),
        "tape positions read while the write lock was held: {:?}",
        store.locked_reads
    );
}

// ── Issue #458: a rebuilt tape with no valid seal is not a copy ──────────
//
// ADR-0012: `catalog rebuild --from-volume` "asserts `sealed` only after
// reading the seal marker; otherwise the row is present-but-unverified and
// ineligible (#158)". The shape a never-sealed tape rebuilds to is the shape
// the catalog gives a native aborted write: the volume `initialized`, its
// seal unrecorded, its writes `aborted`.

/// Remove the seal marker, the last file the write session laid down, as an
/// interrupted or aborted write leaves the tape. The premise is checked: what
/// is removed really is a seal marker.
fn drop_seal_marker(vol: &mut SealedVolume) {
    let seal = String::from_utf8_lossy(vol.store.files.last().expect("a written tape"));
    assert!(
        tapectl::volume::format::parse_seal_marker(&seal).is_ok(),
        "premise: the last file of the tape is its seal marker"
    );
    vol.store.files.pop();
    vol.store.syncs.pop();
}

/// `(status, observed_condition, sealed_at)` of a volume row.
fn volume_state(conn: &rusqlite::Connection, label: &str) -> (String, String, Option<String>) {
    conn.query_row(
        "SELECT status, observed_condition, sealed_at FROM volumes WHERE label = ?1",
        rusqlite::params![label],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

/// How many of a volume's `writes` rows carry `status`, and how many it has.
fn write_counts(conn: &rusqlite::Connection, label: &str, status: &str) -> (i64, i64) {
    conn.query_row(
        "SELECT COALESCE(SUM(w.status = ?2), 0), COUNT(*)
         FROM writes w JOIN volumes v ON v.id = w.volume_id WHERE v.label = ?1",
        rusqlite::params![label, status],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// Positions of the volume that claim to be `written`.
fn written_positions(conn: &rusqlite::Connection, label: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id JOIN volumes v ON v.id = w.volume_id
         WHERE v.label = ?1 AND wp.status = 'written'",
        rusqlite::params![label],
        |r| r.get(0),
    )
    .unwrap()
}

/// The catalog ruling itself. Before #458 the new-volume arm hardcoded
/// `'sealed'` and every write `completed`, so a tape whose write never
/// finished (envelopes and the front index precede the slices) rebuilt to a
/// sealed volume with `written` positions for slices that may never have been
/// laid down, and `audit` and `report copies` counted it.
#[test]
fn a_tape_with_no_seal_marker_rebuilds_as_an_aborted_write_that_is_not_a_copy() {
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect("an unsealed tape still rebuilds: the rows are present, just not a copy");
    assert!(report.volume_inserted);

    let (status, condition, sealed_at) = volume_state(&conn, LABEL);
    assert_eq!(
        status, "initialized",
        "the rebuild read no seal marker, so it may not assert `sealed`"
    );
    assert_eq!(
        condition, "ok",
        "an incomplete recording is not a bad medium"
    );
    assert_eq!(sealed_at, None, "no seal was read, so none is recorded");

    let (aborted, total) = write_counts(&conn, LABEL, "aborted");
    assert!(total > 0, "positive control: the writes rows exist");
    assert_eq!(aborted, total, "every write is an aborted session");
    assert_eq!(
        written_positions(&conn, LABEL),
        0,
        "the rebuild saw the plan (the front index), not the slices"
    );

    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 0, "{unit_name}: not a copy");
    }
    assert!(!tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
    let vol_id: i64 = conn
        .query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            rusqlite::params![LABEL],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!tapectl::policy::coverage::has_completed_write(&conn, vol_id).unwrap());
    for (unit_name, _, _) in UNITS {
        assert!(
            tapectl::policy::coverage::versions_at_stake(&conn, unit_id(&conn, unit_name), vol_id)
                .unwrap()
                .is_empty(),
            "{unit_name}: retiring this volume removes no coverage, so `volume retire` is not \
             gated on it"
        );
    }
}

fn volume_id_of(conn: &rusqlite::Connection, label: &str) -> i64 {
    conn.query_row(
        "SELECT id FROM volumes WHERE label = ?1",
        rusqlite::params![label],
        |r| r.get(0),
    )
    .unwrap()
}

/// Rewrite the seal marker (the tape's last file) in place.
fn edit_seal_marker(vol: &mut SealedVolume, edit: impl FnOnce(&str) -> String) {
    let file = vol.store.files.last_mut().expect("a written tape");
    let text = String::from_utf8_lossy(file).into_owned();
    let edited = edit(&text);
    assert_ne!(edited, text, "premise: the edit changed the seal marker");
    *file = edited.into_bytes();
}

/// The control the test above cannot be: a SEALED tape still rebuilds to a
/// `sealed` volume with `completed` writes and `written` positions, which
/// counts as a copy. Without it, "an unsealed tape is not a copy" could be
/// "nothing is a copy".
#[test]
fn a_sealed_tape_rebuilds_sealed_and_counts_as_a_copy() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(
        report.unsealed_reason, None,
        "the seal read and bound the tape"
    );

    let (status, condition, sealed_at) = volume_state(&conn, LABEL);
    assert_eq!((status.as_str(), condition.as_str()), ("sealed", "ok"));
    assert_eq!(sealed_at.as_deref(), Some(tape_sealed_at(&vol).as_str()));
    let (completed, total) = write_counts(&conn, LABEL, "completed");
    assert!(total > 0 && completed == total, "{completed} of {total}");
    let slices: usize = vol.expected_positions.iter().map(|(_, p)| p.len()).sum();
    assert_eq!(written_positions(&conn, LABEL), slices as i64);
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 1, "{unit_name}");
    }
    assert!(tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
}

/// The trace of the status chosen for #458 through the commands that read
/// it, by their own public functions rather than a re-derivation. A never-
/// sealed rebuilt volume is catalog-identical to a native aborted write, so
/// every command treats it exactly as it treats that.
#[test]
fn an_unsealed_rebuilt_volume_is_what_every_command_expects_of_an_aborted_write() {
    use tapectl::policy::coverage;
    use tapectl::volume::session::{resume_admission, AbortedAdoption, ResumeAdmission};

    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(
        report.unsealed_reason.is_some(),
        "the report says the tape is unsealed: {report:?}"
    );
    assert_eq!(
        report.found_volume_status, None,
        "the row was inserted here"
    );
    let vid = volume_id_of(&conn, LABEL);

    // Not a copy, anywhere: the coverage predicates and `holds_sealed_bytes`.
    assert!(!coverage::counts_as_copy(&conn, LABEL).unwrap());
    assert!(!coverage::has_completed_write(&conn, vid).unwrap());
    let holds: bool = conn
        .query_row(
            &format!(
                "SELECT {} FROM volumes WHERE id = ?1",
                coverage::holds_sealed_bytes("volumes")
            ),
            rusqlite::params![vid],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !holds,
        "no sealed bytes are recorded, so retiring it is not gated on them"
    );

    // `volume write` / `volume resume`: an `initialized` volume with no
    // completed write is the target the documented aborted-write remedy
    // (`volume write` starts over from the beginning of the same tape) uses.
    let (status, condition, _) = volume_state(&conn, LABEL);
    assert!(coverage::is_write_target(&status, &condition));
    // `volume resume` does not adopt it: no seal is recorded, so an aborted
    // session is never resumable (ADR-0012, 2026-09-23) ...
    assert_eq!(
        resume_admission(&conn, vid).unwrap(),
        ResumeAdmission::Aborted(AbortedAdoption::NotSealed)
    );
    // ... and #360's adoption of a lost write needs completed writes only.
    assert!(!tapectl::volume::adopt_lost::is_lost_write(&conn, vid).unwrap());

    // `cartridge erase` refuses a volume the catalog has not given up; the
    // way out is `volume retire`, which an aborted write never gates.
    assert!(!coverage::is_given_up(&conn, vid).unwrap());
}

/// A seal marker that reads and parses but binds a DIFFERENT front index is
/// no seal of this tape: the rebuild cannot say what it sealed.
#[test]
fn a_seal_marker_binding_another_front_index_does_not_seal_the_tape() {
    let mut vol = build_sealed_volume(true);
    edit_seal_marker(&mut vol, |text| {
        let line = text
            .lines()
            .find(|l| l.starts_with("front_index_sha256 = "))
            .expect("the seal binds the front index")
            .to_string();
        text.replacen(
            &line,
            &format!("front_index_sha256 = \"{}\"", "0".repeat(64)),
            1,
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    let why = report.unsealed_reason.as_deref().expect("not sealed");
    assert!(why.contains("binds a front index hashing to"), "{why}");
    assert_eq!(report.sealed_at, None, "an unbound seal dates nothing");
    assert_eq!(volume_state(&conn, LABEL).0, "initialized");
    assert!(!tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
}

/// ... and so is one that names another volume.
#[test]
fn a_seal_marker_naming_another_volume_does_not_seal_the_tape() {
    let mut vol = build_sealed_volume(true);
    edit_seal_marker(&mut vol, |text| {
        text.replacen(
            &format!("volume = \"{LABEL}\""),
            "volume = \"SOMEONEELSE\"",
            1,
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    let why = report.unsealed_reason.as_deref().expect("not sealed");
    assert!(why.contains("SOMEONEELSE"), "{why}");
    assert_eq!(volume_state(&conn, LABEL).0, "initialized");
    assert!(!tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
}

/// DI-6 (#613): whether the rebuild says a seal marker on the tape refuses a
/// write is what the write path's own contact check finds on the same tape:
/// a seal that parses refuses `volume write` (ADR-0003) whether or not it
/// binds this tape, so a rebuild that reads it as "no valid seal" must not
/// advise writing over it. Held across a seal that binds another front
/// index, one that names another volume, one that does not parse, and none.
#[test]
fn the_rebuild_says_a_seal_refuses_a_write_exactly_when_the_write_path_refuses() {
    use tapectl::volume::session::{check_tape_contact, ContactOutcome};
    let line_of = |text: &str, key: &str| {
        text.lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("the seal states {key}: {text}"))
            .to_string()
    };
    type Edit = Box<dyn Fn(&mut SealedVolume)>;
    let variants: Vec<(&str, Edit, bool)> = vec![
        (
            "binds another front index",
            Box::new(move |vol: &mut SealedVolume| {
                edit_seal_marker(vol, |text| {
                    let line = line_of(text, "front_index_sha256 = ");
                    text.replacen(
                        &line,
                        &format!("front_index_sha256 = \"{}\"", "0".repeat(64)),
                        1,
                    )
                })
            }),
            true,
        ),
        (
            "names another volume",
            Box::new(|vol: &mut SealedVolume| {
                edit_seal_marker(vol, |text| {
                    text.replacen(
                        &format!("volume = \"{LABEL}\""),
                        "volume = \"SOMEONEELSE\"",
                        1,
                    )
                })
            }),
            true,
        ),
        (
            "does not parse (its file_count breaks rule S1)",
            Box::new(move |vol: &mut SealedVolume| {
                edit_seal_marker(vol, |text| {
                    let line = line_of(text, "file_count = ");
                    text.replacen(&line, "file_count = 9999", 1)
                })
            }),
            false,
        ),
        ("is not there", Box::new(drop_seal_marker), false),
    ];
    for (what, edit, refuses) in variants {
        let mut vol = build_sealed_volume(true);
        edit(&mut vol);
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        let scratch = tempfile::tempdir().unwrap();
        let secret = vol.operator_secret.clone();
        let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
        assert!(report.unsealed_reason.is_some(), "{what}: {report:?}");
        let contact = check_tape_contact(&mut vol.store, LABEL, VOL_UUID, None);
        let write_refused = matches!(contact, ContactOutcome::AlreadySealed { .. });
        assert_eq!(write_refused, refuses, "{what}: premise: {contact:?}");
        assert_eq!(report.seal_refuses_write, refuses, "{what}: {report:?}");
    }
}

/// Rewrite File 0's `[layout] seal_marker` pointer to `to`, returning what
/// it said.
fn set_file0_seal_pointer(vol: &mut SealedVolume, to: impl FnOnce(i64) -> i64) -> i64 {
    let text = String::from_utf8_lossy(&vol.store.files[0]).into_owned();
    let line = text
        .lines()
        .find(|l| l.starts_with("seal_marker = "))
        .expect("File 0 states its seal pointer")
        .to_string();
    let was: i64 = line["seal_marker = ".len()..].trim().parse().unwrap();
    let edited = text.replacen(&line, &format!("seal_marker = {}", to(was)), 1);
    assert_ne!(edited, text, "premise: the edit changed File 0");
    vol.store.files[0] = edited.into_bytes();
    was
}

/// DI-7 (#613; `volume-format-v3.md` §1.2 rule 6, whose planned position is
/// File 0's `[layout] seal_marker` OR File 3's `seal_marker` entry): a File 0
/// whose pointer lost a digit no longer makes a rebuild record a sealed tape
/// unsealed. Where File 0's pointer finds no seal and the front index plans
/// it elsewhere, the seal is looked for there, by filemarks, and the tape is
/// recorded as its seal says, naming both positions.
#[test]
fn a_lowered_file0_seal_pointer_does_not_make_a_sealed_tape_unsealed() {
    let mut vol = build_sealed_volume(true);
    let planned = set_file0_seal_pointer(&mut vol, |_| 4);
    assert!(planned > 4, "premise: the seal is past file 4 ({planned})");
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(report.unsealed_reason, None, "{report:?}");
    assert_eq!(report.ended_after, None, "a full seal");
    assert_eq!(
        report.seal_found_by_front_index,
        Some((4, planned as u32)),
        "{report:?}"
    );
    let (status, condition, sealed_at) = volume_state(&conn, LABEL);
    assert_eq!((status.as_str(), condition.as_str()), ("sealed", "ok"));
    assert_eq!(sealed_at.as_deref(), Some(tape_sealed_at(&vol).as_str()));
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 1, "{unit_name}");
    }
}

/// DI-7, the other direction: a pointer past the end of the tape makes rule
/// 6 read the last file, a full seal, as a SHORT one ending before it. The
/// front index's plan says where the seal is, so the tape is recorded full.
#[test]
fn a_raised_file0_seal_pointer_does_not_make_a_full_tape_short() {
    let mut vol = build_sealed_volume(true);
    let planned = set_file0_seal_pointer(&mut vol, |p| p + 10);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(report.unsealed_reason, None, "{report:?}");
    assert_eq!(report.ended_after, None, "a full seal: {report:?}");
    assert_eq!(
        report.seal_found_by_front_index,
        Some((planned + 10, planned as u32)),
        "{report:?}"
    );
    assert_eq!(volume_state(&conn, LABEL).0, "sealed");
}

/// DI-7's control: with File 0 and File 3 agreeing (every sound tape), the
/// seal is read once where they plan it and nothing is said of a pointer.
#[test]
fn a_sound_file0_seal_pointer_is_read_as_it_always_was() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(report.unsealed_reason, None);
    assert_eq!(report.seal_found_by_front_index, None);
    assert!(
        !report.seal_refuses_write,
        "said only of a tape recorded unsealed"
    );
    // And a tape with no seal at all stays unsealed by either plan.
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    set_file0_seal_pointer(&mut vol, |_| 4);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(report.unsealed_reason.is_some(), "{report:?}");
    assert_eq!(report.seal_found_by_front_index, None);
}

/// A seal marker requiring a feature this tapectl does not know is REFUSED,
/// as every other reader of the tape refuses it (`volume-format-v2.md` §1.2
/// rule 1): it is not an unsealed tape, it may be a sealed one a newer
/// tapectl wrote, and recording it as an aborted write would be a claim
/// with no evidence. Nothing is written.
#[test]
fn a_seal_marker_requiring_an_unknown_feature_refuses_the_rebuild() {
    let mut vol = build_sealed_volume(true);
    edit_seal_marker(&mut vol, |text| {
        // Every seal 2.2.0 writes states `requires = ["mlkem768x25519"]` (item
        // 336); the edit names
        // a feature this tapectl does not know.
        let anchor = "requires = [\"mlkem768x25519\"]";
        assert_eq!(text.matches(anchor).count(), 1, "{text}");
        text.replacen(anchor, "requires = [\"future-feature\"]", 1)
    });
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a seal this tapectl may not read refuses the rebuild")
        .to_string();
    assert!(err.contains("future-feature"), "{err}");
    assert!(err.contains("the seal marker"), "{err}");
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "nothing was written, but {table} has {n} row(s)");
    }
}

/// A second rebuild of the same unsealed tape adds nothing and says the same
/// thing: the row it finds is the unsealed tape's own shape, which is not a
/// status mismatch (the #360 advice, "verify, then resume seals it", is for
/// a sealed tape under an `initialized` row, and would promise what no
/// verify can do here).
#[test]
fn rebuilding_an_unsealed_tape_twice_is_idempotent_and_not_a_status_mismatch_to_fix() {
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let first = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(first.volume_inserted && !first.is_noop());
    let counts = row_counts(&conn);

    let second = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(second.is_noop(), "{second:?}");
    assert_eq!(row_counts(&conn), counts, "a second run inserts nothing");
    assert_eq!(second.found_volume_status.as_deref(), Some("initialized"));
    assert!(
        second.unsealed_reason.is_some(),
        "it still says why: {second:?}"
    );
    assert_eq!(volume_state(&conn, LABEL).0, "initialized");
    assert_eq!(
        write_counts(&conn, LABEL, "aborted").0,
        write_counts(&conn, LABEL, "aborted").1
    );
}

/// A row the catalog already held as `initialized` (a backup taken after
/// `volume init`) under a tape with NO seal: the rebuild leaves the row and
/// attaches the units as `aborted` writes, so #360's lost-write adoption
/// (completed writes only, a valid seal) is not entered and nothing counts.
#[test]
fn an_unsealed_tape_under_an_initialized_row_attaches_aborted_writes() {
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    conn.execute(
        "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                              capacity_bytes, status)
         VALUES (?1, ?2, 'lto', 'lto0', 'LTO-6', 2500000000, 'initialized')",
        rusqlite::params![LABEL, VOL_UUID],
    )
    .unwrap();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(!report.volume_inserted);
    assert_eq!(report.found_volume_status.as_deref(), Some("initialized"));
    assert_eq!(
        report.volume_status_mismatch.as_deref(),
        Some("initialized"),
        "the field keeps its meaning: the found row is not sealed"
    );
    assert!(report.unsealed_reason.is_some());

    let (aborted, total) = write_counts(&conn, LABEL, "aborted");
    assert!(total > 0 && aborted == total, "{aborted} of {total}");
    let vid = volume_id_of(&conn, LABEL);
    assert!(!tapectl::volume::adopt_lost::is_lost_write(&conn, vid).unwrap());
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 0, "{unit_name}");
    }
}

/// #595 5-4 (ADR-0012 items 128, 144, 288): a version counts only on a
/// volume the rebuild records `sealed`. A tape with no seal it could read,
/// whether its row is inserted `initialized` or found so, leaves every
/// snapshot it inserts `staged`, never `current`.
#[test]
fn an_unsealed_rebuild_leaves_the_snapshots_it_inserts_staged() {
    let statuses = |conn: &rusqlite::Connection| -> Vec<String> {
        conn.prepare("SELECT DISTINCT status FROM snapshots")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    // Inserted volume row.
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(statuses(&conn), ["staged"]);

    // A found `initialized` row.
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    conn.execute(
        "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                              capacity_bytes, status)
         VALUES (?1, ?2, 'lto', 'lto0', 'LTO-6', 2500000000, 'initialized')",
        rusqlite::params![LABEL, VOL_UUID],
    )
    .unwrap();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(statuses(&conn), ["staged"]);
}

// ── Issue #459 item 2: the operator envelope is found by what it is ──────
//
// The operator envelope's manifest files every unit under the placeholder
// tenant "operator". A real tenant may be named that too (`validate_tenant_
// name` accepts it; `operator_name_for_init` falls back to it), and tenant
// envelopes come first on the tape, so identifying the operator envelope by
// the manifest's tenant string picked that tenant's envelope and silently
// dropped every other tenant's units.

/// The front-index positions of the envelopes, in tape order, by kind.
fn envelope_kinds(vol: &SealedVolume) -> Vec<String> {
    let fi = String::from_utf8_lossy(&vol.store.files[3]).into_owned();
    tapectl::volume::format::parse_front_index(&fi)
        .unwrap()
        .into_iter()
        .map(|e| e.type_label)
        .filter(|l| l.contains("envelope"))
        .collect()
}

fn tenant_of_unit(conn: &rusqlite::Connection, unit_name: &str) -> String {
    conn.query_row(
        "SELECT t.name FROM units u JOIN tenants t ON t.id = u.tenant_id WHERE u.name = ?1",
        rusqlite::params![unit_name],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn a_tenant_named_operator_does_not_pass_for_the_operator_envelope() {
    let mut vol = build_sealed_volume_with_a_tenant_named_operator(CatalogDb::New);
    let kinds = envelope_kinds(&vol);
    let first_tenant = kinds.iter().position(|k| k == "tenant_envelope").unwrap();
    let operator = kinds.iter().position(|k| k == "operator_envelope").unwrap();
    assert!(
        first_tenant < operator,
        "premise: a tenant envelope sorts before the operator's: {kinds:?}"
    );
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    assert_eq!(
        report.units,
        UNITS.len(),
        "every tenant's units are rebuilt, not just the one named `operator`"
    );
    assert!(
        report.had_catalog_db,
        "the catalog.db rides in the real operator envelope, not the tenant's"
    );
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 1, "{unit_name}");
    }
    assert_eq!(tenant_of_unit(&conn, "photos/2019"), "operator");
    assert_eq!(tenant_of_unit(&conn, "ledgers/fy24"), "bravo");
}

// ── Issue #451: a tenant envelope unreadable in every copy ───────────────
//
// Every envelope has a backup (`volume-format-v2.md` §1.3). When BOTH copies
// of a tenant's envelope are damaged, a rebuild does not
// need them: the operator envelope's `catalog.db` names every unit's owner
// and carries the receipts. It used to refuse anyway.

/// `(type_label, position, sha256_encrypted)` of every envelope in the
/// front index, in tape order.
fn envelope_entries(vol: &SealedVolume) -> Vec<(String, i32, Option<String>)> {
    let fi = String::from_utf8_lossy(&vol.store.files[3]).into_owned();
    tapectl::volume::format::parse_front_index(&fi)
        .unwrap()
        .into_iter()
        .filter(|e| e.type_label.contains("envelope"))
        .map(|e| (e.type_label, e.position, e.sha256_encrypted))
        .collect()
}

/// Damage both copies of the envelope whose primary has the given kind and
/// is the `nth` of its kind: flip a byte in the primary and in the backup
/// carrying the same front-index hash. Returns the two positions.
fn damage_envelope_pair(vol: &mut SealedVolume, primary_kind: &str, nth: usize) -> (i32, i32) {
    let entries = envelope_entries(vol);
    let (_, primary, hash) = entries
        .iter()
        .filter(|(k, ..)| k == primary_kind)
        .nth(nth)
        .cloned()
        .unwrap_or_else(|| panic!("no {primary_kind} #{nth}: {entries:?}"));
    let backup_kind = format!("{primary_kind}_backup");
    let (_, backup, _) = entries
        .iter()
        .find(|(k, _, h)| k == &backup_kind && *h == hash)
        .cloned()
        .unwrap_or_else(|| {
            panic!("premise: {primary_kind} at {primary} has a backup: {entries:?}")
        });
    for pos in [primary, backup] {
        vol.store.files[pos as usize][0] ^= 0xFF;
    }
    (primary, backup)
}

#[test]
fn a_rebuild_goes_on_without_a_tenant_envelope_unreadable_in_every_copy() {
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    let (primary, backup) = damage_envelope_pair(&mut vol, "tenant_envelope", 0);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap_or_else(|e| {
        panic!("catalog.db names every owner, so a lost tenant pair is not fatal: {e}")
    });

    assert_eq!(report.units, UNITS.len(), "every unit is rebuilt");
    assert!(
        report.units_without_tenant_envelope.is_empty(),
        "ownership came from catalog.db, not from the envelope that was lost: {:?}",
        report.units_without_tenant_envelope
    );
    assert_eq!(tenant_of_unit(&conn, "photos/2019"), "alpha");
    assert_eq!(tenant_of_unit(&conn, "ledgers/fy24"), "bravo");
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 1, "{unit_name}");
    }
    // The warning names the envelope, where its copies were, and why.
    let warned = report.unreadable_tenant_envelopes.join("\n");
    assert_eq!(report.unreadable_tenant_envelopes.len(), 1, "{warned}");
    assert!(warned.contains(&format!("position {primary}")), "{warned}");
    assert!(warned.contains(&backup.to_string()), "{warned}");
    assert!(warned.contains("tenant_envelope"), "{warned}");
}

/// The operator envelope is the one a rebuild cannot do without: lose both
/// of its copies and the rebuild refuses, and says so
/// in the words it always has.
#[test]
fn a_lost_operator_pair_still_refuses_the_rebuild() {
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    let (primary, backup) = damage_envelope_pair(&mut vol, "operator_envelope", 0);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("no operator envelope, no rebuild")
        .to_string();
    assert!(
        err.contains(&format!("operator_envelope at position {primary}")),
        "{err}"
    );
    assert!(
        err.contains(&format!("backup copy at position {backup}")),
        "{err}"
    );
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "{table}");
    }
}

/// A pair damaged on TOP of a lost operator pair does not hide it: the
/// operator envelope is still named.
#[test]
fn a_lost_tenant_pair_does_not_mask_a_lost_operator_pair() {
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    damage_envelope_pair(&mut vol, "tenant_envelope", 0);
    let (primary, _) = damage_envelope_pair(&mut vol, "operator_envelope", 0);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("the operator envelope is lost")
        .to_string();
    assert!(
        err.contains(&format!("operator_envelope at position {primary}")),
        "{err}"
    );
}

// ── the cross-volume index (§1.5, #418 R4) ──

/// Row counts of every table a rebuild writes, for comparing two catalogs.
fn rebuild_table_counts(conn: &rusqlite::Connection) -> Vec<(&'static str, i64)> {
    [
        "tenants",
        "units",
        "snapshots",
        "stage_sets",
        "stage_slices",
        "writes",
        "write_positions",
        "volumes",
        "cartridges",
        "cartridge_volumes",
        "paths",
        "file_versions",
    ]
    .into_iter()
    .map(|t| {
        (
            t,
            conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                .unwrap(),
        )
    })
    .collect()
}

/// `catalog rebuild` reads the operator envelope's `units.tsv` and lists the
/// volumes it names that the catalog lacks, with what the index says of each;
/// and creates nothing from it. The control is the same tape with an index that
/// names this tape alone, rebuilt into its own fresh catalog: every table the
/// rebuild writes ends with the same number of rows, so the index's other
/// tapes added no row of any kind.
#[test]
fn the_rebuild_lists_the_tapes_the_index_names_and_creates_no_row_for_them() {
    let mut with = build_sealed_volume_with_index(IndexKind::History);
    let mut without = build_sealed_volume_with_index(IndexKind::ThisTapeOnly);
    let secret = with.operator_secret.clone();
    let scratch = tempfile::tempdir().unwrap();

    let with_dir = tempfile::tempdir().unwrap();
    let with_conn = fresh_db(with_dir.path());
    let report = rebuild(&with_conn, &mut with, &secret, scratch.path()).unwrap();
    assert!(
        report.had_index && report.index_problem.is_none(),
        "{report:?}"
    );

    let missing: Vec<(&str, &str, &str, &str)> = report
        .index_volumes_missing
        .iter()
        .map(|v| {
            (
                v.label.as_str(),
                v.uuid.as_str(),
                v.state.as_str(),
                v.generation.as_str(),
            )
        })
        .collect();
    assert_eq!(
        missing,
        vec![
            ("HIST-A", "hist-uuid-HIST-A", "sealed", "LTO-6"),
            ("HIST-Q", "hist-uuid-HIST-Q", "quarantined", "LTO-6"),
        ],
        "the two other tapes, and not this one"
    );
    let a = &report.index_volumes_missing[0];
    assert_eq!(a.sealed_at, "2026-09-01T12:00:00Z");
    assert_eq!(
        a.cartridge_serial, "",
        "the history tapes have no cartridge bound"
    );
    let held: Vec<(&str, &str, &[i64])> = a
        .units
        .iter()
        .map(|u| (u.tenant.as_str(), u.unit.as_str(), u.versions.as_slice()))
        .collect();
    assert_eq!(
        held,
        vec![
            ("alpha", "photos/2019", &[8][..]),
            ("bravo", "ledgers/fy24", &[8][..])
        ]
    );
    let q = &report.index_volumes_missing[1];
    assert_eq!(q.units.len(), 1);
    assert_eq!(q.units[0].versions, vec![9]);

    // Nothing was created from the index: only this tape's volume is in the
    // catalog, no version 8 or 9, and every table the rebuild writes is the
    // size it is when the same tape's index names no other tape.
    let labels: Vec<String> = with_conn
        .prepare("SELECT label FROM volumes ORDER BY label")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(labels, vec![LABEL.to_string()]);
    let later: i64 = with_conn
        .query_row(
            "SELECT COUNT(*) FROM snapshots WHERE version > 7",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(later, 0);

    let without_dir = tempfile::tempdir().unwrap();
    let without_conn = fresh_db(without_dir.path());
    let secret = without.operator_secret.clone();
    let control = rebuild(&without_conn, &mut without, &secret, scratch.path()).unwrap();
    assert!(control.had_index && control.index_volumes_missing.is_empty());
    assert_eq!(
        rebuild_table_counts(&with_conn),
        rebuild_table_counts(&without_conn),
        "the index added rows to the catalog"
    );
    assert!(
        rebuild_table_counts(&with_conn).contains(&("units", 3)),
        "the control compares populated catalogs"
    );
}

/// The to-do list is "volumes the catalog lacks": one it has is not on it. A
/// volume is the catalog's by uuid, or by label when the catalog's row never
/// recorded a uuid; a label held by a different uuid is another volume.
#[test]
fn a_volume_the_catalog_has_is_not_on_the_list() {
    let mut vol = build_sealed_volume_with_index(IndexKind::History);
    let secret = vol.operator_secret.clone();
    let scratch = tempfile::tempdir().unwrap();
    // One tape, read again into a fresh catalog each time (a `MemStore` reads
    // the same bytes as often as it is asked).
    let mut missing_after = |setup: &dyn Fn(&rusqlite::Connection)| -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        setup(&conn);
        let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
        report
            .index_volumes_missing
            .into_iter()
            .map(|v| v.label)
            .collect()
    };
    let insert = |conn: &rusqlite::Connection, label: &str, uuid: Option<&str>| {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status, uuid)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000, 'sealed', ?2)",
            rusqlite::params![label, uuid],
        )
        .unwrap();
    };
    // Positive control: an empty catalog lacks both.
    assert_eq!(missing_after(&|_| {}), ["HIST-A", "HIST-Q"]);
    // Known by uuid.
    assert_eq!(
        missing_after(&|c| insert(c, "HIST-A", Some("hist-uuid-HIST-A"))),
        ["HIST-Q"]
    );
    // Known by label, the catalog's row having never recorded a uuid.
    assert_eq!(missing_after(&|c| insert(c, "HIST-Q", None)), ["HIST-A"]);
    // Known by uuid under another label (a relabelled tape): still known.
    assert_eq!(
        missing_after(&|c| insert(c, "RELABELLED", Some("hist-uuid-HIST-A"))),
        ["HIST-Q"]
    );
    // The label held by a DIFFERENT uuid is a different volume: still listed.
    assert_eq!(
        missing_after(&|c| insert(c, "HIST-Q", Some("another-uuid"))),
        ["HIST-A", "HIST-Q"]
    );
}

/// ADR-0012 item 258(d): every operator envelope this tapectl writes carries
/// the cross-volume index (§1.5). A tape whose envelope has none (tapes
/// before 1.3.0) is refused, naming what is missing, and nothing of it is
/// recorded.
#[test]
fn a_tape_without_an_index_refuses_the_rebuild() {
    let mut vol = build_sealed_volume_with_index(IndexKind::Absent);
    let secret = vol.operator_secret.clone();
    let scratch = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("a tape without the index is refused")
        .to_string();
    assert!(
        err.contains("carries no cross-volume index (index/units.tsv"),
        "{err}"
    );
    assert!(
        !err.contains("catalog.db"),
        "only what is missing is named: {err}"
    );
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "nothing was written, but {table} has {n} row(s)");
    }
}

/// A damaged aid does not stop the recovery it exists to speed: the rebuild
/// completes, and says the index could not be used, and why.
#[test]
fn an_unreadable_index_is_reported_and_the_rebuild_goes_on() {
    let mut vol = build_sealed_volume_with_index(IndexKind::Unreadable);
    let secret = vol.operator_secret.clone();
    let scratch = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let report = rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert!(report.had_index);
    let why = report
        .index_problem
        .as_deref()
        .expect("the problem is named");
    assert!(why.contains("no `volume` column"), "{why}");
    assert!(report.index_volumes_missing.is_empty());
    assert_eq!(
        report.units, 3,
        "the rebuild itself is complete: {report:?}"
    );
}

/// Rebuilding the tapes the index named, one after another, empties the list:
/// the to-do list a disaster recovery works through.
#[test]
fn rebuilding_a_listed_tape_takes_it_off_the_list() {
    let mut newest = build_sealed_volume_with_index(IndexKind::History);
    let secret = newest.operator_secret.clone();
    let scratch = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let first = rebuild(&conn, &mut newest, &secret, scratch.path()).unwrap();
    assert_eq!(first.index_volumes_missing.len(), 2);

    // The same tape again: the catalog now has it, and the list is unchanged
    // (the history tapes are still not in the catalog).
    let again = rebuild(&conn, &mut newest, &secret, scratch.path()).unwrap();
    assert!(again.is_noop(), "{again:?}");
    assert_eq!(again.index_volumes_missing.len(), 2);

    // Bring one of the listed tapes into the catalog (its row, as a rebuild of
    // that tape would insert it) and it leaves the list.
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                              status, uuid)
         VALUES ('HIST-A', 'lto', 'lto0', 'LTO-6', 2500000000, 'sealed', 'hist-uuid-HIST-A')",
        [],
    )
    .unwrap();
    let after = rebuild(&conn, &mut newest, &secret, scratch.path()).unwrap();
    let labels: Vec<&str> = after
        .index_volumes_missing
        .iter()
        .map(|v| v.label.as_str())
        .collect();
    assert_eq!(labels, ["HIST-Q"]);
}

// ── spanning (#478, ADR-0012 items 93, 121, 128 and 130) ─────────────────────

/// The three tapes of item 93's span, by label, in the order they were
/// written.
const SPAN_LABELS: [&str; 3] = ["SPAN-T1", "SPAN-T2", "SPAN-T3"];
const SPAN_UUIDS: [&str; 3] = [
    "47800000-0000-4000-8000-000000000001",
    "47800000-0000-4000-8000-000000000002",
    "47800000-0000-4000-8000-000000000003",
];
/// The unit that may span: four slices, N.
const SPAN_UNIT: &str = "video/archive";
const SPAN_SLICES: usize = 4;
/// A whole unit planned before the span on tape 1, as item 83 orders it.
const WHOLE_UNIT: &str = "docs/letters";
/// Three blocks less a little: a slice the early warning can come in (the
/// block that reaches the warning arms a refusal of the next block, so a
/// warning shows only in an entry with a block after the one that reached
/// it).
const SPAN_SLICE_BYTES: usize = 3 * BS as usize - 100;

/// Item 93's layout at a copy target of 2, written by the real session into
/// ONE catalog, one session per tape:
/// - tape 1: `docs/letters` whole, then `video/archive` planned whole and
///   cut by the drive's early warning inside its slice 2, so the tape seals
///   short after it: the span's range 1..2, slices 3..4 `pending`;
/// - tape 2: the owed run is the whole set (1..2 owe one more copy, 3..4
///   two), planned whole and sealed full: `completed`, a copy;
/// - tape 3: the owed run 3..4, its span listing all four slices, sealed
///   full: a `range`, whose index names tapes 1 and 2 with their ranges.
struct SpanTapes {
    /// The catalog that wrote all three. Declared before its directory.
    conn: rusqlite::Connection,
    /// Each tape's label and medium, in [`SPAN_LABELS`] order.
    tapes: Vec<(String, MemStore)>,
    /// K: the file tape 1 ended after.
    k: i64,
    operator_secret: String,
    escrow_secret: String,
    escrow_public: String,
    _dirs: Vec<tempfile::TempDir>,
}

/// One tape of [`span_tapes`]: `units` built onto a new volume of `conn`'s
/// catalog, its index generated for `ranges`, written by the production
/// session into a `MemStore` (its early warning one byte into Layout
/// position `warning_in` of the slice id named), sealed and confirmed.
#[allow(clippy::too_many_arguments)]
fn write_span_tape(
    conn: &rusqlite::Connection,
    n: usize,
    units: &[BuildUnit],
    ranges: &[tapectl::policy::coverage::IndexRange],
    tenants: &[&TenantFixture],
    operator: &TenantFixture,
    escrow_public: &str,
    warning_in: Option<i64>,
    dirs: &mut Vec<tempfile::TempDir>,
) -> (MemStore, Option<i64>) {
    let (label, uuid) = (SPAN_LABELS[n], SPAN_UUIDS[n]);
    conn.execute(
        "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type, capacity_bytes,
                              status)
         VALUES (?1, ?2, 'lto', 'lto0', 'LTO-6', 2500000000, 'initialized')",
        rusqlite::params![label, uuid],
    )
    .unwrap();
    let volume_id = conn.last_insert_rowid();

    let work = tempfile::tempdir().unwrap();
    let catalog_db = work.path().join("catalog.db");
    let sets: Vec<i64> = units.iter().map(|u| u.stage_set_id).collect();
    db::catalog_snapshot::build_catalog_snapshot(conn, &sets, &catalog_db).unwrap();
    let index = tapectl::volume::index::generate_files_for_ranges(
        conn,
        &tapectl::policy::coverage::IndexThisTape {
            label,
            uuid,
            cartridge_serial: "",
            generation: "LTO-6",
        },
        ranges,
        &work.path().join("index"),
    )
    .unwrap();
    let inputs = BuildInputs {
        tables: None,
        label: label.to_string(),
        volume_uuid: uuid.to_string(),
        media_type: "LTO-6".to_string(),
        tapectl_version: "0.1.0-test".to_string(),
        created_at: "2026-10-21T00:00:00Z".to_string(),
        block_size: BS,
        usable_bytes: 64 * 1024 * 1024,
        enospc_buffer: 1024 * 1024,
        nominal_capacity: 2_400_000_000,
        mam_capacity: 2_400_000_000,
        mam_manufacturer: "TAPECTL-TEST".to_string(),
        mam_serial: String::new(),
        cartridge_identity_source: None,
        mam_length: 0,
        mam_loads: 0,
        units: units.to_vec(),
        tenants: tenants
            .iter()
            .map(|t| TenantInfo {
                tenant_id: t.tenant_id,
                tenant_name: t.name.clone(),
                public_keys: vec![t.public_key.clone()],
            })
            .collect(),
        operator_public_keys: vec![operator.public_key.clone()],
        escrow_public_key: Some(escrow_public.to_string()),
        catalog_db_path: Some(catalog_db),
        index: Some(index),
    };
    let session_dir = tempfile::tempdir().unwrap();
    let built = build::build(&inputs, session_dir.path()).expect("build succeeds");

    // The warning one byte into the slice's Layout entry: its first block
    // reaches it, and the session seals short after it.
    let warned_at: Option<i64> = warning_in.map(|slice_id| {
        built
            .layout
            .entries
            .iter()
            .find(|e| {
                matches!(e.kind, tapectl::volume::layout_model::ZoneKind::Slice { stage_slice_id }
                    if stage_slice_id == slice_id)
            })
            .expect("the warned slice is planned")
            .position as i64
    });
    let mut store = match warned_at {
        Some(k) => {
            let before: u64 = built
                .layout
                .entries
                .iter()
                .filter(|e| (e.position as i64) < k)
                .map(|e| e.on_tape_bytes(BS).unwrap())
                .sum();
            MemStore::new(BS as usize).with_early_warning_after(before + 1)
        }
        None => MemStore::new(BS as usize),
    };
    let keys = KeyAvailability {
        tenant_ids: tenants.iter().map(|t| t.tenant_id).collect(),
        tenants_with_active_key: tenants.iter().map(|t| t.tenant_id).collect(),
        operator_key_present: true,
        escrow_recipient_present: None,
        stage_sets_lacking_escrow: None,
    };
    let validated = built
        .into_validated(&keys, SliceCheck::Size, &mut store)
        .expect("validate");
    let planned = validated
        .plan(conn, volume_id, units)
        .expect("plan")
        .with_post_warning_bytes(Some(64 * 1024 * 1024));
    let ready = match planned.execute(conn, &mut store).expect("execute") {
        ExecuteOutcome::Ready(r) => r,
        ExecuteOutcome::Interrupted(_) => panic!("{label}: must reach Ready, got Interrupted"),
        ExecuteOutcome::Aborted(a) => {
            panic!("{label}: must reach Ready, got Aborted: {}", a.reason)
        }
    };
    let sealed = ready.seal(&mut store).expect("seal");
    let ended_after = sealed.ending().recorded_ended_after();
    assert_eq!(
        ended_after.map(i64::from),
        warned_at,
        "{label}: the tape ends where the fixture put the warning"
    );
    // What `write::finish_session` records once `seal()` returns.
    conn.execute(
        "UPDATE volumes SET sealed_at = datetime('now'), ended_after = ?2 WHERE id = ?1",
        rusqlite::params![volume_id, ended_after],
    )
    .unwrap();
    match sealed
        .confirm(conn, &mut store, Tier::Integrity)
        .expect("confirm")
    {
        ConfirmOutcome::Sealed(_) => {}
        ConfirmOutcome::Quarantined(q) => panic!("{label}: must seal, got {:?}", q.reason),
        ConfirmOutcome::Inconclusive(inc) => {
            panic!("{label}: must seal, got {:?}", inc.evidence.mismatches)
        }
    }
    dirs.push(work);
    dirs.push(session_dir);
    (store, warned_at)
}

/// Stage one unit at version 7 for `tenant`: `slices` slices of `bytes`
/// each, every block's bytes distinct, encrypted to the tenant, the
/// operator and the escrow recipient.
#[allow(clippy::too_many_arguments)]
fn stage_span_fixture_unit(
    conn: &rusqlite::Connection,
    name: &str,
    uuid: &str,
    tenant: &TenantFixture,
    operator: &TenantFixture,
    escrow_public: &str,
    slices: usize,
    bytes: usize,
    slices_dir: &Path,
) -> BuildUnit {
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, current_path, status)
         VALUES (?1, ?2, ?3, '/src/data', 'active')",
        rusqlite::params![uuid, name, tenant.tenant_id],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
         VALUES (?1, 7, 'staged', ?2, 1, ?3)",
        rusqlite::params![unit_id, format!("/src/{name}"), (slices * bytes) as i64],
    )
    .unwrap();
    let snapshot_id = conn.last_insert_rowid();
    db::files::fixture::insert(
        conn,
        snapshot_id,
        &format!("{name}/file.bin"),
        (slices * bytes) as i64,
        "regular",
        Some(&sha256_hex(name.as_bytes())),
    );
    let recipients = vec![
        tenant.public_key.clone(),
        operator.public_key.clone(),
        escrow_public.to_string(),
    ];
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size, key_fingerprints)
         VALUES (?1, 'staged', ?2, ?3)",
        rusqlite::params![
            snapshot_id,
            bytes as i64,
            serde_json::to_string(&recipients).unwrap()
        ],
    )
    .unwrap();
    let stage_set_id = conn.last_insert_rowid();
    let mut built = Vec::new();
    for slice_number in 1..=slices as i64 {
        let plaintext: Vec<u8> = (0..bytes)
            .map(|o| (o / BS as usize + 31 * slice_number as usize + name.len()) as u8)
            .collect();
        let encrypted = staging::encrypt_data(&plaintext, &recipients).unwrap();
        let (sha_plain, sha_enc) = (sha256_hex(&plaintext), sha256_hex(&encrypted));
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                       sha256_plain, sha256_encrypted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                stage_set_id,
                slice_number,
                plaintext.len() as i64,
                encrypted.len() as i64,
                sha_plain,
                sha_enc
            ],
        )
        .unwrap();
        let slice_id = conn.last_insert_rowid();
        let path = slices_dir.join(format!("slice_{slice_id}.age"));
        std::fs::write(&path, &encrypted).unwrap();
        conn.execute(
            "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
            rusqlite::params![path.to_string_lossy(), slice_id],
        )
        .unwrap();
        built.push(BuildSlice {
            continues: false,
            slice_id,
            slice_number,
            size_bytes: plaintext.len() as i64,
            encrypted_bytes: encrypted.len() as i64,
            sha256_plain: sha_plain,
            sha256_encrypted: sha_enc,
            staging_path: path,
        });
    }
    conn.execute(
        "UPDATE stage_sets SET num_slices = ?2 WHERE id = ?1",
        rusqlite::params![stage_set_id, slices as i64],
    )
    .unwrap();
    BuildUnit {
        stage_set_id,
        snapshot_id,
        unit_name: name.to_string(),
        unit_uuid: uuid.to_string(),
        tenant_id: tenant.tenant_id,
        tar_version: None,
        recorded: Default::default(),
        stream_bytes: 0,
        compression: None,
        snapshot_version: 7,
        slices: built,
        span: None,
    }
}

/// See [`SpanTapes`]. `volume write`'s span planning is not wired here (it
/// is its own task): each tape's `BuildUnit.span` is set as the planner sets
/// it, from the slices the tape plans and every slice of the set.
fn span_tapes() -> SpanTapes {
    let db_dir = tempfile::tempdir().unwrap();
    let conn = db::open(&db_dir.path().join("src.db")).unwrap();
    let keys = FixtureKeys::fresh();
    let operator = insert_tenant_keyed(&conn, "operator", true, copy_keypair(&keys.operator));
    let alpha = insert_tenant_keyed(&conn, "alpha", false, copy_keypair(&keys.alpha));
    let escrow = copy_keypair(&keys.escrow);
    let slices_dir = tempfile::tempdir().unwrap();

    let whole = stage_span_fixture_unit(
        &conn,
        WHOLE_UNIT,
        "47800000-0000-4000-8000-0000000000a1",
        &alpha,
        &operator,
        &escrow.public_key,
        1,
        2_000,
        slices_dir.path(),
    );
    let mut span = stage_span_fixture_unit(
        &conn,
        SPAN_UNIT,
        "47800000-0000-4000-8000-0000000000a2",
        &alpha,
        &operator,
        &escrow.public_key,
        SPAN_SLICES,
        SPAN_SLICE_BYTES,
        slices_dir.path(),
    );
    let every_slice = build::UnitSpan {
        slices: span.slices.iter().map(build::SpanSlice::from).collect(),
    };
    span.span = Some(every_slice);
    let set = span.stage_set_id;
    let range = |first, last| tapectl::policy::coverage::IndexRange {
        stage_set_id: set,
        slices: Some((first, last)),
    };
    let n = SPAN_SLICES as i64;

    let mut dirs = Vec::new();
    // Tape 1: the whole unit, then the span planned to its end (item 123),
    // the early warning inside its slice 2.
    let (t1, k) = write_span_tape(
        &conn,
        0,
        &[whole.clone(), span.clone()],
        &[
            tapectl::policy::coverage::IndexRange::whole(whole.stage_set_id),
            range(1, n),
        ],
        &[&alpha],
        &operator,
        &escrow.public_key,
        Some(span.slices[1].slice_id),
        &mut dirs,
    );
    // Tape 2: the owed run is the whole set; sealed full.
    let (t2, _) = write_span_tape(
        &conn,
        1,
        std::slice::from_ref(&span),
        &[range(1, n)],
        &[&alpha],
        &operator,
        &escrow.public_key,
        None,
        &mut dirs,
    );
    // Tape 3: the owed run 3..4, the span still listing all four slices.
    let tail = BuildUnit {
        slices: span.slices[2..].to_vec(),
        ..span.clone()
    };
    let (t3, _) = write_span_tape(
        &conn,
        2,
        &[tail],
        &[range(3, n)],
        &[&alpha],
        &operator,
        &escrow.public_key,
        None,
        &mut dirs,
    );
    dirs.push(slices_dir);
    dirs.push(db_dir);
    SpanTapes {
        conn,
        tapes: vec![
            (SPAN_LABELS[0].to_string(), t1),
            (SPAN_LABELS[1].to_string(), t2),
            (SPAN_LABELS[2].to_string(), t3),
        ],
        k: k.expect("tape 1 ended early"),
        operator_secret: operator.secret_key,
        escrow_secret: escrow.secret_key,
        escrow_public: escrow.public_key,
        _dirs: dirs,
    }
}

impl SpanTapes {
    /// `catalog rebuild --from-volume` of tape `n` into `conn`, with `secret`.
    fn rebuild(
        &mut self,
        conn: &rusqlite::Connection,
        n: usize,
        secret: &str,
    ) -> rebuild::RebuildReport {
        let identity: tapectl::crypto::identity::AnyIdentity = secret.parse().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let (label, store) = &mut self.tapes[n];
        rebuild::rebuild_from_store(
            conn,
            store,
            &[identity],
            Some(label.as_str()),
            "recovered",
            Some("lto0"),
            scratch.path(),
            "memstore",
            ContactSite::new(
                cfg(),
                Operation::CatalogRebuild,
                "memstore",
                Medium::NoBackend,
            ),
        )
        .unwrap_or_else(|e| panic!("rebuild of {label}: {e}"))
    }
}

/// Per volume label, in label then unit order: `(label, unit, writes.status,
/// completed_at recorded, snapshots.status)`.
type SpanWriteRow = (String, String, String, bool, String);

fn span_write_rows(conn: &rusqlite::Connection) -> Vec<SpanWriteRow> {
    conn.prepare(
        "SELECT v.label, u.name, w.status, w.completed_at IS NOT NULL, s.status
           FROM writes w
           JOIN volumes v ON v.id = w.volume_id
           JOIN snapshots s ON s.id = w.snapshot_id
           JOIN units u ON u.id = s.unit_id
          ORDER BY v.label, u.name",
    )
    .unwrap()
    .query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Every position: `(label, unit, slice number, tape position, status)`.
type SpanPositionRow = (String, String, i64, i64, String);

fn span_positions(conn: &rusqlite::Connection) -> Vec<SpanPositionRow> {
    conn.prepare(
        "SELECT v.label, u.name, sl.slice_number, CAST(wp.position AS INTEGER), wp.status
           FROM write_positions wp
           JOIN writes w ON w.id = wp.write_id
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_slices sl ON sl.id = wp.stage_slice_id
           JOIN snapshots s ON s.id = w.snapshot_id
           JOIN units u ON u.id = s.unit_id
          ORDER BY v.label, u.name, sl.slice_number",
    )
    .unwrap()
    .query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The span unit's stage set(s): `(slice number, sha256_encrypted,
/// sha256_plain, size_bytes, encrypted_bytes)` of each slice row.
fn span_slice_rows(conn: &rusqlite::Connection) -> Vec<(i64, String, String, i64, i64)> {
    conn.prepare(
        "SELECT sl.slice_number, sl.sha256_encrypted, sl.sha256_plain, sl.size_bytes,
                sl.encrypted_bytes
           FROM stage_slices sl
           JOIN stage_sets ss ON ss.id = sl.stage_set_id
           JOIN snapshots s ON s.id = ss.snapshot_id
           JOIN units u ON u.id = s.unit_id
          WHERE u.name = ?1 ORDER BY sl.slice_number",
    )
    .unwrap()
    .query_map([SPAN_UNIT], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The span unit's copies, as `audit` counts a unit's current versions.
fn span_unit_copies(conn: &rusqlite::Connection) -> i64 {
    let unit_id: i64 = conn
        .query_row("SELECT id FROM units WHERE name = ?1", [SPAN_UNIT], |r| {
            r.get(0)
        })
        .unwrap();
    conn.query_row(
        &format!(
            "SELECT {}",
            tapectl::policy::coverage::copy_count_expr(
                &tapectl::policy::coverage::CoverageQuery::current_unit("?1")
            )
        ),
        [unit_id],
        |r| r.get(0),
    )
    .unwrap()
}

fn span_snapshot_status(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT s.status FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
        [SPAN_UNIT],
        |r| r.get(0),
    )
    .unwrap()
}

/// The fixture is item 93's layout: the writing catalog's rows are `range`,
/// `completed` and `range`, each written position where the session put it,
/// and the version is current with two copies.
#[test]
fn the_span_fixture_is_item_93s_three_tapes() {
    let s = span_tapes();
    let rows = span_write_rows(&s.conn);
    let row = |label: &str, unit: &str, status: &str, snapshot: &str| {
        (
            label.to_string(),
            unit.to_string(),
            status.to_string(),
            true,
            snapshot.to_string(),
        )
    };
    assert_eq!(
        rows,
        vec![
            row("SPAN-T1", WHOLE_UNIT, "completed", "current"),
            row("SPAN-T1", SPAN_UNIT, "range", "current"),
            row("SPAN-T2", SPAN_UNIT, "completed", "current"),
            row("SPAN-T3", SPAN_UNIT, "range", "current"),
        ]
    );
    let t1: Vec<(i64, String)> = span_positions(&s.conn)
        .into_iter()
        .filter(|p| p.0 == "SPAN-T1" && p.1 == SPAN_UNIT)
        .map(|p| (p.2, p.4))
        .collect();
    assert_eq!(
        t1,
        vec![
            (1, "written".to_string()),
            (2, "written".to_string()),
            (3, "pending".to_string()),
            (4, "pending".to_string()),
        ]
    );
    assert_eq!(span_unit_copies(&s.conn), 2);
}

/// Item 130 and X24: tape 3 rebuilt alone records what it shows. Its write is
/// a `range`, its block's four slice rows are all recorded with the hashes
/// the writing catalog staged, positions are recorded for slices 3 and 4
/// only (`written`, where the session put them), and the version stays
/// `staged`, reading 0 copies, because slices 1 and 2 are on no sealed
/// volume of this catalog.
#[test]
fn tape_3_of_a_span_rebuilt_alone_is_a_range_and_its_version_stays_staged() {
    let mut s = span_tapes();
    let secret = s.operator_secret.clone();
    let dir = tempfile::tempdir().unwrap();
    let fresh = fresh_db(dir.path());
    let report = s.rebuild(&fresh, 2, &secret);

    assert_eq!(report.unsealed_reason, None);
    assert_eq!(report.ended_after, None, "tape 3 sealed full");
    assert!(
        report.unwritten_units.is_empty(),
        "{:?}",
        report.unwritten_units
    );
    assert_eq!(
        report.range_units,
        vec![rebuild::RebuiltRange {
            unit: SPAN_UNIT.to_string(),
            version: 7,
            first_slice: 3,
            last_slice: 4,
            num_slices: 4,
        }]
    );
    assert_eq!(
        span_write_rows(&fresh),
        vec![(
            "SPAN-T3".to_string(),
            SPAN_UNIT.to_string(),
            "range".to_string(),
            true,
            "staged".to_string()
        )]
    );
    assert_eq!(
        span_slice_rows(&fresh),
        span_slice_rows(&s.conn),
        "all N slice rows, each with the hashes the writing catalog staged"
    );
    let stage_sets: i64 = fresh
        .query_row("SELECT COUNT(*) FROM stage_sets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stage_sets, 1);
    let num_slices: i64 = fresh
        .query_row("SELECT num_slices FROM stage_sets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(num_slices, SPAN_SLICES as i64);
    let written_on_t3: Vec<SpanPositionRow> = span_positions(&s.conn)
        .into_iter()
        .filter(|p| p.0 == "SPAN-T3")
        .collect();
    assert_eq!(
        span_positions(&fresh),
        written_on_t3,
        "positions for slices 3 and 4 only, where the session put them"
    );
    assert_eq!(
        written_on_t3.iter().map(|p| p.2).collect::<Vec<_>>(),
        [3, 4]
    );
    assert_eq!(span_snapshot_status(&fresh), "staged");
    assert_eq!(span_unit_copies(&fresh), 0, "the version reads 0 copies");
    let set: i64 = fresh
        .query_row("SELECT id FROM stage_sets", [], |r| r.get(0))
        .unwrap();
    let per_slice: Vec<(i64, i64)> = tapectl::policy::coverage::slice_copies(&fresh, set)
        .unwrap()
        .into_iter()
        .map(|c| (c.slice_number, c.copies))
        .collect();
    assert_eq!(per_slice, [(1, 0), (2, 0), (3, 1), (4, 1)]);
    assert!(report.versions_promoted.is_empty());

    // A second run adds nothing, and says the same.
    let again = s.rebuild(&fresh, 2, &secret);
    assert!(again.is_noop(), "{again:?}");
    assert_eq!(again.range_units, report.range_units);
    assert_eq!(again.spans_in_progress, report.spans_in_progress);
}

/// Item 130's to-do list (`volume-format-v2.md` §1.5): tape 3 alone names
/// the slices the catalog still lacks, 1 and 2, and the tapes its index says
/// hold them, tape 1 (its range 1..2) and tape 2 (the whole set), beside the
/// index's list of volumes the catalog lacks.
#[test]
fn tape_3_rebuilt_alone_names_tapes_1_and_2_and_the_slices_they_hold() {
    let mut s = span_tapes();
    let secret = s.operator_secret.clone();
    let dir = tempfile::tempdir().unwrap();
    let fresh = fresh_db(dir.path());
    let report = s.rebuild(&fresh, 2, &secret);

    assert!(report.had_index, "tape 3 carries an index");
    let missing: Vec<&str> = report
        .index_volumes_missing
        .iter()
        .map(|v| v.label.as_str())
        .collect();
    assert_eq!(missing, ["SPAN-T1", "SPAN-T2"]);

    assert_eq!(report.spans_in_progress.len(), 1, "{report:?}");
    let span = &report.spans_in_progress[0];
    assert_eq!((span.unit.as_str(), span.version), (SPAN_UNIT, 7));
    assert_eq!(span.num_slices, 4);
    assert_eq!(span.missing, [1, 2], "slices 1..K");
    assert_eq!(span.describe_missing(), "slices 1-2");
    let holders: Vec<(String, Option<i64>, Option<i64>)> = span
        .holders
        .iter()
        .map(|h| (h.label.clone(), h.first_slice, h.last_slice))
        .collect();
    assert_eq!(
        holders,
        vec![
            ("SPAN-T1".to_string(), Some(1), Some(2)),
            ("SPAN-T2".to_string(), Some(1), Some(4)),
        ]
    );
    assert_eq!(span.holders[0].uuid, SPAN_UUIDS[0]);
    assert_eq!(span.holders[0].describe(), "SPAN-T1 (slices 1-2)");

    // The provenance event says what the tape holds and what is missing.
    let detail: String = fresh
        .query_row(
            "SELECT details FROM events WHERE action = 'catalog_rebuild'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        detail.contains(
            "held as a range (not a copy on its own): video/archive v7 (slices 3-4 of 4)"
        ),
        "{detail}"
    );
    assert!(detail.contains("video/archive v7 (slices 1-2)"), "{detail}");

    // Tape 1 alone: its index cannot name the later tapes (ADR-0001), so its
    // missing slices 3..4 have no holder.
    let dir = tempfile::tempdir().unwrap();
    let fresh = fresh_db(dir.path());
    let report = s.rebuild(&fresh, 0, &secret);
    assert_eq!(report.ended_after, Some(s.k as u64));
    assert_eq!(report.range_units.len(), 1);
    assert_eq!(
        (
            report.range_units[0].first_slice,
            report.range_units[0].last_slice
        ),
        (1, 2)
    );
    assert_eq!(report.spans_in_progress.len(), 1);
    assert_eq!(report.spans_in_progress[0].missing, [3, 4]);
    assert!(report.spans_in_progress[0].holders.is_empty());
    assert!(report.index_volumes_missing.is_empty());
}

/// Item 130 and X24 together: the three tapes rebuilt in any order give the
/// rows the writing catalog holds: the same statuses (`range`, `completed`,
/// `range`, and the whole unit's `completed`), the same positions and their
/// statuses (tape 1's slices 3 and 4 `pending`), one stage set, and the
/// version `current` with two copies once its last tape is in.
#[test]
fn the_three_tapes_rebuilt_in_any_order_give_the_writing_catalogs_rows() {
    let mut s = span_tapes();
    let secret = s.operator_secret.clone();
    let written_rows = span_write_rows(&s.conn);
    let written_positions = span_positions(&s.conn);
    let orders: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for order in orders {
        let dir = tempfile::tempdir().unwrap();
        let fresh = fresh_db(dir.path());
        let mut promoted: Vec<String> = Vec::new();
        for (i, &n) in order.iter().enumerate() {
            let report = s.rebuild(&fresh, n, &secret);
            promoted.extend(report.versions_promoted.clone());
            // Before the last tape the version is staged exactly while some
            // slice is still on no rebuilt tape: tape 2 alone holds it whole.
            let whole_yet =
                order[..=i].contains(&1) || (order[..=i].contains(&0) && order[..=i].contains(&2));
            assert_eq!(
                span_snapshot_status(&fresh),
                if whole_yet { "current" } else { "staged" },
                "order {order:?}, after tape {}",
                n + 1
            );
            assert_eq!(
                report.spans_in_progress.is_empty(),
                whole_yet,
                "order {order:?}, after tape {}: {:?}",
                n + 1,
                report.spans_in_progress
            );
        }
        // A Layout 3 block states no spanning key (item 288): the rows a
        // rebuild records are the rows the write recorded, whole or range.
        assert_eq!(span_write_rows(&fresh), written_rows, "order {order:?}");
        assert_eq!(span_positions(&fresh), written_positions, "order {order:?}");
        let stage_sets: i64 = fresh
            .query_row(
                "SELECT COUNT(*) FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
                   JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
                [SPAN_UNIT],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stage_sets, 1,
            "order {order:?}: the three tapes are one staging"
        );
        assert_eq!(span_unit_copies(&fresh), 2, "order {order:?}");
        // The version was made current by the rebuild that completed it,
        // unless the first tape rebuilt was tape 2, which inserted it so.
        let expect_promoted: Vec<String> = if order[0] == 1 {
            Vec::new()
        } else {
            vec![format!("{SPAN_UNIT} v7")]
        };
        assert_eq!(promoted, expect_promoted, "order {order:?}");
        // ADR-0012 item 144: a found row's promotion is logged as confirm's
        // is, the snapshot's own status-change event.
        let events: Vec<(String, String, String)> = fresh
            .prepare(
                "SELECT entity_label, old_value, new_value FROM events
                  WHERE entity_type = 'snapshot' AND action = 'sealed_current'
                    AND field = 'status' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let expect_events: Vec<(String, String, String)> = expect_promoted
            .iter()
            .map(|_| {
                (
                    SPAN_UNIT.to_string(),
                    "staged".to_string(),
                    "current".to_string(),
                )
            })
            .collect();
        assert_eq!(events, expect_events, "order {order:?}");
    }
}

/// Attestation on a range tape (#137, item 130): the slice header read is the
/// lowest-numbered slice THIS tape holds, slice 3 on tape 3, never slice 1,
/// which it does not hold. The escrow key decrypts it and attests the set.
#[test]
fn attestation_on_a_range_tape_reads_the_first_slice_it_holds() {
    let mut s = span_tapes();
    let operator = s.operator_secret.clone();
    let dir = tempfile::tempdir().unwrap();
    let fresh = fresh_db(dir.path());
    s.rebuild(&fresh, 2, &operator);
    // As for a tape whose catalog.db carried no receipt, with the original
    // escrow key registered (the DR procedure's first step).
    fresh
        .execute("UPDATE stage_sets SET key_fingerprints = NULL", [])
        .unwrap();
    register_escrow(&fresh, &s.escrow_public);
    let escrow = s.escrow_secret.clone();
    let report = s.rebuild(&fresh, 2, &escrow);
    assert!(report.key_is_escrow);
    assert_eq!(report.escrow_attest_unreadable, 0, "{report:?}");
    assert_eq!(report.escrow_attest_unparseable, 0, "{report:?}");
    assert_eq!(report.attested, 1, "{report:?}");
    assert_eq!(report.unknown_remaining, 0);
}

/// A tape with no spannable unit (1.6.0's) rebuilds exactly as before: no
/// row may span, every write `completed`, every snapshot `current`, and the
/// report and the ledger name no range, no promotion and no span.
#[test]
fn a_tape_with_no_spannable_unit_rebuilds_as_it_did_before() {
    let mut vol = build_sealed_volume(true);
    let secret = vol.operator_secret.clone();
    let scratch = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fresh = fresh_db(dir.path());
    let report = rebuild(&fresh, &mut vol, &secret, scratch.path()).unwrap();
    assert!(report.range_units.is_empty());
    assert!(report.versions_promoted.is_empty());
    assert!(report.spans_in_progress.is_empty());
    let rows: Vec<(String, String)> = fresh
        .prepare(
            "SELECT w.status, s.status FROM writes w
               JOIN snapshots s ON s.id = w.snapshot_id ORDER BY w.id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows.len(), UNITS.len());
    assert!(
        rows.iter().all(|(w, s)| w == "completed" && s == "current"),
        "{rows:?}"
    );
    let detail: String = fresh
        .query_row(
            "SELECT details FROM events WHERE action = 'catalog_rebuild'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !detail.contains("held as a range")
            && !detail.contains("made current")
            && !detail.contains("spanning"),
        "{detail}"
    );
}

// ── Issue #527: two units that carried one name ──────────────────────────

/// The uuid tape B's `photos/2019` carries: another unit than tape A's.
const OTHER_UNIT_UUID: &str = "0b0b0b0b-0000-4000-8000-000000000527";

/// [`two_tapes_of_one_version`], except that tape B's `photos/2019` is
/// ANOTHER unit of that name (#527): the same name and version, another
/// uuid, as a unit renamed away and a new unit given its old name leave
/// them, or a catalog of another generation. Its other two units are the
/// same units as tape A's, so tape B is a second copy of them.
fn two_tapes_one_name_two_units() -> (SealedVolume, SealedVolume) {
    let keys = FixtureKeys::fresh();
    let a = build_tape(TapeSpec {
        catalog_db: CatalogDb::New,
        mam_serial: "SERIAL-A",
        cartridge_identity_source: Some("mam"),
        label: LABEL,
        volume_uuid: VOL_UUID,
        keys: &keys,
        slices_per_unit: 2,
    });
    FIRST_UNIT_UUID.with(|u| u.set(Some(OTHER_UNIT_UUID)));
    let b = build_tape(TapeSpec {
        catalog_db: CatalogDb::New,
        mam_serial: "SERIAL-B",
        cartridge_identity_source: Some("mam"),
        label: LABEL_B,
        volume_uuid: VOL_UUID_B,
        keys: &keys,
        slices_per_unit: 2,
    });
    FIRST_UNIT_UUID.with(|u| u.set(None));
    (a, b)
}

fn unit_uuids_named(conn: &rusqlite::Connection, unit_name: &str) -> Vec<String> {
    conn.prepare("SELECT uuid FROM units WHERE name = ?1 ORDER BY id")
        .unwrap()
        .query_map(rusqlite::params![unit_name], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn unit_with_uuid(conn: &rusqlite::Connection, uuid: &str) -> Option<String> {
    conn.query_row(
        "SELECT name FROM units WHERE uuid = ?1",
        rusqlite::params![uuid],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}

/// Rebuild the two tapes of [`two_tapes_one_name_two_units`] into an empty
/// catalog, tape B first when `b_first`. Whichever tape comes second, its
/// `photos/2019` is a unit the catalog does not know under a name it does:
/// it is refused, by name, and no copy is counted for it. The rest of that
/// tape rebuilds.
fn two_units_of_one_name_rebuild(b_first: bool) {
    let (mut a, mut b) = two_tapes_one_name_two_units();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    let (first, second, first_uuid, second_uuid) = if b_first {
        (&mut b, &mut a, OTHER_UNIT_UUID, "unit-uuid-0000")
    } else {
        (&mut a, &mut b, "unit-uuid-0000", OTHER_UNIT_UUID)
    };

    rebuild(&conn, first, &secret, scratch.path()).expect("rebuild the first tape");
    // Before: one tape, one copy of each unit.
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 1, "{unit_name} before");
    }

    let report = rebuild(&conn, second, &secret, scratch.path()).expect("rebuild the second tape");

    // After: the unit of the second tape's that only shares a name is not
    // attached to the first's. One unit of that name, the first tape's, with
    // one stage set of v7 and one copy.
    assert_eq!(
        unit_uuids_named(&conn, "photos/2019"),
        vec![first_uuid.to_string()]
    );
    assert_eq!(stage_sets_of_v7(&conn, "photos/2019"), 1);
    assert_eq!(
        copies(&conn, "photos/2019"),
        1,
        "the second tape's photos/2019 is another unit: no copy of this one"
    );
    assert_eq!(unit_with_uuid(&conn, second_uuid), None);
    // The rest of the tape rebuilt: its other units are the same units, and
    // now have two copies.
    for (unit_name, _, _) in &UNITS[1..] {
        assert_eq!(copies(&conn, unit_name), 2, "{unit_name} after");
    }
    assert_eq!(report.stage_sets, UNITS.len() - 1, "{report:?}");

    // The report says which unit was refused, with both uuids and the way on.
    assert_eq!(
        report.refused_units,
        vec![rebuild::RefusedUnit {
            unit: "photos/2019".to_string(),
            version: 7,
            tape_uuid: second_uuid.to_string(),
            catalog_uuid: first_uuid.to_string(),
        }]
    );
    let why = report.refused_units[0].describe();
    assert!(
        why.contains(second_uuid) && why.contains(first_uuid),
        "{why}"
    );
    assert!(
        why.contains("tapectl unit rename photos/2019 <new name>"),
        "{why}"
    );
    let detail: String = conn
        .query_row(
            "SELECT details FROM events WHERE action = 'catalog_rebuild' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        detail.contains("REFUSED") && detail.contains(second_uuid),
        "{detail}"
    );

    // r33 ruling 5: a refused unit goes under the same mark, with its own
    // reason, and so into `audit` and the retire family's warnings.
    let marked = |conn: &rusqlite::Connection| {
        let pending = rebuild::version_conflicts_pending(conn, None).unwrap();
        assert_eq!(pending.len(), 1, "{pending:?}");
        let m = &pending[0];
        assert_eq!(
            (
                m.unit.as_str(),
                m.unit_uuid.as_str(),
                m.version,
                m.verdict.as_str()
            ),
            ("photos/2019", second_uuid, 7, "refused"),
            "{m:?}"
        );
        assert!(
            m.fact().contains("refused as another unit of that name"),
            "{}",
            m.fact()
        );
        // Review of r33, S3: the action says how the mark ends, both ways
        // (the rename is followed in
        // `a_refused_unit_is_rebuilt_once_the_catalogs_unit_is_renamed`).
        let way_on = m.way_on();
        for ends in [
            "`tapectl unit rename photos/2019 <new name>`",
            "`tapectl catalog rebuild` of this tape",
            &format!("`tapectl volume retire {}`", m.volume),
        ] {
            assert!(way_on.contains(ends), "{ends:?} in: {way_on}");
        }
    };
    marked(&conn);

    // A re-run refuses it again and changes nothing.
    let again = rebuild(&conn, second, &secret, scratch.path()).unwrap();
    assert_eq!(again.refused_units, report.refused_units);
    assert!(again.is_noop(), "{again:?}");
    assert_eq!(copies(&conn, "photos/2019"), 1);
    marked(&conn);
    assert_eq!(
        conflict_events(&conn, rebuild::VERSION_CONFLICT_EVENT),
        1,
        "not doubled"
    );
}

#[test]
fn a_unit_of_a_known_name_and_another_uuid_is_refused_a_then_b() {
    two_units_of_one_name_rebuild(false);
}

#[test]
fn a_unit_of_a_known_name_and_another_uuid_is_refused_b_then_a() {
    two_units_of_one_name_rebuild(true);
}

/// The way on the refusal names: rename the catalog's unit and rebuild the
/// tape again. The tape's unit is then recorded under its own uuid and its
/// own name, each unit with its own one copy.
#[test]
fn a_refused_unit_is_rebuilt_once_the_catalogs_unit_is_renamed() {
    let (mut a, mut b) = two_tapes_one_name_two_units();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    rebuild(&conn, &mut a, &secret, scratch.path()).unwrap();
    let refused = rebuild(&conn, &mut b, &secret, scratch.path()).unwrap();
    assert_eq!(refused.refused_units.len(), 1);

    tapectl::unit::rename_unit(&conn, "photos/2019", "photos/2019-a").unwrap();
    let report = rebuild(&conn, &mut b, &secret, scratch.path()).unwrap();

    assert!(report.refused_units.is_empty(), "{report:?}");
    assert_eq!((report.units, report.stage_sets), (1, 1), "{report:?}");
    // r33: recorded now, so the refused unit's mark is answered.
    assert_eq!(report.version_conflicts_settled, vec!["photos/2019 v7"]);
    assert!(rebuild::version_conflicts_pending(&conn, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        unit_with_uuid(&conn, OTHER_UNIT_UUID).as_deref(),
        Some("photos/2019")
    );
    assert_eq!(
        unit_with_uuid(&conn, "unit-uuid-0000").as_deref(),
        Some("photos/2019-a")
    );
    assert_eq!(copies(&conn, "photos/2019"), 1);
    assert_eq!(copies(&conn, "photos/2019-a"), 1);
    assert_restorable_from(&conn, &mut b);
}

// ── Issue #527, B14: one unit in two stage sets on one tape ──────────────

/// `(version, key_fingerprints, slice_size)` of every stage set of the unit
/// of `uuid`, by version.
fn sets_of_unit(conn: &rusqlite::Connection, uuid: &str) -> Vec<(i64, Option<String>, i64)> {
    conn.prepare(
        "SELECT s.version, ss.key_fingerprints, ss.slice_size FROM stage_sets ss
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE u.uuid = ?1 ORDER BY s.version",
    )
    .unwrap()
    .query_map(rusqlite::params![uuid], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The facts only `catalog.db` carries of a stage set (its escrow receipt
/// and its slice size) are the facts of THAT stage set, found by the
/// block's `stage_set_id` and the unit's uuid, never by the unit's name. By
/// name, both of a unit's sets took the higher-id set's: version 7, staged
/// before the escrow recipient was registered (a real gap), read `covered`.
#[test]
fn two_stage_sets_of_one_unit_on_one_tape_keep_their_own_receipts() {
    TWO_VERSIONS_OF_ONE_UNIT.with(|t| t.set(true));
    let mut vol = build_sealed_volume_with(CatalogDb::New);
    TWO_VERSIONS_OF_ONE_UNIT.with(|t| t.set(false));
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();

    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();

    let written = sets_of_unit(&vol.source_conn, "unit-uuid-0000");
    assert_eq!(
        written.iter().map(|s| s.0).collect::<Vec<_>>(),
        vec![7, 8],
        "the fixture writes one unit in two stage sets"
    );
    assert_ne!(written[0].1, written[1].1, "two receipts");
    assert_ne!(written[0].2, written[1].2, "two slice sizes");
    assert_eq!(sets_of_unit(&conn, "unit-uuid-0000"), written);

    // The verdict the receipts give: v7 is a gap, v8 covered.
    let escrow_pub = vol.escrow_public.clone();
    let verdict = |receipt: &Option<String>| {
        tapectl::policy::escrow::marker(
            receipt.as_deref(),
            tapectl::policy::escrow::Origin::parse("rebuilt"),
            Some(&escrow_pub),
        )
    };
    let rebuilt = sets_of_unit(&conn, "unit-uuid-0000");
    assert_ne!(verdict(&rebuilt[0].1), verdict(&rebuilt[1].1));
    assert_eq!(verdict(&rebuilt[1].1), verdict(&written[1].1));
    assert_eq!(verdict(&rebuilt[0].1), verdict(&written[0].1));
}

/// Attestation finds the stage set whose slice header it reads by the unit's
/// uuid (#527: a unit is its uuid). By name, a unit renamed since the tape
/// was written (`unit rename` mints no version and the tape keeps the old
/// name) was never found, so its coverage stayed unknown however often the
/// escrow key was given.
#[test]
fn a_unit_renamed_since_the_tape_was_written_is_attested() {
    let mut vol = build_sealed_volume_without_receipts();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    register_escrow(&conn, &vol.escrow_public);
    let scratch = tempfile::tempdir().unwrap();

    let op = vol.operator_secret.clone();
    let first = rebuild(&conn, &mut vol, &op, scratch.path()).unwrap();
    assert_eq!(first.unknown_remaining, UNITS.len() as i64);

    tapectl::unit::rename_unit(&conn, "photos/2019", "photos/2019-renamed").unwrap();
    let esc = vol.escrow_secret.clone();
    let second = rebuild(&conn, &mut vol, &esc, scratch.path()).unwrap();
    assert_eq!(second.units, 0, "the renamed unit is found by its uuid");
    assert_eq!(second.attested, UNITS.len(), "{second:?}");
    assert_eq!(second.unknown_remaining, 0);
}

// ── T4.9: the file table and the id map come back from the tape ──
//
// ADR-0012 items 265 and 276 (#557, #564), `volume-format-v3.md` §1.4: a
// rebuild restores each staging's file table and id map from the operator
// envelope's `catalog.db`, and from nowhere else, so a copy written after a
// rebuild carries both. Everything here is made by `stage create` and the
// real write session on a `MemStore`; no staged unit is built by hand.

mod tables {
    use std::fs;
    use std::io::Read;
    use std::path::PathBuf;

    use rusqlite::{params, Connection};

    use tapectl::config::{Config, TapectlPaths};
    use tapectl::policy::coverage::IndexThisTape;
    use tapectl::volume::build::{self, BuildInputs, TenantInfo};
    use tapectl::volume::format;
    use tapectl::volume::layout_model::{KeyAvailability, Layout, SliceCheck, ZoneKind};
    use tapectl::volume::session::{ConfirmOutcome, ExecuteOutcome};
    use tapectl::volume::{index, recovery, write};

    use super::*;

    const TBS: u64 = 4096;
    const OPERATOR: &str = "quandong-operator-t49";
    const TENANT: &str = "loquat-tenant-t49";
    const UNIT: &str = "loquat-unit-t49";
    const UUID_A: &str = "a4900000-0000-4000-8000-0000000000a1";
    const UUID_B: &str = "a4900000-0000-4000-8000-0000000000b2";
    /// An id in the unit's ACL that no host names: a row with no name.
    const ACL_ID: u32 = 4_242_931;

    /// A tapectl home with its operator, one tenant and the escrow
    /// recipient, and one unit made by `stage create`.
    struct Home {
        conn: Connection,
        paths: TapectlPaths,
        stage_set_id: i64,
        _tmp: tempfile::TempDir,
    }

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

    fn config(staging: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config.defaults.slice_size = "64K".to_string();
        config
    }

    fn home() -> Home {
        home_leaving_out(&[])
    }

    /// [`home`], the unit's snapshot leaving out what matches `excludes`:
    /// two `.iso` files and a folder `cache` of one.
    fn home_leaving_out(excludes: &[&str]) -> Home {
        let tmp = tempfile::tempdir().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let conn = db::open(&paths.db_file).unwrap();
        let staging = tmp.path().join("staging");
        let sources = tmp.path().join("sources");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(sources.join(UNIT).join("inner")).unwrap();
        let mut config = config(&staging);
        config.defaults.global_excludes = excludes.iter().map(|e| e.to_string()).collect();
        tapectl::tenant::add_tenant(&conn, &paths, OPERATOR, None, true).unwrap();
        tapectl::tenant::add_tenant(&conn, &paths, TENANT, None, false).unwrap();
        tapectl::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();

        // A file larger than a slice (a long member's run), small files, a
        // symbolic link, a hard link and an ACL entry naming an id no host
        // names.
        let dir = sources.join(UNIT);
        fs::write(dir.join("large.bin"), noise(150_000, 3)).unwrap();
        fs::write(dir.join("small.txt"), noise(3_000, 4)).unwrap();
        fs::write(dir.join("inner/deep.dat"), noise(20_000, 5)).unwrap();
        if !excludes.is_empty() {
            fs::create_dir(dir.join("cache")).unwrap();
            fs::write(dir.join("cache/c"), noise(700, 6)).unwrap();
            fs::write(dir.join("one.iso"), noise(30, 7)).unwrap();
            fs::write(dir.join("inner/two.iso"), noise(4, 8)).unwrap();
        }
        std::os::unix::fs::symlink("small.txt", dir.join("a-symlink")).unwrap();
        fs::hard_link(dir.join("small.txt"), dir.join("hardlink.txt")).unwrap();
        let acl = std::process::Command::new("setfacl")
            .arg("-m")
            .arg(format!("u:{ACL_ID}:r"))
            .arg(dir.join("small.txt"))
            .status()
            .is_ok_and(|s| s.success());
        assert!(acl, "setfacl must work on the test's file system");
        tapectl::unit::init_unit_with_config(
            &conn,
            &config,
            dir.to_str().unwrap(),
            TENANT,
            Some(UNIT),
            &[],
            None,
        )
        .unwrap();
        let snapshot = tapectl::staging::snapshot_create(&conn, UNIT, &config).unwrap();
        let stage_set_id = tapectl::staging::stage_create(&conn, &paths, &config, snapshot, true)
            .unwrap_or_else(|e| panic!("stage create: {e}"));
        Home {
            conn,
            paths,
            stage_set_id,
            _tmp: tmp,
        }
    }

    fn public_keys(conn: &Connection, tenant: &str) -> Vec<String> {
        conn.prepare(
            "SELECT k.public_key FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
              WHERE t.name = ?1 AND k.is_active = 1 ORDER BY k.id",
        )
        .unwrap()
        .query_map(params![tenant], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    /// `volume write` of everything staged in `conn`, as it builds a tape,
    /// through the real session into a `MemStore`. `strip_tables` empties
    /// the on-tape `catalog.db`'s `stage_files` and `stage_ids` before it is
    /// packed: a tape whose operator envelope carries no table.
    fn write_tape(
        conn: &Connection,
        label: &str,
        uuid: &str,
        strip_tables: bool,
    ) -> (Layout, MemStore) {
        let sql = if strip_tables {
            "DELETE FROM stage_files; DELETE FROM stage_ids;"
        } else {
            ""
        };
        write_tape_editing(conn, label, uuid, sql)
    }

    /// [`write_tape`], `sql` run on the on-tape `catalog.db` before it is
    /// packed.
    fn write_tape_editing(
        conn: &Connection,
        label: &str,
        uuid: &str,
        sql: &str,
    ) -> (Layout, MemStore) {
        let units = write::staged_build_units(conn, cfg()).expect("the staged selection");
        let ids: Vec<i64> = units.iter().map(|u| u.stage_set_id).collect();
        let work = tempfile::tempdir().unwrap();
        let index = index::generate_files_for_ranges(
            conn,
            &IndexThisTape {
                label,
                uuid,
                cartridge_serial: "",
                generation: "LTO-6",
            },
            &tapectl::policy::coverage::IndexRange::whole_sets(&ids),
            &work.path().join("index"),
        )
        .unwrap();
        let tables = write::generate_tables(conn, &units, &work.path().join("tables")).unwrap();
        let catalog_db = work.path().join("catalog.db");
        db::ontape_catalog::write(conn, &ids, &catalog_db).unwrap();
        Connection::open(&catalog_db)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        let tenant_ids: Vec<i64> = vec![units[0].tenant_id];
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status, uuid)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized', ?2)",
            params![label, uuid],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        let escrow: String = conn
            .query_row(
                "SELECT public_key FROM encryption_keys WHERE is_escrow = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let inputs = BuildInputs {
            label: label.to_string(),
            volume_uuid: uuid.to_string(),
            media_type: "LTO-6".to_string(),
            tapectl_version: env!("CARGO_PKG_VERSION").to_string(),
            created_at: "2026-11-18T00:00:00Z".to_string(),
            block_size: TBS,
            usable_bytes: 512 * 1024 * 1024,
            enospc_buffer: 0,
            nominal_capacity: 2_500_000_000_000,
            mam_capacity: 2_500_000_000_000,
            mam_manufacturer: "TAPECTL-TEST".to_string(),
            mam_serial: String::new(),
            cartridge_identity_source: None,
            mam_length: 0,
            mam_loads: 0,
            units: units.clone(),
            tenants: vec![TenantInfo {
                tenant_id: tenant_ids[0],
                tenant_name: TENANT.to_string(),
                public_keys: public_keys(conn, TENANT),
            }],
            operator_public_keys: public_keys(conn, OPERATOR),
            escrow_public_key: Some(escrow),
            catalog_db_path: Some(catalog_db),
            index: Some(index),
            tables: Some(tables),
        };
        let session_dir = tempfile::tempdir().unwrap();
        let built = build::build(&inputs, session_dir.path()).expect("build succeeds");
        let layout = built.layout.clone();
        let keys = KeyAvailability {
            tenant_ids: tenant_ids.clone(),
            tenants_with_active_key: tenant_ids.iter().copied().collect(),
            operator_key_present: true,
            escrow_recipient_present: Some(true),
            stage_sets_lacking_escrow: None,
        };
        let mut store = MemStore::new(TBS as usize);
        let validated = built
            .into_validated(&keys, SliceCheck::FullHash, &mut store)
            .expect("validate passes for a tape of real stagings");
        let planned = validated.plan(conn, volume_id, &units).expect("plan");
        let ExecuteOutcome::Ready(ready) = planned.execute(conn, &mut store).expect("execute")
        else {
            panic!("the write must reach Ready");
        };
        let pending = ready.seal(&mut store).expect("seal");
        match pending
            .confirm(conn, &mut store, Tier::Integrity)
            .expect("confirm")
        {
            ConfirmOutcome::Sealed(_) => {}
            _ => panic!("the tape must seal"),
        }
        drop(work);
        (layout, store)
    }

    /// The catalog a lost home is rebuilt into: new, with the tenants and
    /// every key the writing home had (the keys adopted, ADR-0012 item 42),
    /// and nothing else.
    fn lost_home(from: &Home, dir: &std::path::Path) -> Connection {
        let dr = db::open(&dir.join("dr.db")).unwrap();
        dr.execute(
            "ATTACH DATABASE ?1 AS writing",
            [from.paths.db_file.to_string_lossy().as_ref()],
        )
        .unwrap();
        dr.execute_batch(
            "INSERT INTO main.tenants SELECT * FROM writing.tenants;
             INSERT INTO main.encryption_keys SELECT * FROM writing.encryption_keys;
             DETACH DATABASE writing;",
        )
        .unwrap();
        dr
    }

    fn rebuild_tape(
        dr: &Connection,
        from: &Home,
        store: &mut MemStore,
        label: &str,
    ) -> rebuild::RebuildReport {
        let ids = tapectl::crypto::keys::load_tenant_identities(
            &from.conn,
            &from.paths.keys_dir,
            OPERATOR,
        )
        .unwrap()
        .identities;
        let scratch = tempfile::tempdir().unwrap();
        rebuild::rebuild_from_store(
            dr,
            store,
            &ids,
            Some(label),
            "recovered",
            Some("lto0"),
            scratch.path(),
            "memstore",
            ContactSite::new(
                cfg(),
                Operation::CatalogRebuild,
                "memstore",
                Medium::NoBackend,
            ),
        )
        .unwrap_or_else(|e| panic!("rebuild of {label}: {e}"))
    }

    /// `volume read-slices` of the rebuilt unit from `store` into a staging
    /// directory of its own.
    fn stage_again(dr: &Connection, store: &mut MemStore, label: &str, staging: &std::path::Path) {
        recovery::read_slices(
            dr,
            &config(staging),
            label,
            UNIT,
            None,
            store,
            ContactSite::new(
                cfg(),
                Operation::VolumeReadSlices,
                "memstore",
                Medium::NoBackend,
            ),
        )
        .unwrap_or_else(|e| panic!("read-slices: {e}"));
    }

    fn the_stage_set(conn: &Connection) -> i64 {
        conn.query_row("SELECT id FROM stage_sets", [], |r| r.get(0))
            .unwrap()
    }

    /// One tar's members, `(name, bytes)` in order.
    type Members = Vec<(String, Vec<u8>)>;

    /// The members of every envelope of `store`'s tape that `identities`
    /// open, `(position, type label, members)`, the members `(name, bytes)`
    /// in tar order.
    fn envelopes(
        layout: &Layout,
        store: &MemStore,
        identities: &[tapectl::crypto::identity::AnyIdentity],
    ) -> Vec<(i32, String, Members)> {
        let size = layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::FrontIndex))
            .and_then(|e| e.size_bytes)
            .expect("File 3 is sized") as usize;
        let fi =
            format::parse_front_index(&String::from_utf8_lossy(&store.files[3][..size])).unwrap();
        let mut out = Vec::new();
        for e in fi.iter().filter(|e| e.type_label.contains("envelope")) {
            let bytes = &store.files[e.position as usize][..e.size_bytes.unwrap() as usize];
            let Ok(reader) = age::Decryptor::new(bytes)
                .unwrap()
                .decrypt(identities.iter().map(|i| i as &dyn age::Identity))
            else {
                continue;
            };
            let mut archive = tar::Archive::new(reader);
            let members = archive
                .entries()
                .unwrap()
                .map(|m| {
                    let mut m = m.unwrap();
                    let name = m.path().unwrap().to_string_lossy().into_owned();
                    let mut bytes = Vec::new();
                    m.read_to_end(&mut bytes).unwrap();
                    (name, bytes)
                })
                .collect();
            out.push((e.position, e.type_label.clone(), members));
        }
        out
    }

    /// The staging's file table and id map text in a tenant envelope:
    /// `(file table, id map)`.
    fn tenant_tables(members: &[(String, Vec<u8>)]) -> (Vec<u8>, Vec<u8>) {
        let pick = |want_ids: bool| {
            let found: Vec<_> = members
                .iter()
                .filter(|(n, _)| n.starts_with("tables/") && n.ends_with(".ids.tsv") == want_ids)
                .collect();
            assert_eq!(found.len(), 1, "one table in {:?}", names(members));
            found[0].1.clone()
        };
        (pick(false), pick(true))
    }

    fn names(members: &[(String, Vec<u8>)]) -> Vec<&str> {
        members.iter().map(|(n, _)| n.as_str()).collect()
    }

    /// The staging's facts a copy's MANIFEST and a later write read.
    type Facts = (Option<i64>, Option<String>, Option<i64>, Option<String>);

    fn facts(conn: &Connection, id: i64) -> Facts {
        conn.query_row(
            "SELECT stream_bytes, compression, compression_level, tar_version
               FROM stage_sets WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    fn slice_facts(conn: &Connection, id: i64) -> Vec<(i64, i64, i64, String, String, bool)> {
        conn.prepare(
            "SELECT slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted,
                    continues
               FROM stage_slices WHERE stage_set_id = ?1 ORDER BY slice_number",
        )
        .unwrap()
        .query_map(params![id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    /// T4.9's Done-when. A tape is written from real stagings, the catalog is
    /// lost, the tape is rebuilt into a new one: its rows for the staging
    /// (the table, the map, the stream's length, the compression, the
    /// writer's tar and each slice's `continues`) equal the writing
    /// catalog's. The unit is staged again from the tape and a second copy
    /// is written from the rebuilt catalog: its tenant envelope carries the
    /// very text of the table and the map the first copy's does, byte for
    /// byte, and its operator `catalog.db` carries the rows.
    #[test]
    fn a_copy_written_after_a_rebuild_carries_the_same_table_and_map() {
        let h = home();
        let (layout_a, mut store_a) = write_tape(&h.conn, "T49-A", UUID_A, false);
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());

        let report = rebuild_tape(&dr, &h, &mut store_a, "T49-A");
        assert_eq!(report.tables_restored, 1, "{report:?}");
        assert!(report.sets_without_table.is_empty(), "{report:?}");
        let rebuilt = the_stage_set(&dr);

        // The rows equal the writing catalog's.
        let table = db::stage_files::load(&h.conn, h.stage_set_id).unwrap();
        assert!(table.len() >= 6, "the unit's members: {}", table.len());
        assert_eq!(db::stage_files::load(&dr, rebuilt).unwrap(), table);
        let map = db::stage_ids::load(&h.conn, h.stage_set_id).unwrap();
        assert!(
            map.iter().any(|r| r.id == ACL_ID && r.name.is_none()),
            "the ACL's id is a row with no name: {map:?}"
        );
        assert_eq!(db::stage_ids::load(&dr, rebuilt).unwrap(), map);
        assert_eq!(facts(&dr, rebuilt), facts(&h.conn, h.stage_set_id));
        assert!(facts(&dr, rebuilt).0.is_some(), "the stream's length");
        let slices = slice_facts(&h.conn, h.stage_set_id);
        assert!(slices.iter().any(|s| s.5), "the large file is a run");
        assert_eq!(slice_facts(&dr, rebuilt), slices);

        // The second copy, written from the rebuilt catalog.
        let staging = tempfile::tempdir().unwrap();
        stage_again(&dr, &mut store_a, "T49-A", staging.path());
        let (layout_b, store_b) = write_tape(&dr, "T49-B", UUID_B, false);

        let tenant =
            tapectl::crypto::keys::load_tenant_identities(&h.conn, &h.paths.keys_dir, TENANT)
                .unwrap()
                .identities;
        let of_a = envelopes(&layout_a, &store_a, &tenant);
        let of_b = envelopes(&layout_b, &store_b, &tenant);
        assert_eq!(of_a.len(), 2, "the envelope and its backup");
        assert_eq!(of_b.len(), 2, "the envelope and its backup");
        let (table_a, map_a) = tenant_tables(&of_a[0].2);
        for (position, _, members) in of_a.iter().chain(&of_b) {
            let (t, m) = tenant_tables(members);
            assert_eq!((&t, &m), (&table_a, &map_a), "envelope at {position}");
        }
        assert!(!table_a.is_empty() && !map_a.is_empty());

        // The second copy's operator `catalog.db` carries the same rows.
        let operator =
            tapectl::crypto::keys::load_tenant_identities(&h.conn, &h.paths.keys_dir, OPERATOR)
                .unwrap()
                .identities;
        let operator_b = envelopes(&layout_b, &store_b, &operator);
        let (_, _, members) = operator_b
            .iter()
            .find(|(_, label, _)| label == "operator_envelope")
            .expect("an operator envelope");
        let out = tempfile::tempdir().unwrap();
        let path: PathBuf = out.path().join("catalog.db");
        fs::write(
            &path,
            &members.iter().find(|(n, _)| n == "catalog.db").unwrap().1,
        )
        .unwrap();
        let (on_tape, _) = db::ontape_catalog::read_all_but_files(&path).unwrap();
        let on_tape_set = db::ontape_catalog::stage_sets_with_tables(&on_tape).unwrap();
        assert_eq!(on_tape_set.len(), 1);
        assert_eq!(
            db::ontape_catalog::file_table(&on_tape)
                .unwrap()
                .rows(on_tape_set[0])
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            table
        );
        assert_eq!(
            db::ontape_catalog::id_map(&on_tape, on_tape_set[0]).unwrap(),
            map
        );
    }

    /// A rebuild only adds: the same tape rebuilt again records nothing, and
    /// a catalog that kept the table but lost the map gets the map back and
    /// the table untouched.
    #[test]
    fn a_second_rebuild_adds_nothing_and_a_lost_map_alone_comes_back() {
        let h = home();
        let (_, mut store) = write_tape(&h.conn, "T49-A", UUID_A, false);
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        let first = rebuild_tape(&dr, &h, &mut store, "T49-A");
        assert_eq!(first.tables_restored, 1);
        let again = rebuild_tape(&dr, &h, &mut store, "T49-A");
        assert!(again.is_noop(), "{again:?}");
        assert_eq!(again.tables_restored, 0);

        let id = the_stage_set(&dr);
        let map = db::stage_ids::load(&dr, id).unwrap();
        let table = db::stage_files::load(&dr, id).unwrap();
        dr.execute("DELETE FROM stage_ids", []).unwrap();
        let third = rebuild_tape(&dr, &h, &mut store, "T49-A");
        assert_eq!(third.tables_restored, 1, "{third:?}");
        assert_eq!(db::stage_ids::load(&dr, id).unwrap(), map);
        assert_eq!(db::stage_files::load(&dr, id).unwrap(), table);

        // The writing catalog itself, rebuilt from its own tape, keeps what
        // it holds.
        let before = db::stage_files::load(&h.conn, h.stage_set_id).unwrap();
        let own = rebuild_tape(&h.conn, &h, &mut store, "T49-A");
        assert_eq!(own.tables_restored, 0, "{own:?}");
        assert_eq!(
            db::stage_files::load(&h.conn, h.stage_set_id).unwrap(),
            before
        );
    }

    /// A tape whose operator `catalog.db` carries no table for a staging is
    /// still rebuilt (its slices and positions are worth recording), the
    /// report names the staging, and the write of it is refused by name
    /// until it is staged again (item 265).
    #[test]
    fn a_tape_with_no_table_in_its_catalog_db_is_named_and_a_write_of_it_is_refused() {
        let h = home();
        let (_, mut store) = write_tape(&h.conn, "T49-A", UUID_A, true);
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        let report = rebuild_tape(&dr, &h, &mut store, "T49-A");
        assert_eq!(report.tables_restored, 0, "{report:?}");
        assert_eq!(report.sets_without_table, [format!("{UNIT} v1")]);
        assert!(!db::stage_files::exists(&dr, the_stage_set(&dr)).unwrap());

        let staging = tempfile::tempdir().unwrap();
        stage_again(&dr, &mut store, "T49-A", staging.path());
        let refusal = write::staged_build_units(&dr, cfg())
            .expect_err("a unit with no table is refused")
            .to_string();
        assert!(
            refusal.contains(UNIT) && refusal.contains("file table"),
            "{refusal}"
        );
    }

    // ── 2.5.0: when a version was taken, what it left out, which tapectl
    // staged it. The rule of all of it: a tape states one of these only when
    // its writer's catalog recorded it. ──

    /// What a catalog says of its one version and staging, the left-out rows
    /// last: the facts [`GIVEN`] sets.
    #[derive(Debug, PartialEq, Default)]
    struct Said {
        taken_at: Option<String>,
        left_out_recorded: bool,
        staged_at: Option<String>,
        tapectl_version: Option<String>,
        tar_command: Option<String>,
        decrypt_proof: Option<String>,
        left_out: Vec<db::snapshot_left_out::LeftOut>,
    }

    /// [`Said`] of a catalog, or of a `catalog.db` off a tape: the columns
    /// have the same names in both.
    fn said(conn: &Connection) -> Said {
        let mut said = conn
            .query_row(
                "SELECT s.taken_at, s.left_out_recorded, ss.staged_at, ss.tapectl_version,
                        ss.tar_command, ss.decrypt_proof
                   FROM snapshots s JOIN stage_sets ss ON ss.snapshot_id = s.id",
                [],
                |r| {
                    Ok(Said {
                        taken_at: r.get(0)?,
                        left_out_recorded: r.get(1)?,
                        staged_at: r.get(2)?,
                        tapectl_version: r.get(3)?,
                        tar_command: r.get(4)?,
                        decrypt_proof: r.get(5)?,
                        left_out: Vec::new(),
                    })
                },
            )
            .unwrap();
        let id: i64 = conn
            .query_row("SELECT id FROM snapshots", [], |r| r.get(0))
            .unwrap();
        said.left_out = db::snapshot_left_out::load(conn, id).unwrap();
        said
    }

    /// Dates and a release no test run has: a value of the day, or of this
    /// build, is seen for what it is.
    const GIVEN: &str = "UPDATE snapshots SET taken_at = '2021-02-03 04:05:06';
         UPDATE stage_sets SET staged_at = '2021-02-04 05:06:07', tapectl_version = '9.8.7',
                               decrypt_proof = '[\"age1pq1given\"]';";

    /// What a tapectl before 2.5.0 leaves of the same work: the rows as they
    /// are, none of the new facts. Its `staged_at` and its left-out rows stay,
    /// as they do in a catalog 2.5.0 finds.
    const AS_2_4_0: &str = "UPDATE snapshots SET taken_at = NULL, left_out_recorded = 0;
         UPDATE stage_sets SET tapectl_version = NULL, decrypt_proof = NULL;";

    /// The operator envelope's MANIFEST text and `catalog.db`, and the tenant
    /// envelope's MANIFEST, of `store`'s tape.
    fn said_on_tape(from: &Home, layout: &Layout, store: &MemStore) -> (String, Said, String) {
        let ids = |tenant: &str| {
            tapectl::crypto::keys::load_tenant_identities(&from.conn, &from.paths.keys_dir, tenant)
                .unwrap()
                .identities
        };
        let member = |members: &Members, name: &str| {
            members.iter().find(|(n, _)| n == name).unwrap().1.clone()
        };
        let operator = envelopes(layout, store, &ids(OPERATOR));
        let (_, _, operator) = operator
            .iter()
            .find(|(_, label, _)| label == "operator_envelope")
            .expect("an operator envelope");
        let tenant = envelopes(layout, store, &ids(TENANT));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.db");
        fs::write(&path, member(operator, "catalog.db")).unwrap();
        (
            String::from_utf8(member(operator, "MANIFEST.toml")).unwrap(),
            said(&Connection::open(&path).unwrap()),
            String::from_utf8(member(&tenant[0].2, "MANIFEST.toml")).unwrap(),
        )
    }

    /// The keys 2.5.0 adds to a unit's block of MANIFEST.toml.
    const NEW_KEYS: [&str; 3] = ["staged_by_tapectl", "snapshot_taken_at", "left_out"];

    /// Every fact the writing catalog recorded is on the tape, in the
    /// MANIFEST of both envelopes and the operator's `catalog.db`; a rebuild
    /// gives them back exactly; and a copy written from the rebuilt catalog
    /// states the very same, not the day or the build of the copy.
    #[test]
    fn a_rebuild_brings_back_every_fact_the_writing_catalog_recorded() {
        let h = home_leaving_out(&["*.iso", "cache/"]);
        // As the commands themselves leave it, before the dates are set.
        let own = said(&h.conn);
        assert!(own.taken_at.is_some() && own.staged_at.is_some() && own.left_out_recorded);
        assert_eq!(
            own.tapectl_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(own.tar_command.is_some());
        h.conn.execute_batch(GIVEN).unwrap();
        let writers = said(&h.conn);
        assert_eq!(writers.left_out.len(), 3);

        let (layout_a, mut store_a) = write_tape(&h.conn, "T49-A", UUID_A, false);
        let (manifest, on_tape, tenant) = said_on_tape(&h, &layout_a, &store_a);
        assert_eq!(on_tape, writers);
        let block = "staged_by_tapectl = \"9.8.7\"\n\
             snapshot_taken_at = \"2021-02-03T04:05:06Z\"\n\
             left_out_files = 3\n\
             left_out_bytes = 734\n\
             \n\
             [[units.left_out]]\n\
             reason = \"pattern\"\n\
             pattern = \"*.iso\"\n\
             files = 2\n\
             bytes = 34\n\
             \n\
             [[units.left_out]]\n\
             reason = \"pattern\"\n\
             pattern = \"cache/\"\n\
             files = 1\n\
             bytes = 700\n\
             \n\
             [[units.slices]]\n";
        for text in [&manifest, &tenant] {
            assert!(text.contains(block), "{text}");
            assert!(!text.contains("one.iso"), "no path is in it: {text}");
        }

        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        let report = rebuild_tape(&dr, &h, &mut store_a, "T49-A");
        assert!(report.facts_filled.is_empty(), "inserted: {report:?}");
        assert_eq!(said(&dr), writers);
        assert!(rebuild_tape(&dr, &h, &mut store_a, "T49-A").is_noop());

        let staging = tempfile::tempdir().unwrap();
        stage_again(&dr, &mut store_a, "T49-A", staging.path());
        let (layout_b, store_b) = write_tape(&dr, "T49-B", UUID_B, false);
        let (manifest, on_tape, tenant) = said_on_tape(&h, &layout_b, &store_b);
        assert_eq!(on_tape, writers);
        for text in [&manifest, &tenant] {
            assert!(text.contains(block), "{text}");
        }
    }

    /// The rule, in its three cases. A version snapshotted before 2.5.0
    /// states none of the facts, though its rows hold a `staged_at` and a
    /// left-out list nobody said was whole; one rebuilt from that tape
    /// records none, not even today's date where it once wrote it; and a copy
    /// written from the rebuilt catalog states none either.
    #[test]
    fn a_fact_no_catalog_recorded_is_on_no_tape_and_in_no_rebuild() {
        let nothing = |said: &Said, what: &str| {
            assert_eq!(said, &Said::default(), "{what}");
        };
        let no_key = |text: &str, what: &str| {
            for key in NEW_KEYS {
                assert!(!text.contains(key), "{what}: {key} in {text}");
            }
        };
        let h = home_leaving_out(&["*.iso", "cache/"]);
        h.conn.execute_batch(AS_2_4_0).unwrap();
        let held = said(&h.conn);
        assert!(
            held.staged_at.is_some() && held.tar_command.is_some() && held.left_out.len() == 3,
            "positive control: the catalog has what the tape must not state"
        );

        // Case 1: the version snapshotted before 2.5.0.
        let (layout_a, mut store_a) = write_tape(&h.conn, "T49-A", UUID_A, false);
        let (manifest, on_tape, tenant) = said_on_tape(&h, &layout_a, &store_a);
        nothing(&on_tape, "case 1, catalog.db");
        no_key(&manifest, "case 1, the operator's MANIFEST");
        no_key(&tenant, "case 1, the tenant's MANIFEST");

        // Case 2: rebuilt from that tape.
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        rebuild_tape(&dr, &h, &mut store_a, "T49-A");
        nothing(&said(&dr), "case 2, the rebuilt catalog");

        // Case 3: a copy written from it, and one from it as 2.4.0 rebuilt
        // it, with the rebuild's own day in `staged_at`.
        let staging = tempfile::tempdir().unwrap();
        stage_again(&dr, &mut store_a, "T49-A", staging.path());
        for (label, uuid, sql) in [
            ("T49-B", UUID_B, ""),
            (
                "T49-C",
                "a4900000-0000-4000-8000-0000000000c3",
                "UPDATE stage_sets SET staged_at = datetime('now')",
            ),
        ] {
            dr.execute_batch(sql).unwrap();
            let (layout, store) = write_tape(&dr, label, uuid, false);
            let (manifest, on_tape, tenant) = said_on_tape(&h, &layout, &store);
            nothing(&on_tape, label);
            no_key(&manifest, label);
            no_key(&tenant, label);
        }
    }

    /// The facts are each their own. A version snapshotted before 2.5.0 and
    /// staged by a tapectl that records its release states that release, and
    /// nothing of the day or of what was left out.
    #[test]
    fn an_older_version_staged_anew_states_the_tapectl_that_staged_it_alone() {
        let h = home_leaving_out(&["*.iso", "cache/"]);
        h.conn
            .execute_batch(
                "UPDATE snapshots SET taken_at = NULL, left_out_recorded = 0;
                 UPDATE stage_sets SET tapectl_version = '9.8.7';",
            )
            .unwrap();
        let (layout, mut store) = write_tape(&h.conn, "T49-A", UUID_A, false);
        let (manifest, on_tape, tenant) = said_on_tape(&h, &layout, &store);
        for text in [&manifest, &tenant] {
            assert!(text.contains("staged_by_tapectl = \"9.8.7\"\n\n"), "{text}");
            assert!(
                !text.contains("snapshot_taken_at") && !text.contains("left_out"),
                "{text}"
            );
        }
        assert_eq!(
            (&on_tape.taken_at, on_tape.left_out_recorded),
            (&None, false)
        );
        assert!(on_tape.left_out.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        rebuild_tape(&dr, &h, &mut store, "T49-A");
        assert_eq!(said(&dr), on_tape);
    }

    /// A catalog rebuilt from a tape that says nothing learns the facts from
    /// a later tape of the same staging, the day 2.4.0's rebuild invented for
    /// `staged_at` giving way to the tape's; and what the catalog has is
    /// never changed by any tape.
    #[test]
    fn a_later_tape_fills_in_what_an_earlier_one_did_not_say_and_overwrites_nothing() {
        let h = home_leaving_out(&["*.iso", "cache/"]);
        h.conn.execute_batch(GIVEN).unwrap();
        let writers = said(&h.conn);
        let (_, mut full) = write_tape(&h.conn, "T49-B", UUID_B, false);
        h.conn.execute_batch(AS_2_4_0).unwrap();
        let (_, mut silent) = write_tape(&h.conn, "T49-A", UUID_A, false);

        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        rebuild_tape(&dr, &h, &mut silent, "T49-A");
        assert_eq!(said(&dr), Said::default());
        dr.execute(
            "UPDATE stage_sets SET staged_at = '2024-04-04 04:04:04'",
            [],
        )
        .unwrap();
        let report = rebuild_tape(&dr, &h, &mut full, "T49-B");
        assert_eq!(
            report.facts_filled,
            [format!("{UNIT} v1"), format!("the staging of {UNIT} v1")]
        );
        assert!(!report.is_noop());
        assert_eq!(said(&dr), writers);

        // Nothing is overwritten, by a tape that says otherwise or by one
        // that says nothing.
        let mine = "UPDATE snapshots SET taken_at = '2020-01-01 00:00:00';
             DELETE FROM snapshot_left_out;
             UPDATE stage_sets SET staged_at = '2020-01-02 00:00:00', tapectl_version = '1.1.1',
                    tar_command = 'mine', decrypt_proof = '[]';";
        dr.execute_batch(mine).unwrap();
        let before = said(&dr);
        for (store, label) in [(&mut full, "T49-B"), (&mut silent, "T49-A")] {
            let report = rebuild_tape(&dr, &h, store, label);
            assert!(report.facts_filled.is_empty(), "{label}: {report:?}");
            assert_eq!(said(&dr), before, "{label}");
        }
    }

    /// A version this catalog snapshotted itself before 2.5.0 is dated by
    /// its own row and keeps the left-out rows it has: a tape adds nothing.
    /// And a rebuilt version that has some left-out rows, not known to be all
    /// of them, keeps those too.
    #[test]
    fn a_tape_adds_nothing_to_the_catalogs_own_snapshot() {
        let h = home_leaving_out(&["*.iso", "cache/"]);
        h.conn.execute_batch(GIVEN).unwrap();
        let (_, mut full) = write_tape(&h.conn, "T49-A", UUID_A, false);
        h.conn.execute_batch(AS_2_4_0).unwrap();
        let before = said(&h.conn);
        let report = rebuild_tape(&h.conn, &h, &mut full, "T49-A");
        assert!(report.facts_filled.is_empty(), "{report:?}");
        assert_eq!(said(&h.conn), before);

        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        rebuild_tape(&dr, &h, &mut full, "T49-A");
        dr.execute_batch(
            "UPDATE snapshots SET taken_at = NULL, left_out_recorded = 0;
             DELETE FROM snapshot_left_out WHERE seq > 0;",
        )
        .unwrap();
        rebuild_tape(&dr, &h, &mut full, "T49-A");
        let after = said(&dr);
        assert_eq!(after.taken_at.as_deref(), Some("2021-02-03 04:05:06"));
        assert_eq!((after.left_out_recorded, after.left_out.len()), (false, 1));
    }

    /// The tape's facts are of the tape's content. A version whose content is
    /// not the tape's, though a stage set of it is (an earlier build merged
    /// the two), is not dated by the tape; the staging, which is the tape's by
    /// its ciphertext, is.
    #[test]
    fn a_version_with_other_content_is_not_dated_by_the_tape() {
        let h = home_leaving_out(&["*.iso", "cache/"]);
        h.conn.execute_batch(GIVEN).unwrap();
        let (_, mut full) = write_tape(&h.conn, "T49-B", UUID_B, false);
        h.conn.execute_batch(AS_2_4_0).unwrap();
        let (_, mut silent) = write_tape(&h.conn, "T49-A", UUID_A, false);
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        rebuild_tape(&dr, &h, &mut silent, "T49-A");
        let changed = dr
            .execute(
                "UPDATE file_versions SET sha256 = zeroblob(32), size_bytes = size_bytes + 1
                  WHERE sha256 IS NOT NULL",
                [],
            )
            .unwrap();
        assert!(changed > 0, "the content must differ");
        let report = rebuild_tape(&dr, &h, &mut full, "T49-B");
        let after = said(&dr);
        assert_eq!(
            (after.taken_at, after.left_out_recorded, after.left_out),
            (None, false, vec![]),
            "{report:?}"
        );
        assert_eq!(after.tapectl_version.as_deref(), Some("9.8.7"));
        assert_eq!(report.facts_filled, [format!("the staging of {UNIT} v1")]);
    }

    /// The MANIFEST is the fallback where `catalog.db` does not say: it gives
    /// the day and the tapectl. It has no paths, so it never makes a
    /// left-out list, and the list stays not recorded.
    #[test]
    fn the_manifest_alone_gives_the_day_and_the_tapectl_and_no_list() {
        let h = home_leaving_out(&["*.iso", "cache/"]);
        h.conn.execute_batch(GIVEN).unwrap();
        let silent_db = "UPDATE snapshots SET taken_at = NULL, left_out_recorded = 0;
             DELETE FROM snapshot_left_out;
             UPDATE stage_sets SET staged_at = NULL, tapectl_version = NULL, tar_command = NULL,
                                   decrypt_proof = NULL;";
        let (_, mut store) = write_tape_editing(&h.conn, "T49-A", UUID_A, silent_db);
        let dir = tempfile::tempdir().unwrap();
        let dr = lost_home(&h, dir.path());
        rebuild_tape(&dr, &h, &mut store, "T49-A");
        assert_eq!(
            said(&dr),
            Said {
                taken_at: Some("2021-02-03 04:05:06".into()),
                tapectl_version: Some("9.8.7".into()),
                ..Said::default()
            }
        );
    }
}

// ── Issue #582: a seal that could not be READ is never taken as no seal ──

/// A `MemStore` whose read of one position fails while `fail` is set, as a
/// drive does on a transient error. Every `Store` method is delegated, the
/// defaulted ones too, so the seal's location is found by the double's own
/// answers (`eod_at_or_before`, `files_on_medium`) as on `MemStore` itself.
struct FlakyRead<'a> {
    inner: &'a mut MemStore,
    at: u32,
    fail: bool,
}

impl tapectl::store::Store for FlakyRead<'_> {
    tapectl::delegate_store!(inner: capacity, execute, early_warning, protection, logical_position, arm_read_check, read_file, reposition_for_resume, reposition_at_most, blank_at_bot, eod_at_or_before, files_on_medium);
    fn read_file_head(
        &mut self,
        position: u32,
        max_bytes: u64,
        sink: &mut dyn std::io::Write,
    ) -> tapectl::error::Result<u64> {
        if self.fail && position == self.at {
            return Err(tapectl::error::TapectlError::Other(
                "injected: Input/output error".to_string(),
            ));
        }
        self.inner.read_file_head(position, max_bytes, sink)
    }
}

/// [`rebuild`] through a [`FlakyRead`] failing the seal's read while `fail`.
fn rebuild_with_seal_read(
    conn: &rusqlite::Connection,
    vol: &mut SealedVolume,
    scratch: &Path,
    fail: bool,
) -> tapectl::error::Result<rebuild::RebuildReport> {
    let secret = vol.operator_secret.clone();
    let key_dir = tempfile::tempdir().unwrap();
    let key = key_file(key_dir.path(), "k.age.key", &secret);
    let identity: tapectl::crypto::identity::AnyIdentity =
        tapectl::crypto::keys::read_secret_key(&key)
            .unwrap()
            .parse()
            .unwrap();
    let at = vol.store.files.len() as u32 - 1;
    let mut flaky = FlakyRead {
        inner: &mut vol.store,
        at,
        fail,
    };
    let site = ContactSite::new(
        cfg(),
        Operation::CatalogRebuild,
        "memstore",
        Medium::NoBackend,
    );
    rebuild::rebuild_from_store(
        conn,
        &mut flaky,
        &[identity],
        Some(&vol.label),
        "recovered",
        Some("lto0"),
        scratch,
        "memstore",
        site,
    )
}

fn event_count(conn: &rusqlite::Connection, action: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM events WHERE action = ?1",
        rusqlite::params![action],
        |r| r.get(0),
    )
    .unwrap()
}

/// Positive control: the same wrapper with the failure off finds the seal,
/// so the tests below fail because of the read, not the fixture.
#[test]
fn a_seal_that_reads_through_the_flaky_store_seals_the_tape() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let report = rebuild_with_seal_read(&conn, &mut vol, scratch.path(), false).unwrap();
    assert_eq!(report.unsealed_reason, None, "{report:?}");
    let (status, condition, _) = volume_state(&conn, LABEL);
    assert_eq!((status.as_str(), condition.as_str()), ("sealed", "ok"));
    assert_eq!(event_count(&conn, "seal_unreadable"), 0);
}

/// #582 (ADR-0012 #277): a rebuild that could not READ the seal records the
/// row so that no command takes it for an unsealed tape that may be written:
/// quarantined, with its writes aborted, and the reason carries the error.
#[test]
fn a_rebuild_that_could_not_read_the_seal_records_the_volume_unreadable_not_unsealed() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let report = rebuild_with_seal_read(&conn, &mut vol, scratch.path(), true).unwrap();
    let why = report.unsealed_reason.as_deref().expect("not sealed");
    assert!(why.contains("injected: Input/output error"), "{why}");
    let (status, condition, sealed_at) = volume_state(&conn, LABEL);
    assert_eq!(status, "initialized");
    assert_eq!(sealed_at, None);
    assert_eq!(
        condition, "quarantined",
        "an unreadable seal must not leave an ordinary, writable `initialized` row"
    );
    let (aborted, total) = write_counts(&conn, LABEL, "aborted");
    assert!(total > 0 && aborted == total, "{aborted} of {total}");
    assert_eq!(event_count(&conn, "seal_unreadable"), 1);
    assert!(!tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
    assert!(!tapectl::policy::coverage::is_write_target(
        &status, &condition
    ));
}

/// A tape with NO seal (it was read, and is absent) is still the aborted
/// write's shape, writable as before: only an unreadable seal is quarantined.
#[test]
fn a_tape_with_no_seal_is_still_not_quarantined() {
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(volume_state(&conn, LABEL).1, "ok");
    assert_eq!(event_count(&conn, "seal_unreadable"), 0);
}

/// `volume write` and `volume resume` refuse that volume, name the unreadable
/// seal, and no flag passes it; the remedies never say to write over it.
#[test]
fn volume_write_and_resume_refuse_a_volume_whose_seal_could_not_be_read() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    rebuild_with_seal_read(&conn, &mut vol, scratch.path(), true).unwrap();

    let home = tempfile::tempdir().unwrap();
    let paths = tapectl::config::TapectlPaths::new(home.path().join("home"));
    let config = tapectl::config::Config::default();
    let write_err = tapectl::volume::write::volume_write(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::WriteRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: true,                 // --force
                allow_missing_escrow: false, // allow_missing_escrow
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: true,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .unwrap_err()
    .to_string();
    let resume_err = tapectl::volume::write::volume_resume(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::ResumeRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: false,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .unwrap_err()
    .to_string();
    for (what, msg) in [("write", &write_err), ("resume", &resume_err)] {
        assert!(msg.contains("could not be READ"), "{what}: {msg}");
        assert!(msg.contains("--force` does not apply"), "{what}: {msg}");
        assert!(msg.contains("Do not overwrite"), "{what}: {msg}");
        assert!(msg.contains("volume verify"), "{what}: {msg}");
        assert!(msg.contains("cartridge erase"), "{what}: {msg}");
        assert!(!msg.contains("nonexistent"), "{what}: {msg}");
        assert!(
            !msg.contains(&format!("Run `tapectl volume write {LABEL}`")),
            "{what}: {msg}"
        );
    }
}

/// The issue's own sequence (ADR-0012 item 302, #582): the seal fails to read,
/// then a rebuild into the same catalog reads it and finishes the record: the
/// tape is `sealed`, its quarantine cleared, its writes `completed` and its
/// positions `written`, it counts as a copy, an event says so, and `volume
/// resume` and `volume write` no longer give the unreadable-seal refusal.
#[test]
fn a_later_clean_read_finishes_the_record_an_unreadable_seal_began() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    rebuild_with_seal_read(&conn, &mut vol, scratch.path(), true).unwrap();
    assert_eq!(volume_state(&conn, LABEL).0, "initialized", "premise");
    let second = rebuild_with_seal_read(&conn, &mut vol, scratch.path(), false).unwrap();
    assert_eq!(second.unsealed_reason, None, "{second:?}");
    assert!(second.seal_promoted, "{second:?}");
    assert_eq!(second.volume_status_mismatch, None, "{second:?}");
    assert_eq!(second.volume_condition_mismatch, None, "{second:?}");
    let (status, condition, sealed_at) = volume_state(&conn, LABEL);
    assert_eq!((status.as_str(), condition.as_str()), ("sealed", "ok"));
    assert!(sealed_at.is_some(), "the seal's own time is recorded");
    let (completed, total) = write_counts(&conn, LABEL, "completed");
    assert!(total > 0 && completed == total, "{completed} of {total}");
    assert!(written_positions(&conn, LABEL) > 0);
    assert_eq!(event_count(&conn, "seal_promoted"), 1);
    assert!(tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 1, "{unit_name}");
    }
    // What the fresh rebuild of the same tape records, row for row.
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh = fresh_db(fresh_dir.path());
    let fresh_scratch = tempfile::tempdir().unwrap();
    rebuild_with_seal_read(&fresh, &mut vol, fresh_scratch.path(), false).unwrap();
    let shape = |c: &rusqlite::Connection| -> (i64, i64, i64, Option<i64>) {
        c.query_row(
            "SELECT v.num_data_files,
                    (SELECT COUNT(*) FROM write_positions wp JOIN writes w ON w.id = wp.write_id
                      WHERE w.volume_id = v.id AND wp.status = 'written'),
                    (SELECT COUNT(*) FROM write_positions wp JOIN writes w ON w.id = wp.write_id
                      WHERE w.volume_id = v.id AND wp.sha256_on_volume IS NOT NULL),
                    v.ended_after
             FROM volumes v WHERE v.label = ?1",
            rusqlite::params![LABEL],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    };
    assert_eq!(shape(&conn), shape(&fresh));

    let home = tempfile::tempdir().unwrap();
    let paths = tapectl::config::TapectlPaths::new(home.path().join("home"));
    let config = tapectl::config::Config::default();
    let resume_err = tapectl::volume::write::volume_resume(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::ResumeRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: false,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .map(|_| ())
    .unwrap_err()
    .to_string();
    let write_err = tapectl::volume::write::volume_write(
        &conn,
        &paths,
        &config,
        tapectl::volume::write::WriteRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: true,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .unwrap_err()
    .to_string();
    for (what, msg) in [("resume", &resume_err), ("write", &write_err)] {
        assert!(!msg.contains("could not be READ"), "{what}: {msg}");
        assert!(!msg.contains("ABORTED before its seal"), "{what}: {msg}");
    }
}

/// Negative control: a found `initialized` row with NO `seal_unreadable`
/// event (an operator's, or a lost write's) is not promoted by a clean read:
/// the rule that a rebuild never changes a status it finds stands (#158, #360).
#[test]
fn a_found_initialized_row_without_the_unreadable_mark_is_not_promoted() {
    let mut vol = build_sealed_volume(true);
    let seal = vol.store.files.last().cloned().expect("a written tape");
    let sync = vol.store.syncs.last().cloned().expect("a sync per file");
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    assert_eq!(event_count(&conn, "seal_unreadable"), 0, "premise");
    // The seal is back (read cleanly) on the second run.
    vol.store.files.push(seal);
    vol.store.syncs.push(sync);
    let second = rebuild_with_seal_read(&conn, &mut vol, scratch.path(), false).unwrap();
    assert_eq!(second.unsealed_reason, None, "{second:?}");
    assert!(!second.seal_promoted);
    assert_eq!(
        second.volume_status_mismatch.as_deref(),
        Some("initialized")
    );
    assert_eq!(volume_state(&conn, LABEL).0, "initialized");
    assert_eq!(event_count(&conn, "seal_promoted"), 0);
    assert!(!tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
}

/// Negative control: a row that qualified and was then changed (here
/// `volume retire`) is not promoted, and keeps what the operator did.
#[test]
fn an_unreadable_seal_row_changed_since_is_not_promoted() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    rebuild_with_seal_read(&conn, &mut vol, scratch.path(), true).unwrap();
    tapectl::cli::volume::volume_retire(
        &conn,
        &tapectl::config::Config::default(),
        LABEL,
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap();
    let before = volume_state(&conn, LABEL);
    assert_ne!(before.0, "sealed", "premise: the retire changed the row");
    let second = rebuild_with_seal_read(&conn, &mut vol, scratch.path(), false).unwrap();
    assert!(!second.seal_promoted, "{second:?}");
    assert_eq!(volume_state(&conn, LABEL), before);
    assert_eq!(event_count(&conn, "seal_promoted"), 0);
    let (aborted, total) = write_counts(&conn, LABEL, "aborted");
    assert!(total > 0 && aborted == total);
}

/// A full `volume verify` of `vol` through its MemStore (the real verify
/// path, one contact).
fn full_verify(
    conn: &rusqlite::Connection,
    vol: &mut SealedVolume,
) -> tapectl::volume::verify::VerifyReport {
    let site = ContactSite::new(
        cfg(),
        Operation::VolumeVerify,
        "memstore",
        Medium::NoBackend,
    );
    tapectl::volume::verify::volume_verify_with_store(
        conn,
        &mut vol.store,
        LABEL,
        volume_id_of(conn, LABEL),
        512 * 1024,
        tapectl::store::Tier::Integrity,
        site,
    )
    .unwrap()
}

/// The refusals of `volume write` (with `--force`) and `volume resume` on LABEL.
fn write_and_resume_errors(conn: &rusqlite::Connection) -> [(&'static str, String); 2] {
    let home = tempfile::tempdir().unwrap();
    let paths = tapectl::config::TapectlPaths::new(home.path().join("home"));
    let config = tapectl::config::Config::default();
    let write = tapectl::volume::write::volume_write(
        conn,
        &paths,
        &config,
        tapectl::volume::write::WriteRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: true,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: true,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .unwrap_err()
    .to_string();
    let resume = tapectl::volume::write::volume_resume(
        conn,
        &paths,
        &config,
        tapectl::volume::write::ResumeRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: false,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .map(|_| ())
    .unwrap_err()
    .to_string();
    [("write", write), ("resume", resume)]
}

/// Item 302 round 3 (#582): a clean full verify between the two rebuilds does
/// not clear the unreadable-seal quarantine, `volume write` and `volume
/// resume` still refuse with the unreadable-seal refusal, and the later clean
/// rebuild still finishes the record.
#[test]
fn a_clean_full_verify_keeps_the_unreadable_seal_quarantine_and_the_rebuild_still_promotes() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    rebuild_with_seal_read(&conn, &mut vol, scratch.path(), true).unwrap();
    let report = full_verify(&conn, &mut vol);
    assert_eq!(
        report.failed, 0,
        "premise: a clean verify: {:?}",
        report.mismatches
    );
    assert!(report.cleared.is_none(), "the quarantine is not cleared");
    assert_eq!(volume_state(&conn, LABEL).1, "quarantined");
    for (what, msg) in write_and_resume_errors(&conn) {
        assert!(msg.contains("could not be READ"), "{what}: {msg}");
    }
    let second = rebuild_with_seal_read(&conn, &mut vol, scratch.path(), false).unwrap();
    assert!(second.seal_promoted, "{second:?}");
    let (status, condition, _) = volume_state(&conn, LABEL);
    assert_eq!((status.as_str(), condition.as_str()), ("sealed", "ok"));
    assert!(tapectl::policy::coverage::counts_as_copy(&conn, LABEL).unwrap());
}

/// With the quarantine cleared by hand, the events still refuse `volume
/// write` and `volume resume`: the check is on the mark, not the condition.
#[test]
fn an_unreadable_seal_row_is_refused_by_its_events_whatever_its_condition() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    rebuild_with_seal_read(&conn, &mut vol, scratch.path(), true).unwrap();
    conn.execute(
        "UPDATE volumes SET observed_condition = 'ok' WHERE label = ?1",
        rusqlite::params![LABEL],
    )
    .unwrap();
    for (what, msg) in write_and_resume_errors(&conn) {
        assert!(msg.contains("could not be READ"), "{what}: {msg}");
        assert!(!msg.contains("nonexistent"), "{what}: {msg}");
    }
}

/// `volume resume` on an unsealed aborted write says what is true: a new
/// `volume write` starts over the same tape, so it is named as a choice to make
/// only when the tape holds nothing to keep, and the true remedies for a tape
/// whose seal did not read are named (#582).
#[test]
fn volume_resume_of_an_aborted_write_does_not_just_say_run_volume_write() {
    let mut vol = build_sealed_volume(true);
    drop_seal_marker(&mut vol);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).unwrap();
    let home = tempfile::tempdir().unwrap();
    let paths = tapectl::config::TapectlPaths::new(home.path().join("home"));
    let msg = tapectl::volume::write::volume_resume(
        &conn,
        &paths,
        &tapectl::config::Config::default(),
        tapectl::volume::write::ResumeRequest::new(
            LABEL,
            tapectl::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: false,
            },
        ),
        tapectl::volume::write::WriteDrive::device("/nonexistent/tapectl-582-nst", 512 * 1024),
    )
    .unwrap_err()
    .to_string();
    assert!(
        msg.contains("ABORTED before its seal was recorded"),
        "{msg}"
    );
    assert!(
        !msg.contains(&format!(
            "Run `tapectl volume write {LABEL}` to start a new one"
        )),
        "{msg}"
    );
    assert!(msg.contains("never taken as absent"), "{msg}");
    assert!(msg.contains("volume verify"), "{msg}");
    assert!(msg.contains("cartridge erase"), "{msg}");
}

// ── DI-2 (#613; `volume-format-v3.md` §1.2 rule 2): a damaged File 0 ──

/// File 0 of `vol` with `from` replaced by `to`, asserting `from` is there.
fn damage_file0(vol: &mut SealedVolume, from: &str, to: &str) {
    let file0 = String::from_utf8(vol.store.files[0].clone()).unwrap();
    assert!(file0.contains(from), "premise: File 0 states {from:?}");
    vol.store.files[0] = file0.replacen(from, to, 1).into_bytes();
}

/// A File 0 whose `layout_version` does not read (a damaged File 0: rule 2's
/// absent `layout_version`) is warned about, not refused. Its label, uuid,
/// `[layout]` and `[media]` all read, so the rebuild has what it needs from
/// File 0 and rebuilds the volume. Before DI-2 the claims parser's error
/// stopped it.
#[test]
fn a_file_0_whose_layout_version_does_not_read_is_rebuilt() {
    let mut vol = build_sealed_volume(true);
    damage_file0(
        &mut vol,
        "\nlayout_version = 3\n",
        "\nlayout_version = \"3\"\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let report = rebuild(&conn, &mut vol, &secret, scratch.path())
        .unwrap_or_else(|e| panic!("a damaged File 0 stopped the rebuild: {e}"));
    assert_eq!(report.label, LABEL);
    assert!(report.volume_inserted, "{report:?}");
}

/// The controls. Rule 1 still refuses what a damaged File 0 states and this
/// tapectl does not know, by name, recording nothing. And a File 0 so
/// damaged that its label, uuid and `[media]` do not read stops the rebuild
/// as an unreadable File 0 does (item 258(d): rebuild takes the volume's row
/// from File 0), recording nothing.
#[test]
fn a_damaged_file_0_that_states_an_unknown_feature_or_names_nothing_records_nothing() {
    for (to, says) in [
        (
            "\nlayout_version = \"3\"\nrequires = [\"unknown-feature\"]\n",
            "\"unknown-feature\"",
        ),
        ("\n!! damaged !!\n", "TOML parse failed"),
    ] {
        let mut vol = build_sealed_volume(true);
        damage_file0(
            &mut vol,
            "\nlayout_version = 3\nrequires = [\"mlkem768x25519\"]\n",
            to,
        );
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        let scratch = tempfile::tempdir().unwrap();
        let secret = vol.operator_secret.clone();
        let err = rebuild(&conn, &mut vol, &secret, scratch.path())
            .expect_err("refused")
            .to_string();
        assert!(err.contains(says), "{to:?}: {err}");
        for (table, n) in row_counts(&conn) {
            assert_eq!(
                n, 0,
                "{to:?}: nothing was written, but {table} has {n} row(s)"
            );
        }
    }
}

/// The label is the tape's word: one no volume may have is refused in the
/// words every other command uses, before the schema's own floor, and
/// nothing is recorded.
#[test]
fn a_tape_whose_label_is_no_label_is_refused_in_the_validators_words() {
    let mut vol = build_sealed_volume(true);
    damage_file0(
        &mut vol,
        &format!("label = \"{LABEL}\""),
        "label = \"REB/ILD01\"",
    );
    vol.label = "REB/ILD01".into();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    let err = rebuild(&conn, &mut vol, &secret, scratch.path())
        .expect_err("refused")
        .to_string();
    assert!(err.contains("invalid volume label \"REB/ILD01\""), "{err}");
    assert!(!err.contains("database error"), "{err}");
    for (table, n) in row_counts(&conn) {
        assert_eq!(n, 0, "nothing was written, but {table} has {n} row(s)");
    }
}

// ── r33 (the CTO's ruling of 2026-12-22): a version the catalog already
// holds is the tape's only when its content is ───────────────────────────

/// Tape A, and tape B of the same units at v7 whose `catalog.db` `sql_b`
/// edited: another catalog's v7 of them. `sql_a` edits tape A's.
fn two_tapes_edited(sql_a: Option<&str>, sql_b: &str) -> (SealedVolume, SealedVolume) {
    let keys = FixtureKeys::fresh();
    let tape = |label, uuid, serial, sql: Option<&str>| {
        CATALOG_DB_EDIT.with(|e| *e.borrow_mut() = sql.map(str::to_string));
        build_tape(TapeSpec {
            catalog_db: CatalogDb::New,
            mam_serial: serial,
            cartridge_identity_source: Some("mam"),
            label,
            volume_uuid: uuid,
            keys: &keys,
            slices_per_unit: 2,
        })
    };
    let a = tape(LABEL, VOL_UUID, "SERIAL-A", sql_a);
    let b = tape(LABEL_B, VOL_UUID_B, "SERIAL-B", Some(sql_b));
    (a, b)
}

/// `photos/2019`'s `file0.bin` one byte longer: other content.
const ONE_FILE_LONGER: &str = "UPDATE file_versions SET size_bytes = size_bytes + 1
     WHERE path_id IN (SELECT id FROM paths WHERE path = 'photos/2019/file0.bin')";

fn conflict_events(conn: &rusqlite::Connection, action: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM events WHERE action = ?1",
        [action],
        |r| r.get(0),
    )
    .unwrap()
}

fn writes_on(conn: &rusqlite::Connection, label: &str, unit_name: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM writes w JOIN volumes v ON v.id = w.volume_id
           JOIN snapshots s ON s.id = w.snapshot_id JOIN units u ON u.id = s.unit_id
          WHERE v.label = ?1 AND u.name = ?2",
        [label, unit_name],
        |r| r.get(0),
    )
    .unwrap()
}

/// The tape rebuilt second holds other content under `photos/2019` v7 than
/// the catalog's v7: nothing of it is recorded, no copy is counted, the
/// rest of the tape rebuilds, and it is marked once, however often the tape
/// is rebuilt. Both orders: the tape rebuilt first owns the number.
fn other_content_under_one_version(b_first: bool) {
    let (mut a, mut b) = two_tapes_edited(None, ONE_FILE_LONGER);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    let (first, second) = if b_first {
        (&mut b, &mut a)
    } else {
        (&mut a, &mut b)
    };
    let (first_label, second_label) = (first.label.clone(), second.label.clone());
    rebuild(&conn, first, &secret, scratch.path()).expect("the first tape");
    let files_before = row_counts(&conn);

    let report = rebuild(&conn, second, &secret, scratch.path()).expect("the second tape");
    assert_eq!(report.version_conflicts.len(), 1, "{report:?}");
    let c = &report.version_conflicts[0];
    assert_eq!(
        (
            c.volume.as_str(),
            c.unit.as_str(),
            c.version,
            c.verdict.as_str()
        ),
        (second_label.as_str(), "photos/2019", 7, "differ"),
        "{c:?}"
    );
    assert!(c.details.contains("photos/2019/file0.bin"), "{c:?}");
    assert!(
        c.details.contains(&first_label),
        "names the other side: {c:?}"
    );
    assert!(
        c.fact().contains("no other copy of that content is known"),
        "{}",
        c.fact()
    );
    // Nothing of it under the catalog's version: no stage set, write or rows.
    assert_eq!(stage_sets_of_v7(&conn, "photos/2019"), 1);
    assert_eq!(writes_on(&conn, &second_label, "photos/2019"), 0);
    assert_eq!(copies(&conn, "photos/2019"), 1, "not counted as a copy");
    let count = |t: &str, rows: &[(String, i64)]| rows.iter().find(|r| r.0 == t).unwrap().1;
    let files_after = row_counts(&conn);
    assert_eq!(
        (
            count("paths", &files_after),
            count("file_versions", &files_after)
        ),
        (
            count("paths", &files_before),
            count("file_versions", &files_before)
        ),
        "no file row was merged"
    );
    // The rest of the tape rebuilt.
    for (unit_name, _, _) in &UNITS[1..] {
        assert_eq!(copies(&conn, unit_name), 2, "{unit_name}");
    }
    // The mark, read by the one reader.
    let pending = rebuild::version_conflicts_pending(&conn, None).unwrap();
    assert_eq!(pending, report.version_conflicts);

    // A second rebuild of that tape says it again and does not double it.
    let again = rebuild(&conn, second, &secret, scratch.path()).unwrap();
    assert_eq!(again.version_conflicts, report.version_conflicts);
    assert!(again.is_noop(), "{again:?}");
    assert_eq!(conflict_events(&conn, rebuild::VERSION_CONFLICT_EVENT), 1);
    assert_eq!(
        rebuild::version_conflicts_pending(&conn, None)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(copies(&conn, "photos/2019"), 1);
}

#[test]
fn other_content_under_the_catalogs_version_is_marked_not_recorded_a_then_b() {
    other_content_under_one_version(false);
}

#[test]
fn other_content_under_the_catalogs_version_is_marked_not_recorded_b_then_a() {
    other_content_under_one_version(true);
}

/// What is never evidence, and the two exemptions: an mtime alone with
/// equal hashes; a missing hash with every mtime agreeing (#364's rule); the
/// unit's own dotfile at another size and hash (#562). Each tape B is the
/// same content, recorded beside tape A's and counted.
#[test]
fn an_mtime_a_missing_hash_and_the_dotfile_are_no_evidence_of_other_content() {
    let dotfile = |size: i64, hash: &str| {
        format!(
            "INSERT INTO paths (unit_id, path) SELECT id, '.tapectl-unit.toml' FROM units;
             INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes, sha256)
               SELECT s.id, p.id, 1, {size}, {hash} FROM snapshots s
                 JOIN paths p ON p.unit_id = s.unit_id AND p.path = '.tapectl-unit.toml';
             UPDATE snapshots SET total_size = total_size + {size}, file_count = file_count + 1"
        )
    };
    let (dot_a, dot_b) = (dotfile(300, "zeroblob(32)"), dotfile(317, "randomblob(32)"));
    for (what, sql_a, sql_b) in [
        ("mtime alone", None, "UPDATE file_versions SET mtime_ns = 5"),
        (
            "no hash on the tape",
            None,
            "UPDATE file_versions SET sha256 = NULL",
        ),
        ("the dotfile", Some(dot_a.as_str()), dot_b.as_str()),
    ] {
        let (mut a, mut b) = two_tapes_edited(sql_a, sql_b);
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        let scratch = tempfile::tempdir().unwrap();
        let secret = a.operator_secret.clone();
        rebuild(&conn, &mut a, &secret, scratch.path()).expect("tape A");
        let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B");
        assert!(report.version_conflicts.is_empty(), "{what}: {report:?}");
        assert_eq!(report.stage_sets, UNITS.len(), "{what}: {report:?}");
        for (unit_name, _, _) in UNITS {
            assert_eq!(copies(&conn, unit_name), 2, "{what}: {unit_name}");
        }
        assert_eq!(
            conflict_events(&conn, rebuild::VERSION_CONFLICT_EVENT),
            0,
            "{what}"
        );
    }
}

/// `photos/2019` as a unit with no entry at all, on a tape's `catalog.db`:
/// no file row, no path, no file table row; `counts` is what its snapshot
/// row states.
fn no_entry_at_all(counts: &str) -> String {
    const OF_THE_UNIT: &str = "(SELECT s.id FROM snapshots s JOIN units u ON u.id = s.unit_id
          WHERE u.name = 'photos/2019')";
    format!(
        "DELETE FROM stage_files WHERE stage_set_id IN
           (SELECT id FROM stage_sets WHERE snapshot_id IN {OF_THE_UNIT});
         DELETE FROM file_versions WHERE snapshot_id IN {OF_THE_UNIT};
         DELETE FROM paths WHERE unit_id IN (SELECT id FROM units WHERE name = 'photos/2019');
         UPDATE snapshots SET {counts} WHERE id IN {OF_THE_UNIT}"
    )
}

/// Review of r33, F1: an EMPTY version (a unit with no entry at all:
/// `file_count` 0 and no file row) staged twice, once per tape. Its second
/// tape lists no file because there is none: both snapshot rows say so, so
/// it is the same content, recorded and counted. The control: with a count
/// that is not 0 on either side, a tape that lists no file cannot be told.
#[test]
fn an_empty_version_staged_twice_is_the_same_on_its_second_tape() {
    let empty = no_entry_at_all("file_count = 0, total_size = 0");
    let (mut a, mut b) = two_tapes_edited(Some(&empty), &empty);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    rebuild(&conn, &mut a, &secret, scratch.path()).expect("tape A");
    let rows: (i64, Option<i64>) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM file_versions WHERE snapshot_id = s.id), s.file_count
               FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE u.name = 'photos/2019'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, (0, Some(0)), "the catalog's version is empty");
    let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B");
    assert!(report.version_conflicts.is_empty(), "{report:?}");
    assert_eq!(report.stage_sets, UNITS.len(), "{report:?}");
    for (unit_name, _, _) in UNITS {
        assert_eq!(copies(&conn, unit_name), 2, "{unit_name}");
    }
    assert_eq!(conflict_events(&conn, rebuild::VERSION_CONFLICT_EVENT), 0);
    assert!(rebuild(&conn, &mut b, &secret, scratch.path())
        .unwrap()
        .is_noop());

    // The control: no list, and counts that say there are files.
    for (what, on_a, on_b) in [
        ("neither says 0", "file_count = 2", "file_count = 2"),
        (
            "the catalog's is not stated",
            "file_count = NULL",
            "file_count = 0",
        ),
        (
            "the tape's is not stated",
            "file_count = 0",
            "file_count = NULL",
        ),
    ] {
        let (mut a, mut b) = two_tapes_edited(Some(&no_entry_at_all(on_a)), &no_entry_at_all(on_b));
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        let secret = a.operator_secret.clone();
        rebuild(&conn, &mut a, &secret, scratch.path()).expect("tape A");
        let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B");
        let said: Vec<(&str, &str)> = report
            .version_conflicts
            .iter()
            .map(|c| (c.unit.as_str(), c.verdict.as_str()))
            .collect();
        assert_eq!(said, [("photos/2019", "unknown")], "{what}: {report:?}");
        assert_eq!(copies(&conn, "photos/2019"), 1, "{what}");
    }
}

/// Review of r33, S2: a path only the catalog's version lists is a
/// difference too. The catalog's `photos/2019` v7 is the tape's list plus
/// one empty directory, which no count states (`file_count` counts what is
/// not a directory): other content, not a copy. Either tape first.
#[test]
fn a_path_only_the_catalogs_version_lists_is_other_content() {
    const ONE_MORE_DIRECTORY: &str =
        "INSERT INTO paths (unit_id, path) SELECT id, 'photos/2019/empty' FROM units
          WHERE name = 'photos/2019';
         INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes, mtime_ns)
           SELECT s.id, p.id, 0, 0, 1 FROM snapshots s
             JOIN paths p ON p.unit_id = s.unit_id AND p.path = 'photos/2019/empty'";
    const AS_BUILT: &str = "UPDATE snapshots SET file_count = file_count";
    for with_it_first in [true, false] {
        let (mut a, mut b) = if with_it_first {
            two_tapes_edited(Some(ONE_MORE_DIRECTORY), AS_BUILT)
        } else {
            two_tapes_edited(None, ONE_MORE_DIRECTORY)
        };
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh_db(dir.path());
        let scratch = tempfile::tempdir().unwrap();
        let secret = a.operator_secret.clone();
        rebuild(&conn, &mut a, &secret, scratch.path()).expect("tape A");
        let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B");
        let said: Vec<(&str, &str)> = report
            .version_conflicts
            .iter()
            .map(|c| (c.unit.as_str(), c.verdict.as_str()))
            .collect();
        assert_eq!(
            said,
            [("photos/2019", "differ")],
            "with it first: {with_it_first}: {report:?}"
        );
        let details = &report.version_conflicts[0].details;
        if with_it_first {
            assert!(
                details.contains("1 path of the catalog's version is not on this tape"),
                "{details}"
            );
        } else {
            assert!(details.contains("photos/2019/empty"), "{details}");
        }
        assert_eq!(copies(&conn, "photos/2019"), 1, "{with_it_first}");
        assert_eq!(writes_on(&conn, LABEL_B, "photos/2019"), 0);
        assert_eq!(copies(&conn, "photos/2020"), 2, "the rest of the tape");
    }
}

/// A missing hash AND a moved mtime cannot be told: handled as other
/// content, under its own word, and judged again at the next rebuild of the
/// tape. Once the catalog's version has its hashes (it was staged), the same
/// tape is the same content: recorded, counted, and the mark answered.
#[test]
fn a_version_that_cannot_be_told_is_judged_again_at_every_rebuild_of_the_tape() {
    let (mut a, mut b) = two_tapes_of_one_version();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    rebuild(&conn, &mut a, &secret, scratch.path()).expect("tape A");
    // The catalog's photos/2019 v7 as a version never staged: no hash, and
    // an mtime the tape's rows do not carry.
    let of_the_unit = "path_id IN (SELECT id FROM paths WHERE path LIKE 'photos/2019/%')";
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE kept AS SELECT snapshot_id, path_id, sha256 FROM file_versions
          WHERE {of_the_unit};
         UPDATE file_versions SET sha256 = NULL, mtime_ns = 9 WHERE {of_the_unit}"
    ))
    .unwrap();

    let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B");
    assert_eq!(report.version_conflicts.len(), 1, "{report:?}");
    let c = &report.version_conflicts[0];
    assert_eq!(
        (c.unit.as_str(), c.verdict.as_str()),
        ("photos/2019", "unknown")
    );
    assert!(c.fact().contains("cannot be told"), "{}", c.fact());
    assert_eq!(copies(&conn, "photos/2019"), 1, "handled as other content");
    assert_eq!(writes_on(&conn, LABEL_B, "photos/2019"), 0);
    // Judged again, the same answer: said again, one mark.
    let again = rebuild(&conn, &mut b, &secret, scratch.path()).unwrap();
    assert_eq!(again.version_conflicts, report.version_conflicts);
    assert_eq!(conflict_events(&conn, rebuild::VERSION_CONFLICT_EVENT), 1);

    // The catalog's version is staged: its hashes are there.
    conn.execute_batch(
        "UPDATE file_versions SET sha256 = (SELECT k.sha256 FROM kept k
            WHERE k.snapshot_id = file_versions.snapshot_id
              AND k.path_id = file_versions.path_id)
          WHERE EXISTS (SELECT 1 FROM kept k WHERE k.snapshot_id = file_versions.snapshot_id
                          AND k.path_id = file_versions.path_id)",
    )
    .unwrap();
    let settled = rebuild(&conn, &mut b, &secret, scratch.path()).unwrap();
    assert!(settled.version_conflicts.is_empty(), "{settled:?}");
    assert_eq!(settled.version_conflicts_settled, vec!["photos/2019 v7"]);
    assert_eq!(copies(&conn, "photos/2019"), 2, "recorded and counted");
    assert!(rebuild::version_conflicts_pending(&conn, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        conflict_events(&conn, rebuild::VERSION_CONFLICT_SETTLED_EVENT),
        1
    );
    // And nothing more at the next run.
    assert!(rebuild(&conn, &mut b, &secret, scratch.path())
        .unwrap()
        .is_noop());
    assert_eq!(
        conflict_events(&conn, rebuild::VERSION_CONFLICT_SETTLED_EVENT),
        1
    );
}

/// A catalog an earlier build already merged (ruling 7): the tape's staging
/// is attached under the catalog's version and the lists differ. Reported and
/// marked `merged`; nothing is detached, and the count stands.
#[test]
fn a_catalog_an_earlier_build_merged_is_reported_and_left_as_it_is() {
    let (mut a, mut b) = two_tapes_of_one_version();
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = a.operator_secret.clone();
    rebuild(&conn, &mut a, &secret, scratch.path()).expect("tape A");
    rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B");
    // As the earlier build left it: both stagings under v7, and the list
    // the other tape's, which won each path.
    conn.execute_batch(ONE_FILE_LONGER).unwrap();
    // A path of the tape's list the catalog's version has not: `merged` says
    // the catalog's version is left as it is, so the rebuild does not add it.
    conn.execute(
        "DELETE FROM file_versions WHERE path_id IN
           (SELECT id FROM paths WHERE path = 'photos/2019/file1.bin')",
        [],
    )
    .unwrap();
    let before = row_counts(&conn);

    let report = rebuild(&conn, &mut b, &secret, scratch.path()).expect("tape B again");
    assert_eq!(report.version_conflicts.len(), 1, "{report:?}");
    let c = &report.version_conflicts[0];
    assert_eq!(
        (c.unit.as_str(), c.verdict.as_str()),
        ("photos/2019", "merged")
    );
    assert!(c.fact().contains("is counted as a copy"), "{}", c.fact());
    assert!(c.way_on().contains("the count stands"), "{}", c.way_on());
    // Review of r33, S3: and how the warning ends.
    assert!(
        c.way_on().contains(&format!(
            "this warning ends only when the volume is given up (`tapectl volume retire {}`",
            c.volume
        )),
        "{}",
        c.way_on()
    );
    assert_eq!(before, row_counts(&conn), "no repair");
    assert_eq!(copies(&conn, "photos/2019"), 2, "the count stands");
    assert_eq!(stage_sets_of_v7(&conn, "photos/2019"), 2);
    assert_eq!(
        rebuild::version_conflicts_pending(&conn, None)
            .unwrap()
            .len(),
        1
    );
}

/// What `db fsck --repair` says after it deleted a volume's records: a
/// rebuild from the tape puts them back, into the same volume row.
#[test]
fn what_a_repair_deletes_a_rebuild_puts_back() {
    let mut vol = build_sealed_volume(true);
    let dir = tempfile::tempdir().unwrap();
    let conn = fresh_db(dir.path());
    let scratch = tempfile::tempdir().unwrap();
    let secret = vol.operator_secret.clone();
    rebuild(&conn, &mut vol, &secret, scratch.path()).expect("first rebuild");
    let whole = row_counts(&conn);
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         DELETE FROM stage_sets WHERE id = (SELECT MIN(id) FROM stage_sets);
         PRAGMA foreign_keys = ON;",
    )
    .unwrap();

    let report = db::maintenance::db_fsck_repair(&conn, false, &mut |_, _| Ok(())).unwrap();
    assert!(report.repaired > 0);
    assert!(
        report.notes.iter().any(|n| n.starts_with(&format!(
            "volume {} lost records: `tapectl catalog rebuild --from-volume",
            vol.label
        ))),
        "{:?}",
        report.notes
    );
    assert_ne!(row_counts(&conn), whole, "the repair deleted something");

    rebuild(&conn, &mut vol, &secret, scratch.path()).expect("the rebuild it names");
    assert_eq!(row_counts(&conn), whole);
    let report = db::maintenance::db_fsck(&conn).unwrap();
    assert!(report.issues.is_empty(), "{:?}", report.issues);
}
