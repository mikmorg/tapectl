//! mhvtl-gated end-to-end tests for the full write→verify→restore pipeline.
//!
//! All tests are `#[ignore]` and additionally skip at runtime unless both:
//!   - `TAPECTL_MHVTL=1` is set
//!   - `/dev/nst0` exists
//!
//! Run locally with:
//!   TAPECTL_MHVTL=1 cargo test --test mhvtl_e2e -- --ignored --nocapture
//!
//! Only one test at a time may hold the tape device; `cargo test` parallelizes
//! tests by default, so every test in this file acquires `TAPE_LOCK` before
//! touching the drive. This serializes them automatically without requiring
//! `--test-threads=1` at the command line.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use tapectl::config::{Config, LtoBackendConfig, StagingConfig, TapectlPaths};
use tapectl::store::{Evidence, MismatchKind, Store, TapeStore, Tier};
use tapectl::volume::format::{self, ParsedIndexEntry};
use tapectl::volume::layout::{
    generate_file0, generate_front_index, generate_recovery_guide, generate_seal_marker,
    File0Params, FrontIndexFile,
};
use tapectl::volume::layout_model::{CapacityBudget, ContentSource, Layout, LayoutEntry, ZoneKind};
use tapectl::{db, staging, tenant, unit, volume};

/// Default tape device. Overridable via `TAPECTL_GATE_TAPE`, the same
/// variable `scripts/mhvtl-verify-gate.sh` uses, so a machine with a
/// different layout configures both harnesses once (issue #111).
///
/// There is no default: `/dev/nst0`, the old one, is now the real HP LTO-6
/// (2026-09-23), so an unset variable must refuse, not guess.
fn tape_dev() -> String {
    std::env::var("TAPECTL_GATE_TAPE")
        .expect("TAPECTL_GATE_TAPE must name the mhvtl drive (e.g. /dev/nst1); there is no default")
}

const BLOCK_SIZE: usize = 512 * 1024;

/// Everything `scripts/mhvtl-device.sh` resolves: the drive's sg node, the
/// changer, the DTE index and the loaded cartridge.
#[derive(Debug, Default)]
struct MhvtlDevices {
    drive_sg: String,
    loaded_tag: String,
    /// The changer's sg node, the drive's data transfer element and the
    /// cartridge generation suffix it reads (`L8`): what a test that puts a
    /// second cartridge in the drive needs.
    chg_sg: String,
    dte: String,
    gen: String,
}

/// Resolve devices by SHELLING OUT to `scripts/mhvtl-device.sh` (issue #111).
///
/// This file used to hardcode `/dev/sg1` as the drive's sg node. SCSI
/// enumeration shuffles across module reloads, so that is not a stable name
/// for anything — it meant the gated suite could silently exercise the wrong
/// device, or fail for a reason that looks like a tapectl defect. The script
/// is the single implementation of that chain and the verify gate calls the
/// same one; duplicating its device.conf/DTE/generation logic in Rust would
/// make a third copy of the thing this issue exists to remove.
fn discover_devices(ensure_media: bool) -> Option<MhvtlDevices> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/mhvtl-device.sh");
    let mut cmd = Command::new(script);
    cmd.arg("--tape").arg(tape_dev());
    if ensure_media {
        cmd.arg("--ensure-media");
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        eprintln!(
            "mhvtl-device.sh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut d = MhvtlDevices::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('\'').to_string();
        match k {
            "DRIVE_SG" => d.drive_sg = v,
            "LOADED_TAG" => d.loaded_tag = v,
            "CHG_SG" => d.chg_sg = v,
            "DTE" => d.dte = v,
            "GEN" => d.gen = v,
            _ => {}
        }
    }
    if d.drive_sg.is_empty() {
        return None;
    }
    Some(d)
}

fn mhvtl_enabled() -> bool {
    let on = std::env::var("TAPECTL_MHVTL").is_ok() && Path::new(&tape_dev()).exists();
    // #471: the gate sets TAPECTL_GATE_REQUIRE_MEDIA, so a test that would skip
    // there fails instead. A skip returns early and reports `ok`, which the
    // gate could not tell from a pass.
    if !on && std::env::var("TAPECTL_GATE_REQUIRE_MEDIA").is_ok() {
        panic!(
            "TAPECTL_GATE_REQUIRE_MEDIA is set but this test would skip: \
             TAPECTL_MHVTL is unset or {} does not exist",
            tape_dev()
        );
    }
    on
}

/// Global lock so parallel tests don't race on the single tape device. Poison
/// is fine — a prior test panic shouldn't wedge the whole suite, so we clear
/// it rather than propagating.
fn tape_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Ensure a GENERATION-MATCHED cartridge is loaded (issue #111).
///
/// This used to issue a bare `mtx load 1` — whatever is in slot 1, which on a
/// mixed library can be the wrong generation. An L8 tape in a TD6 drive fails
/// in a way that reads like a tapectl bug, so the gate script had already
/// learned to unload a mismatched tape and pick a matching slot; that logic
/// now lives in `scripts/mhvtl-device.sh` and this calls it.
fn mhvtl_load() {
    // Discovery failure is FATAL, not a warning (issue #192). The config
    // builder below falls back to a literal `/dev/sg1` when discovery fails,
    // and on this VM device numbering is not stable across boots
    // (`CLAUDE.md`): that node can be a non-tape device, or the REAL LTO-6.
    // Either way the gate stops testing what it claims to test -- at best the
    // medium serial reads as `None` and every `volume init` refuses for want
    // of `--cartridge` (ADR-0012), at worst the run binds these volumes to the
    // real cartridge's serial. Both are far more confusing downstream than
    // stopping here, which is what this function's caller-facing comment has
    // always promised it did.
    let Some(d) = discover_devices(true) else {
        panic!(
            "mhvtl device discovery failed. The gate will not fall back to a \
             hardcoded device node: `ls -l /dev/tape/by-id/` and check that \
             scsi-XYZZY_A*-nst (mhvtl) is present. scsi-HUJ808A5L4-nst is the \
             REAL LTO-6 and must never be a target here."
        );
    };
    assert!(
        !d.loaded_tag.is_empty(),
        "no generation-matched cartridge could be loaded into the mhvtl drive; \
         the gate cannot run without one"
    );
    // Long-erase the scratch cartridge in the drive — the test equivalent of
    // the production reuse procedure (#27: retire, erase in the drive,
    // `cartridge mark-erased`; never a degausser, #417). The
    // gated suite reuses ONE cartridge across many writes, so from the second
    // run onward it carries a SEALED volume, and contact discipline correctly
    // refuses to overwrite it (ADR-0003 — `--force` cannot and must not defeat
    // that). Erasing here means the fixtures exercise the DEFAULT no-force
    // path, which is the one production uses. Instant on mhvtl (~20ms).
    let _ = Command::new("mt")
        .args(["-f", &tape_dev(), "rewind"])
        .status();
    let _ = Command::new("mt")
        .args(["-f", &tape_dev(), "erase"])
        .status();
}

/// sha256 hex digest. `src/store.rs` and `src/volume/write.rs` each have a
/// private helper of the same name (not reachable from an integration test);
/// this one backs the hand-corrupted-volume builder (T9 leg 4).
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

struct Harness {
    root: TempDir,
    paths: TapectlPaths,
    conn: Connection,
    config: Config,
    source_dirs: Vec<PathBuf>,
}

impl Harness {
    fn source(&self, idx: usize) -> &Path {
        &self.source_dirs[idx]
    }
}

fn setup_mhvtl(name: &str) -> Harness {
    // Env-overridable with the previous literal as the default, mirroring
    // the gate script's TAPECTL_GATE_SCRATCH (issue #111) — nothing changes
    // for anyone who does not set it.
    let scratch = PathBuf::from(
        std::env::var("TAPECTL_E2E_SCRATCH")
            .unwrap_or_else(|_| "/scratch/tapectl-mhvtl-test".into()),
    );
    fs::create_dir_all(&scratch).unwrap();
    let root = tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .tempdir_in(&scratch)
        .unwrap();

    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let paths = TapectlPaths::new(home);
    paths.ensure_dirs().unwrap();

    let staging_dir = root.path().join("staging");
    fs::create_dir_all(&staging_dir).unwrap();

    let conn = db::open(&paths.db_file).unwrap();

    let mut config = Config {
        staging: StagingConfig {
            directory: staging_dir.to_string_lossy().into_owned(),
            ..Default::default()
        },
        ..Default::default()
    };
    config.defaults.slice_size = "50M".into();
    config.defaults.compression = "none".into();
    config.backends.lto.push(LtoBackendConfig {
        name: "mhvtl".into(),
        device_tape: tape_dev(),
        // Discovered, never hardcoded (issue #111). Falls back to the
        // historical literal only so a machine without the discovery script
        // still builds a config; every gated test calls mhvtl_load() first,
        // which PANICS when discovery does not work, so no gated test ever
        // reaches this fallback (issue #192 -- it used to warn and continue,
        // and this comment used to describe a loudness it did not have).
        device_sg: discover_devices(false)
            .map(|d| d.drive_sg)
            .unwrap_or_else(|| "/dev/sg1".into()),
        generation: "LTO-8".into(),
        capacity_override: Some("2400G".into()),
        fill_ceiling: 0.92,
        enospc_buffer: "50M".into(),
        post_warning_bytes: None,
    });

    // Register the permanent escrow recipient (ADR-0005). Pre-write validation
    // REFUSES without one, so this is not optional fixture decoration — it is
    // the state every real volume write requires. The harness predates T2's
    // escrow work; without this every gated test dies at volume_write with
    // "escrow recipient missing". Public key only, exactly as production does
    // (the secret half never touches the DB).
    {
        tenant::add_tenant(&conn, &paths, "escrow-holder", None, false).unwrap();
        let holder = tapectl::db::queries::get_tenant_by_name(&conn, "escrow-holder")
            .unwrap()
            .expect("escrow holder tenant");
        let kp = tapectl::crypto::keys::generate_keypair();
        tapectl::db::queries::insert_escrow_key(
            &conn,
            holder.id,
            "mhvtl-escrow",
            &kp.fingerprint,
            &kp.public_key,
            Some("test escrow recipient (ADR-0005)"),
        )
        .unwrap();
    }

    Harness {
        root,
        paths,
        conn,
        config,
        source_dirs: Vec::new(),
    }
}

fn make_source(root: &Path, name: &str, n_files: usize) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    for i in 0..n_files {
        let p = dir.join(format!("file_{i:03}.bin"));
        let content: Vec<u8> = (0..1024).map(|j| ((i * 31 + j) & 0xff) as u8).collect();
        fs::write(p, content).unwrap();
    }
    dir
}

fn add_unit(
    h: &mut Harness,
    tenant_name: &str,
    is_operator: bool,
    unit_name: &str,
    n_files: usize,
) {
    tenant::add_tenant(&h.conn, &h.paths, tenant_name, None, is_operator).unwrap();
    let src = make_source(h.root.path(), unit_name, n_files);
    unit::init_unit(
        &h.conn,
        &h.paths,
        &src.to_string_lossy(),
        tenant_name,
        Some(unit_name),
        &[],
        None,
    )
    .unwrap();
    h.source_dirs.push(src);
    let sid = staging::snapshot_create(&h.conn, unit_name, &Config::default()).unwrap();
    staging::stage_create(&h.conn, &h.paths, &h.config, sid, true).unwrap();
}

/// Like `add_unit`, but also drops one distinctively-named file into the
/// unit's source directory before staging. The v2 leak-scan leg (T9 leg 2,
/// `volume-format-v2.md` sec 2's isolation invariant) needs a real source
/// FILENAME to travel through the file table so it can assert that filename
/// never surfaces in plaintext — not just tenant/unit names. `.pdf` is
/// deliberate: it must not collide with the default staging excludes
/// (`*.nfo`, `*.tmp`, `Thumbs.db`, `.DS_Store`) or it would silently vanish
/// from the snapshot and the needle would never have a chance to appear
/// anywhere, making the assertion vacuous.
fn add_unit_with_sentinel_file(
    h: &mut Harness,
    tenant_name: &str,
    is_operator: bool,
    unit_name: &str,
    n_files: usize,
    sentinel_filename: &str,
) {
    tenant::add_tenant(&h.conn, &h.paths, tenant_name, None, is_operator).unwrap();
    let src = make_source(h.root.path(), unit_name, n_files);
    fs::write(
        src.join(sentinel_filename),
        b"sentinel file content for the v2 leak-scan leg; only its NAME is the needle",
    )
    .unwrap();
    unit::init_unit(
        &h.conn,
        &h.paths,
        &src.to_string_lossy(),
        tenant_name,
        Some(unit_name),
        &[],
        None,
    )
    .unwrap();
    h.source_dirs.push(src);
    let sid = staging::snapshot_create(&h.conn, unit_name, &Config::default()).unwrap();
    staging::stage_create(&h.conn, &h.paths, &h.config, sid, true).unwrap();
}

/// Build a harness and write a freshly-initialized volume with the given units.
/// The first unit is always under the operator tenant "op" (required for the
/// planning-header / operator-envelope encryption path).
fn write_volume(name: &str, label: &str, units: &[(&str, &str, usize)]) -> Harness {
    mhvtl_load();
    let mut h = setup_mhvtl(name);
    add_unit(&mut h, "op", true, "op-unit", 1);
    for (tenant, unit, n) in units {
        add_unit(&mut h, tenant, false, unit, *n);
    }
    // force=true: `mhvtl_load()` only loads slot 1 (`mtx load`) — it does NOT
    // erase the virtual tape's contents (confirmed: `mhvtl_load`'s own
    // comment above says "volume_init rewinds anyway", i.e. this harness
    // already relied on volume_init's former unconditional overwrite). Every
    // gated test in this file funnels through this one helper, sequentially,
    // against the SAME physical/virtual cartridge, with no erase step
    // between them.
    //
    // IMPORTANT — this flag does NOT make the suite reuse-safe by itself,
    // and it is weaker than an earlier version of this comment claimed.
    // check_tape_contact (session.rs) now probes a foreign tape's own
    // self-reported seal position on an identity mismatch, specifically so
    // --force can never be used to overwrite an already-SEALED volume
    // (ADR-0003) — see the "critical fix" commit after this one. That means:
    // for the FIRST test in a run (blank tape, or a leftover that never got
    // sealed), force=true correctly lets an otherwise-mismatched File 0
    // through. But from the SECOND test that runs against a cartridge a
    // PRIOR test actually sealed, File 0 legitimately names a different,
    // now-SEALED label — that is AlreadySealed, not IdentityMismatch, and
    // force cannot touch it (by design). The `.unwrap()` below WILL panic in
    // that case. This is expected and correct per ADR-0001/0003, not a
    // regression to paper over: the real fix is a genuine tape erase
    // between runs (e.g. `mt -f /dev/nst0 erase`, unverified against mhvtl
    // in this change — guardrail: no tape device access), not a wider
    // override. NOT verified end-to-end (mhvtl is reportedly non-functional
    // on this VM as of this writing per project notes, independent of this
    // change) — flagged for the coordinator to resolve before the next real
    // mhvtl run, most likely by erasing the scratch cartridge first.
    volume::write::volume_init(
        &h.conn,
        &h.config,
        volume::write::InitRequest::new(label),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();
    volume::write::volume_write(
        &h.conn,
        &h.paths,
        &h.config,
        volume::write::WriteRequest::new(
            label,
            volume::write::WriteFlags {
                force: true,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false, // --full-confirm
                assume_yes: true,
            },
        ),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();
    h
}

fn restore_to(h: &Harness, unit_name: &str, label: &str, dest: &Path) {
    fs::create_dir_all(dest).unwrap();
    volume::restore::restore(
        &h.conn,
        &h.paths,
        &h.config,
        &volume::restore::RestoreRequest {
            from: Some(label),
            ..volume::restore::RestoreRequest::unit(unit_name, &dest.to_string_lossy())
        },
        volume::restore::RestoreDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();
}

fn diff_recursive(a: &Path, b: &Path) -> bool {
    Command::new("diff")
        .arg("-r")
        .arg(a)
        .arg(b)
        .status()
        .expect("diff failed to spawn")
        .success()
}

// ─────────────────────────────────────────────────────────────────────────────

#[test]
#[ignore]
fn mhvtl_full_round_trip() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLA";
    let h = write_volume("round-trip", label, &[("alice", "alice-unit", 5)]);

    // Restore leg (v2-implementation-plan.md T9): intent unchanged from
    // before the v2 flip — write, verify, restore, byte-identical diff. Only
    // the `tier` parameter (T8) changed mechanically; the v2 STRUCTURAL
    // positions (front index at File 3, envelopes from File 4, seal last) are
    // asserted separately in `mhvtl_v2_layout_positions_derived_from_front_index`
    // below, so a restore-path regression and a layout regression fail two
    // distinguishable tests rather than one entangled one.
    let verify = volume::verify::volume_verify(
        &h.conn,
        &h.config,
        label,
        &tape_dev(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .unwrap();
    assert_eq!(verify.failed, 0, "verify had failures: {verify:?}");
    assert!(verify.passed > 0, "verify found no slices");

    let dest = h.root.path().join("restored-alice");
    restore_to(&h, "alice-unit", label, &dest);
    // The restore extracts relative to the destination, so files land directly in dest.
    assert!(
        diff_recursive(h.source(1), &dest),
        "restored content differs from source"
    );
}

/// Leg 1 (v2-implementation-plan.md T9): v2 positions, derived entirely from
/// the front index itself (File 3) — never hardcoded arithmetic. Front index
/// at File 3; envelopes from File 4; every envelope precedes every data
/// slice; seal marker last (`volume-format-v2.md` sec 1). Kept separate from
/// `mhvtl_full_round_trip` so a restore-path failure and a layout-derivation
/// failure are diagnosable independently.
#[test]
#[ignore]
fn mhvtl_v2_layout_positions_derived_from_front_index() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLH";
    let h = write_volume(
        "v2-positions",
        label,
        &[("dana", "dana-u", 2), ("erin", "erin-u", 2)],
    );

    let parsed = read_front_index(&tape_dev(), BLOCK_SIZE);
    let violations = format::validate_consistency(&parsed);
    assert!(
        violations.is_empty(),
        "front index self-consistency violations: {violations:?}"
    );

    assert_eq!(parsed[0].type_label, "id_thunk");
    assert_eq!(parsed[1].type_label, "system_guide");
    assert_eq!(parsed[2].type_label, "restore_sh");
    assert_eq!(parsed[3].type_label, "front_index");
    assert_eq!(parsed[3].position, 3, "front index must sit at File 3");

    let envelope_positions: Vec<i32> = parsed
        .iter()
        .filter(|e| {
            matches!(
                e.type_label.as_str(),
                "tenant_envelope"
                    | "operator_envelope"
                    | "operator_envelope_backup"
                    | "tenant_envelope_backup"
            )
        })
        .map(|e| e.position)
        .collect();
    assert!(
        !envelope_positions.is_empty(),
        "expected at least one envelope"
    );
    assert_eq!(
        *envelope_positions.iter().min().unwrap(),
        4,
        "the first envelope must sit at File 4 (volume-format-v2.md sec 1)"
    );

    let slice_positions: Vec<i32> = parsed
        .iter()
        .filter(|e| e.type_label == "data_slice")
        .map(|e| e.position)
        .collect();
    assert!(
        !slice_positions.is_empty(),
        "expected at least one data slice"
    );
    assert!(
        *envelope_positions.iter().max().unwrap() < *slice_positions.iter().min().unwrap(),
        "every envelope must precede every data slice (v2 order)"
    );

    let seal = parsed.last().unwrap();
    assert_eq!(seal.type_label, "seal_marker");
    assert_eq!(
        seal.position as usize,
        parsed.len() - 1,
        "seal marker must be the last file"
    );
    assert!(
        *slice_positions.iter().max().unwrap() < seal.position,
        "seal marker must come after every data slice"
    );

    drop(h); // keep temp dir alive until after tape reads
}

/// Remove EVERY secret key belonging to `tenant` (`<tenant>-*.age.key`).
///
/// Each tenant gets both a `primary` and a `backup` keypair, and staging
/// encrypts to every ACTIVE key, so deleting only `<tenant>-primary.age.key`
/// leaves the backup able to decrypt — which silently defeats any
/// "key is gone" assertion. Leaves `.age.pub` files alone: only the secret
/// half determines what can be decrypted.
fn remove_secret_keys(keys_dir: &Path, tenant: &str) {
    let prefix = format!("{tenant}-");
    let mut removed = 0;
    for entry in fs::read_dir(keys_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix) && name.ends_with(".age.key") {
            fs::remove_file(entry.path()).unwrap();
            removed += 1;
        }
    }
    assert!(
        removed > 0,
        "expected at least one secret key for tenant {tenant} to remove"
    );
}

#[test]
#[ignore]
fn mhvtl_tenant_isolation() {
    if !mhvtl_enabled() {
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLB";
    let h = write_volume(
        "tenant-iso",
        label,
        &[("alice", "alice-u", 3), ("bob", "bob-u", 3)],
    );

    // Two properties, both true of the SHIPPED design (the previous single
    // assertion here — "bob restore must fail once bob's key is gone" — was
    // stale, diagnosed during the 2026-07-20 mhvtl repair and filed under #43):
    //
    // Every slice is encrypted to its tenant AND the operator
    // (`staging/mod.rs`'s `all_pubkeys`), and restore deliberately
    // trial-decrypts with tenant + operator identities (commit edc634e). That
    // is the point of the operator envelope: tenants are one operator's data
    // classes, not separate principals, so the operator can recover anything.
    // Asserting bob's restore FAILS while the operator key is present asserted
    // the opposite of the design.
    //
    // Real tenant-vs-tenant crypto isolation is covered by
    // `tests/tenant_isolation.rs` (cross-decrypt rejection) and by the leak
    // scan; what belongs HERE is the on-tape key-availability behaviour.
    remove_secret_keys(&h.paths.keys_dir, "bob");

    restore_to(&h, "alice-u", label, &h.root.path().join("restored-alice"));

    // (1) bob's own key is gone, but the operator's remains: restore SUCCEEDS,
    //     because the operator is a recipient on every slice.
    let bob_via_op = h.root.path().join("restored-bob-via-operator");
    fs::create_dir_all(&bob_via_op).unwrap();
    volume::restore::restore(
        &h.conn,
        &h.paths,
        &h.config,
        &volume::restore::RestoreRequest {
            from: Some(label),
            ..volume::restore::RestoreRequest::unit("bob-u", &bob_via_op.to_string_lossy())
        },
        volume::restore::RestoreDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .expect("operator key must still recover bob-u — operator is a recipient on every slice");

    // (2) remove the operator key too: now NO usable identity exists for
    //     bob-u, and restore must fail cleanly rather than produce garbage.
    remove_secret_keys(&h.paths.keys_dir, "op");
    let bob_dest = h.root.path().join("restored-bob");
    fs::create_dir_all(&bob_dest).unwrap();
    let res = volume::restore::restore(
        &h.conn,
        &h.paths,
        &h.config,
        &volume::restore::RestoreRequest {
            from: Some(label),
            ..volume::restore::RestoreRequest::unit("bob-u", &bob_dest.to_string_lossy())
        },
        volume::restore::RestoreDrive::device(&tape_dev(), BLOCK_SIZE),
    );
    assert!(
        res.is_err(),
        "with neither bob's nor the operator's key present, bob-u restore must fail cleanly"
    );
}

#[test]
#[ignore]
fn mhvtl_volume_identify() {
    if !mhvtl_enabled() {
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLC";
    let _h = write_volume("identify", label, &[("alice", "alice-u", 1)]);

    let mut store = TapeStore::open_read(&tape_dev(), BLOCK_SIZE).unwrap();
    let id = volume::verify::volume_identify(&mut store).unwrap();
    assert!(id.contains(label), "id thunk missing label: {id}");
    assert!(id.contains("TAPECTL"), "id thunk missing header: {id}");
}

/// Read one tape file at an absolute position by rewind + forward_space_file.
fn read_tape_file_at(device: &str, block_size: usize, pos: i32) -> Vec<u8> {
    let mut tape = tapectl::tape::ioctl::TapeDevice::open_read(device, block_size).unwrap();
    tape.rewind().unwrap();
    if pos > 0 {
        tape.forward_space_file(pos).unwrap();
    }
    let mut bytes = Vec::new();
    tape.read_file_streaming(&mut bytes).unwrap();
    bytes
}

/// Parse `key = N` or `key = <N>` from an ID thunk TOML region.
fn parse_i32_field(text: &str, key: &str) -> Option<i32> {
    let needle = format!("{key} = ");
    let idx = text.find(&needle)?;
    let rest = &text[idx + needle.len()..];
    let end = rest.find('\n').unwrap_or(rest.len());
    rest[..end].trim().parse().ok()
}

/// Read and parse the v2 front index (File 3) off the tape — the single
/// source of truth for on-tape positions from File 4 onward
/// (`docs/design/v2-implementation-plan.md` T9: "derive positions from the
/// front index... not hardcoded arithmetic"). Shared by every leg that needs
/// v2 structural positions.
fn read_front_index(device: &str, block_size: usize) -> Vec<ParsedIndexEntry> {
    let raw = read_tape_file_at(device, block_size, 3);
    let text = String::from_utf8_lossy(&raw);
    let trimmed = text.trim_end_matches('\0');
    format::parse_front_index(trimmed).expect("front index (File 3) must parse")
}

/// Every `sha256_plain` recorded for a unit's staged slices — the
/// plaintext-CONTENT hash that `volume-format-v2.md` sec 2 says must never
/// appear outside an encrypted envelope. Strengthens the leak-scan needle set
/// (T9 leg 2) beyond tenant/unit names. The emptiness assert guards against
/// this needle silently becoming a no-op if the join ever stops matching.
fn slice_plaintext_hashes(conn: &Connection, unit_name: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT sl.sha256_plain FROM stage_slices sl
             JOIN stage_sets ss ON ss.id = sl.stage_set_id
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             WHERE u.name = ?1",
        )
        .unwrap();
    let hashes: Vec<String> = stmt
        .query_map(rusqlite::params![unit_name], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        !hashes.is_empty(),
        "expected at least one staged slice for unit {unit_name}"
    );
    hashes
}

/// Every key the catalog holds -- the operator's, each tenant's, the escrow
/// recipient -- as the strings that must stay off a tape's plaintext files:
/// the fingerprint and the `age1…` public key (today one string; both are
/// collected so a fingerprint that stops being the public key is still a
/// needle). Issue #450.
fn key_recipients(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT public_key, fingerprint FROM encryption_keys")
        .unwrap();
    let mut keys: Vec<String> = stmt
        .query_map([], |row| {
            Ok([row.get::<_, String>(0)?, row.get::<_, String>(1)?])
        })
        .unwrap()
        .flat_map(|r| r.unwrap())
        .filter(|k| !k.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    // The positive control for the query itself: an empty set would make the
    // scan below look for nothing and pass.
    assert!(
        keys.iter().filter(|k| k.starts_with("age1")).count() >= 4,
        "expected the operator's, two tenants' and the escrow recipient's age1 keys: {keys:?}"
    );
    keys
}

/// The plaintext-leak scan's ONE routine: every needle found in `data`, read
/// as lossy UTF-8. The leak assertions and their positive controls both call
/// this, so a control that passes proves the very search the assertion runs
/// (issue #415).
fn needles_found<'a>(data: &[u8], needles: &'a [String]) -> Vec<&'a str> {
    let text = String::from_utf8_lossy(data);
    needles
        .iter()
        .map(String::as_str)
        .filter(|n| text.contains(n))
        .collect()
}

/// Leg 2 (v2-implementation-plan.md T9, `volume-format-v2.md` sec 2's
/// isolation invariant, D4's real enforcement): plaintext positions are
/// `{0, 1, 2, 3, seal_marker}` — everything else must start with the age
/// magic. The needle set is strengthened beyond tenant/unit names: sentinel
/// source FILENAMES and the expected `sha256_plain` hex digests must also be
/// absent from every plaintext file. `sha256_encrypted` values and on-tape
/// sizes are the accepted disclosure (format sec 2) and are deliberately
/// NOT asserted absent.
#[test]
#[ignore]
fn mhvtl_no_plaintext_tenant_metadata() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();

    // Use names/filenames with no plausible substring collision against the
    // volume label, tapectl boilerplate, or tar/age headers. If any of these
    // strings (or an expected sha256_plain digest) show up in a plaintext
    // file on tape, isolation is broken.
    let label = "MHVTLI";
    let t_alpha = "tnt-alpha-xyzzy";
    let t_bravo = "tnt-bravo-plover";
    let u_alpha = "unit-alpha-xyzzy";
    let u_bravo = "unit-bravo-plover";
    let f_alpha = "secret-report-xyzzy-alpha.pdf";
    let f_bravo = "secret-report-plover-bravo.pdf";

    mhvtl_load();
    let mut h = setup_mhvtl("plaintext-leak");
    add_unit(&mut h, "op", true, "op-unit", 1);
    add_unit_with_sentinel_file(&mut h, t_alpha, false, u_alpha, 2, f_alpha);
    add_unit_with_sentinel_file(&mut h, t_bravo, false, u_bravo, 2, f_bravo);

    // Collected from the DB BEFORE the write — the plaintext-content hashes
    // that must never appear outside an encrypted envelope.
    let mut forbidden: Vec<String> = vec![
        t_alpha.to_string(),
        t_bravo.to_string(),
        u_alpha.to_string(),
        u_bravo.to_string(),
        f_alpha.to_string(),
        f_bravo.to_string(),
    ];
    forbidden.extend(slice_plaintext_hashes(&h.conn, u_alpha));
    forbidden.extend(slice_plaintext_hashes(&h.conn, u_bravo));
    // Key fingerprints and `age1…` recipient strings (issue #450): the
    // invariant lists them (volume-format-v2.md sec 2) and no scan looked.
    forbidden.extend(key_recipients(&h.conn));

    // force=true: `mhvtl_load()` only loads slot 1 (`mtx load`) — it does NOT
    // erase the virtual tape's contents (confirmed: `mhvtl_load`'s own
    // comment above says "volume_init rewinds anyway", i.e. this harness
    // already relied on volume_init's former unconditional overwrite). Every
    // gated test in this file funnels through this one helper, sequentially,
    // against the SAME physical/virtual cartridge, with no erase step
    // between them.
    //
    // IMPORTANT — this flag does NOT make the suite reuse-safe by itself,
    // and it is weaker than an earlier version of this comment claimed.
    // check_tape_contact (session.rs) now probes a foreign tape's own
    // self-reported seal position on an identity mismatch, specifically so
    // --force can never be used to overwrite an already-SEALED volume
    // (ADR-0003) — see the "critical fix" commit after this one. That means:
    // for the FIRST test in a run (blank tape, or a leftover that never got
    // sealed), force=true correctly lets an otherwise-mismatched File 0
    // through. But from the SECOND test that runs against a cartridge a
    // PRIOR test actually sealed, File 0 legitimately names a different,
    // now-SEALED label — that is AlreadySealed, not IdentityMismatch, and
    // force cannot touch it (by design). The `.unwrap()` below WILL panic in
    // that case. This is expected and correct per ADR-0001/0003, not a
    // regression to paper over: the real fix is a genuine tape erase
    // between runs (e.g. `mt -f /dev/nst0 erase`, unverified against mhvtl
    // in this change — guardrail: no tape device access), not a wider
    // override. NOT verified end-to-end (mhvtl is reportedly non-functional
    // on this VM as of this writing per project notes, independent of this
    // change) — flagged for the coordinator to resolve before the next real
    // mhvtl run, most likely by erasing the scratch cartridge first.
    volume::write::volume_init(
        &h.conn,
        &h.config,
        volume::write::InitRequest::new(label),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();
    volume::write::volume_write(
        &h.conn,
        &h.paths,
        &h.config,
        volume::write::WriteRequest::new(
            label,
            volume::write::WriteFlags {
                force: true,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false, // --full-confirm
                assume_yes: true,
            },
        ),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();

    // Pull layout info from the ID thunk (File 0) — it's plaintext TOML. v2's
    // [layout] table carries only front_index/seal_marker/total_files (the
    // v1 mini_index/first_envelope/operator_envelope fields are gone,
    // `volume-format-v2.md` sec 1/sec 8) — the envelope/slice RANGE now comes
    // from the front index itself (File 3), never from ID-thunk position
    // fields.
    let id_thunk = read_tape_file_at(&tape_dev(), BLOCK_SIZE, 0);
    let id_text = std::str::from_utf8(&id_thunk).expect("id thunk utf8");
    assert!(id_text.contains(label));
    assert!(
        id_text.contains("magic = \"tapectl-volume-v3\""),
        "id thunk must carry the Layout 3 magic"
    );
    let total_files = parse_i32_field(id_text, "total_files").expect("total_files");
    let front_index_pos = parse_i32_field(id_text, "front_index").expect("front_index");
    let seal_marker_pos = parse_i32_field(id_text, "seal_marker").expect("seal_marker");
    assert_eq!(
        front_index_pos, 3,
        "v2 front index must always sit at File 3 (volume-format-v2.md sec 1)"
    );

    // The front index (File 3) itself — the only source of the v2
    // envelope/slice range now that the v1 ID-thunk position fields are gone.
    let parsed = read_front_index(&tape_dev(), BLOCK_SIZE);
    let violations = format::validate_consistency(&parsed);
    assert!(
        violations.is_empty(),
        "front index self-consistency violations: {violations:?}"
    );
    assert_eq!(
        seal_marker_pos as usize,
        parsed.len() - 1,
        "ID thunk's seal_marker pointer must agree with the front index's own last entry"
    );

    // Plaintext-by-design positions (volume-format-v2.md sec 2): 0 (ID
    // thunk), 1 (system guide), 2 (RESTORE.sh), 3 (front index), and the seal
    // marker (last file). Everything else must be age-encrypted.
    let age_magic = b"age-encryption.org/v1";
    let plaintext_positions = [0i32, 1, 2, front_index_pos, seal_marker_pos];
    let label_needle = [label.to_string()];
    let (mut plaintext_scanned, mut encrypted_scanned) = (0usize, 0usize);

    for pos in 0..total_files {
        let data = read_tape_file_at(&tape_dev(), BLOCK_SIZE, pos);
        assert!(!data.is_empty(), "file {pos} empty");

        // Positive control (issue #415): every assertion below is an ABSENCE,
        // and an absence cannot tell "searched and found nothing" from
        // "searched nothing". So first prove the scan finds each forbidden
        // needle when it IS in these bytes: plant all of them mid-file in a
        // copy of this very file and run the same routine over it.
        // Mid-file on purpose: it can split a multi-byte sequence, which is
        // exactly where a lossy decode would swallow a needle if it could.
        let mid = data.len() / 2;
        let marker: Vec<u8> = forbidden
            .iter()
            .flat_map(|n| format!("\n{n}\n").into_bytes())
            .collect();
        let planted = [&data[..mid], &marker[..], &data[mid..]].concat();
        let found = needles_found(&planted, &forbidden);
        assert_eq!(
            found.len(),
            forbidden.len(),
            "positive control: with every forbidden needle planted in file {pos}'s own bytes, \
             the scan found only {found:?} -- an empty result below would prove nothing"
        );

        if plaintext_positions.contains(&pos) {
            plaintext_scanned += 1;
            // And on the real bytes: File 0 carries the label in plaintext by
            // design (volume-format-v2.md), so the same routine must see it
            // in what came off the tape -- the gate's leakscan reasoning.
            if pos == 0 {
                assert_eq!(
                    needles_found(&data, &label_needle),
                    [label],
                    "positive control: the scan did not find the label {label:?} in File 0, \
                     where it is plaintext by design -- the scan is broken, not the tape clean"
                );
            }
            let leaks = needles_found(&data, &forbidden);
            assert!(
                leaks.is_empty(),
                "plaintext leak at file {pos}: contains {leaks:?}"
            );
        } else {
            encrypted_scanned += 1;
            // Encrypted file — must start with age header magic.
            assert!(
                data.starts_with(age_magic),
                "file {pos} is not age-encrypted (first 32 bytes: {:?})",
                &data[..data.len().min(32)]
            );
            // And, just to be safe, raw ciphertext must not contain the
            // forbidden substrings either (age ciphertext is effectively
            // random; this guards against pathological mis-wiring where a
            // file ends up encrypted but still carries a plaintext prefix).
            let leaks = needles_found(&data, &forbidden);
            assert!(
                leaks.is_empty(),
                "encrypted file {pos} contains plaintext {leaks:?}"
            );
        }
    }
    // The loop covered both kinds of file: five plaintext-by-design positions
    // (0, 1, 2, the front index at 3, the seal marker last) and at least one
    // encrypted one. A zero here means the scan above asserted about nothing.
    assert_eq!(
        plaintext_scanned, 5,
        "positive control: expected the 5 plaintext positions {plaintext_positions:?} \
         among {total_files} files, scanned {plaintext_scanned}"
    );
    assert!(
        encrypted_scanned > 0,
        "positive control: no encrypted file among {total_files} was scanned"
    );

    // Envelope-range sanity block, v2 order (volume-format-v2.md sec 1):
    // envelopes start at File 4 and every envelope precedes every data slice.
    // Derived entirely from the parsed front index, never hardcoded
    // arithmetic.
    let tenant_envelope_positions: Vec<i32> = parsed
        .iter()
        .filter(|e| e.type_label == "tenant_envelope")
        .map(|e| e.position)
        .collect();
    // 3, not 2: `add_unit(&mut h, "op", true, "op-unit", 1)` makes the
    // operator tenant a genuine unit-owning tenant in this batch too (the
    // planning-header/operator-envelope path's pre-existing convention —
    // see write_volume's doc comment), and write.rs's distinct_tenant_ids
    // has no operator exclusion (`units.iter().map(|u| u.tenant_id)`,
    // deduped) — so build.rs's tenant-envelope loop, which iterates every
    // distinct tenant_id among the units, emits one TenantEnvelope each for
    // op, alpha, and bravo, in addition to the separate OperatorEnvelope/
    // OperatorEnvelopeBackup pair generated unconditionally afterward. This
    // matches the v1 code this test replaces, whose own envelope-range
    // check counted the same three (`op_envelope >= first_envelope + 3; //
    // op, alpha, bravo`).
    assert_eq!(
        tenant_envelope_positions.len(),
        3,
        "op, alpha, and bravo must each get their own tenant envelope"
    );
    assert_eq!(
        *tenant_envelope_positions.iter().min().unwrap(),
        4,
        "the first envelope must sit at File 4 (volume-format-v2.md sec 1)"
    );
    let op_envelope_pos = parsed
        .iter()
        .find(|e| e.type_label == "operator_envelope")
        .map(|e| e.position)
        .expect("operator envelope present");
    let op_backup_pos = parsed
        .iter()
        .find(|e| e.type_label == "operator_envelope_backup")
        .map(|e| e.position)
        .expect("operator envelope backup present");
    assert!(
        op_envelope_pos > *tenant_envelope_positions.iter().max().unwrap(),
        "operator envelope must follow every tenant envelope"
    );
    assert_eq!(
        op_backup_pos,
        op_envelope_pos + 1,
        "operator envelope backup must immediately follow the operator envelope"
    );
    // volume-format-v2.md sec 1.3: one backup per tenant envelope, straight
    // after the operator pair, in the primaries' order, each the same bytes
    // (so the same size and hash in the front index).
    let tenant_backups: Vec<&format::ParsedIndexEntry> = parsed
        .iter()
        .filter(|e| e.type_label == "tenant_envelope_backup")
        .collect();
    assert_eq!(
        tenant_backups
            .iter()
            .map(|e| e.position)
            .collect::<Vec<_>>(),
        (op_backup_pos + 1..op_backup_pos + 1 + tenant_envelope_positions.len() as i32)
            .collect::<Vec<_>>(),
        "a backup per tenant envelope, straight after the operator pair"
    );
    for (primary_pos, backup) in tenant_envelope_positions.iter().zip(&tenant_backups) {
        let primary = parsed.iter().find(|e| e.position == *primary_pos).unwrap();
        assert_eq!(
            (primary.size_bytes, &primary.sha256_encrypted),
            (backup.size_bytes, &backup.sha256_encrypted),
            "the backup at {} must copy the tenant envelope at {primary_pos}",
            backup.position
        );
    }
    let last_envelope_pos = tenant_backups.last().unwrap().position;
    let slice_positions: Vec<i32> = parsed
        .iter()
        .filter(|e| e.type_label == "data_slice")
        .map(|e| e.position)
        .collect();
    assert!(
        !slice_positions.is_empty(),
        "expected at least one data slice"
    );
    assert!(
        last_envelope_pos < *slice_positions.iter().min().unwrap(),
        "every envelope must precede every data slice (v2 order, format sec 1)"
    );

    drop(h); // keep temp dir alive until after tape reads
}

#[test]
#[ignore]
fn mhvtl_both_tenants_self_restore() {
    if !mhvtl_enabled() {
        return;
    }
    let _g = tape_lock();
    // Complements mhvtl_tenant_isolation (which proves a missing key fails).
    // Here both keys are present and each tenant's unit restores bit-identical.
    let label = "MHVTLJ";
    let h = write_volume(
        "both-restore",
        label,
        &[("alice", "alice-u", 3), ("bob", "bob-u", 3)],
    );

    let alice_dest = h.root.path().join("restored-alice");
    let bob_dest = h.root.path().join("restored-bob");
    restore_to(&h, "alice-u", label, &alice_dest);
    restore_to(&h, "bob-u", label, &bob_dest);

    // source_dirs ordering inside write_volume: [op-unit, alice-u, bob-u]
    assert!(diff_recursive(h.source(1), &alice_dest), "alice diff");
    assert!(diff_recursive(h.source(2), &bob_dest), "bob diff");
}

#[test]
#[ignore]
fn mhvtl_health_logs_populated() {
    if !mhvtl_enabled() {
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLD";
    let h = write_volume("health", label, &[("alice", "alice-u", 2)]);

    let (count, raw_len): (i64, i64) = h
        .conn
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(LENGTH(raw_log)), 0)
             FROM health_logs WHERE operation = 'write'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(count >= 1, "no health_logs row after write");
    assert!(raw_len > 0, "raw_log empty");
}

/// Issue #187: `volume_verify` used to resolve its backend TWICE — once
/// through the canonicalising `config::resolve_device` (for the
/// usable-capacity factor), once by raw string equality against
/// `device_tape` (to find the sg node for `sg_logs` health collection). A
/// by-id `--device` — the RECOMMENDED form, per the device-numbering hazard
/// (CLAUDE.md) — matched the first lookup but missed the second, so verify
/// silently recorded no drive health at all. Both now come from one
/// resolution.
#[test]
#[ignore]
fn mhvtl_verify_by_id_device_records_drive_health() {
    if !mhvtl_enabled() {
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLBYID";
    let h = write_volume("verify-byid-health", label, &[("alice", "alice-u", 2)]);

    // Resolve a by-id symlink for the SAME physical/virtual device this
    // harness's backend names by its raw `/dev/nstN` path — dynamically,
    // since which by-id name exists is environment-specific (mhvtl vs a
    // real drive) and must never be hardcoded (device-numbering hazard).
    let canon = fs::canonicalize(tape_dev()).expect("tape_dev canonicalizes");
    let by_id = fs::read_dir("/dev/tape/by-id")
        .expect("a /dev/tape/by-id directory")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            p.to_string_lossy().ends_with("-nst")
                && fs::canonicalize(p).map(|c| c == canon).unwrap_or(false)
        })
        .expect("a by-id symlink resolving to the mhvtl tape device");

    let before: i64 = h
        .conn
        .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
        .unwrap();

    let report = volume::verify::volume_verify(
        &h.conn,
        &h.config,
        label,
        &by_id.to_string_lossy(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .unwrap();

    assert!(
        report.drive_health_note.is_none(),
        "a backend that resolves for this device must not report health as skipped: {:?}",
        report.drive_health_note
    );

    let after: i64 = h
        .conn
        .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
        .unwrap();
    assert!(
        after > before,
        "verify via a by-id --device must still record drive health (issue #187)"
    );
}

/// Issue #187, the other half: with NO backend configured at all — the
/// rebuilt/DR machine with keys and no `drive add` yet (ADR-0005) — verify
/// must still succeed, and must SAY that drive health was not collected
/// rather than silently recording nothing.
#[test]
#[ignore]
fn mhvtl_verify_with_no_backend_says_health_not_collected() {
    if !mhvtl_enabled() {
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLNOBK";
    let h = write_volume(
        "verify-no-backend-health",
        label,
        &[("alice", "alice-u", 2)],
    );

    let mut config_no_backend = h.config.clone();
    config_no_backend.backends.lto.clear();

    let before: i64 = h
        .conn
        .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
        .unwrap();

    let report = volume::verify::volume_verify(
        &h.conn,
        &config_no_backend,
        label,
        &tape_dev(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .unwrap();

    assert_eq!(
        report.failed, 0,
        "verify must still succeed with no backend configured"
    );
    let note = report
        .drive_health_note
        .expect("no configured backend must say health was not collected, not stay silent");
    assert!(note.contains("not collected"), "{note}");

    let after: i64 = h
        .conn
        .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        after, before,
        "no backend means no health_logs row is added"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Leg 3/4 (v2-implementation-plan.md T9, `v2-open-questions.md` sec 10):
// "one chain walk, three consumers." Session confirm and `volume verify` are
// exercised by every test above; these two legs additionally exercise
// consumer 3 — RESTORE.sh's own, independently hand-written bash
// reimplementation of the SAME keyless chain walk — and assert it agrees
// with the Rust implementation both on a good tape (leg 3) and on exactly
// WHICH position disagrees on a corrupted one (leg 4).
// ─────────────────────────────────────────────────────────────────────────────

/// Reconstruct a `Layout` purely from the tape's own front index (File 3) —
/// mirrors `volume::verify::volume_verify`'s internal reconstruction exactly
/// (same public building blocks: `format::parse_front_index` +
/// `ZoneKind::from_type_label`) — then run the SAME production
/// `Store::confirm` chain walk. Exists only because `VerifyReport`
/// (`volume_verify`'s own return type) carries counts only; leg 4 needs the
/// full per-position `Evidence.mismatches` to assert WHICH position a
/// corruption is implicated at, not just that a failure occurred. No `src/`
/// change was needed for this — every piece here (`Store`, `TapeStore`,
/// `Evidence`, `format::parse_front_index`, `ZoneKind::from_type_label`,
/// `Layout`/`LayoutEntry`) was already `pub`.
fn tape_confirm_evidence(device: &str, block_size: usize, tier: Tier) -> Evidence {
    let mut store = TapeStore::open(device, block_size, u64::MAX).unwrap();

    let mut fi_raw = Vec::new();
    store.read_file(3, &mut fi_raw).unwrap();
    let fi_text = String::from_utf8_lossy(&fi_raw);
    let fi_trimmed = fi_text.trim_end_matches('\0');
    let fi_true_len = fi_trimmed.len() as u64;

    let parsed_fi = format::parse_front_index(fi_trimmed).expect("front index parses");
    let mut entries = Vec::with_capacity(parsed_fi.len());
    for p in &parsed_fi {
        let kind = ZoneKind::from_type_label(&p.type_label)
            .unwrap_or_else(|| panic!("unrecognized front-index type {}", p.type_label));
        entries.push(LayoutEntry {
            position: p.position,
            // File 3's own true length is self-referential and excluded from
            // its own entry (volume-format-v2.md sec 3) — recovered here the
            // same way `volume_verify` recovers it, by NUL-stripping the raw
            // read, not from the parsed entry.
            size_bytes: if p.position == 3 {
                Some(fi_true_len)
            } else {
                p.size_bytes
            },
            sha256: p.sha256_encrypted.clone(),
            kind,
            source: ContentSource::Generated,
        });
    }

    let layout = Layout {
        label: String::new(),
        volume_uuid: String::new(),
        media_type: String::new(),
        block_size: block_size as u64,
        // Unused by `chain_walk`/`confirm` (capacity is a build/validate-time
        // concern) — same placeholder `volume_verify` uses.
        budget: CapacityBudget {
            available_bytes: 0,
            reserve_bytes: 0,
            plan_bound_bytes: None,
            span_tail_from: None,
        },
        entries,
    };

    store.confirm(&layout, tier).unwrap()
}

/// Extract RESTORE.sh (File 2, position-invariant between v1 and v2 —
/// `volume-format-v2.md` sec 1) off the tape, strip block-padding NULs (the
/// generated text has no interior NULs, so this recovers the exact generated
/// bytes — the same trick `layout.rs`'s own `read_tape_text` uses), and write
/// it to `dest`. Returns the script's text for a quick sanity check by the
/// caller.
fn extract_restore_sh(device: &str, block_size: usize, dest: &Path) -> String {
    let script_bytes = read_tape_file_at(device, block_size, 2);
    let script_text: String = String::from_utf8_lossy(&script_bytes)
        .chars()
        .filter(|&c| c != '\0')
        .collect();
    fs::write(dest, &script_text).unwrap();
    script_text
}

/// Run the extracted RESTORE.sh with `--verify` against `device`, invoked via
/// `bash <path>` (sidesteps chmod/noexec questions on the scratch tempdir —
/// the shebang line is irrelevant either way) with `TAPE_DEVICE` set so the
/// script targets the same tape this test just wrote/corrupted.
///
/// The env key MUST be the literal `TAPE_DEVICE`: RESTORE.sh falls back to
/// `${TAPE_DEVICE:-/dev/nst0}`, so a misspelled key silently redirects the
/// whole test to whatever tape is in /dev/nst0. This line previously read
/// `.env("&tape_dev()ICE", device)` — a `TAPE_DEV` -> `&tape_dev()` rename that
/// ate the string literal too — and the corrupted-tape assertion consequently
/// verified an unrelated real cartridge and saw it PASS.
fn run_restore_sh_verify(script_path: &Path, device: &str) -> std::process::Output {
    Command::new("bash")
        .arg(script_path)
        .arg("--verify")
        .env("TAPE_DEVICE", device)
        .output()
        .expect("failed to spawn RESTORE.sh --verify")
}

/// Leg 3 (`v2-open-questions.md` sec 10): write a good microcosm volume, then
/// verify it TWO independent ways — the real production Rust chain walk
/// (`volume verify --full`) and RESTORE.sh's own hand-written bash
/// reimplementation of the SAME algorithm. Both must PASS. Deliberate
/// duplication: heir independence — the bash walk agreeing with the Rust one
/// with no tapectl, no DB, no key — IS the property this proves.
#[test]
#[ignore]
fn mhvtl_restore_sh_verify_agrees_with_rust_on_good_tape() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLK";
    let h = write_volume("verify-parity-good", label, &[("carol", "carol-u", 2)]);

    // (a) consumer 2: tapectl volume verify --full, the real production Rust
    // code path.
    let report = volume::verify::volume_verify(
        &h.conn,
        &h.config,
        label,
        &tape_dev(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .expect("volume_verify must not Err on a good tape");
    assert_eq!(
        report.failed, 0,
        "rust `volume verify --full` must PASS on a good tape: {report:?}"
    );
    assert!(report.passed > 0, "rust verify must have checked something");

    // (b) consumer 3: RESTORE.sh's own bash chain walk.
    let script_path = h.root.path().join("RESTORE.sh");
    let script_text = extract_restore_sh(&tape_dev(), BLOCK_SIZE, &script_path);
    assert!(
        script_text.contains("--verify"),
        "extracted File 2 does not look like RESTORE.sh (no --verify mode found)"
    );

    let output = run_restore_sh_verify(&script_path, &tape_dev());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "RESTORE.sh --verify must PASS on a good tape\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("VERIFY PASSED"),
        "expected a VERIFY PASSED line (tests/heir_restore.rs asserts it), got:\n{stdout}"
    );
}

/// Hand-build a MINIMAL, self-consistent v2 volume directly through
/// `TapeStore` — bypassing `Layout`/the write session entirely. This is the
/// only way to get a genuinely corrupt tape for the parity leg: the
/// tri-layer (`layout-session.md` validation point 2, sacred invariant 2)
/// would refuse to write slice bytes that disagree with their own recorded
/// hash, so a real session can never produce this tape. Seven files:
/// id_thunk, system_guide, restore_sh, front_index, TWO data slices,
/// seal_marker — no envelopes (not needed for a keyless chain walk,
/// `volume-format-v2.md` sec 5; `--verify` never attempts decryption). Returns
/// the tape position of the ONE data slice whose ON-TAPE bytes are made to
/// disagree with what the front index claims for it (`sha256_encrypted`) —
/// the position both chain-walk implementations must implicate.
fn write_hand_corrupted_volume(device: &str, block_size: usize, label: &str) -> i32 {
    const TOTAL_FILES: i32 = 7;
    const CORRUPTED_POSITION: i32 = 5;

    let created_at = "2026-07-28T00:00:00Z";
    let id_thunk_text = generate_file0(&File0Params {
        label,
        uuid: "11111111-2222-3333-4444-555555555555",
        media_type: "LTO-6",
        tapectl_version: env!("CARGO_PKG_VERSION"),
        nominal_capacity: 2_500_000_000,
        mam_capacity: 0,
        total_files: TOTAL_FILES,
        mam_manufacturer: "",
        mam_serial: "",
        mam_length: 0,
        mam_loads: 0,
        created_at,
        // Synthetic tape, no binding behind it — absent means unknown
        // (`docs/design/volume-format-v2.md` §1.1), and `None` renders
        // byte-identically to the pre-#192 thunk, so this fixture's recorded
        // bytes are unchanged.
        cartridge_identity_source: None,
    });
    let guide_text = generate_recovery_guide(label, TOTAL_FILES);
    let restore_text = tapectl::volume::heir::RESTORE_SH.to_string();

    // Two data slices; arbitrary bytes are fine — `--verify`/`chain_walk`
    // never attempts decryption, only ciphertext-hash comparison
    // (`volume-format-v2.md` sec 5), so this leg needs no real age/tenant
    // setup at all.
    let slice_a = vec![0xABu8; 300_000];
    let slice_b_claimed = vec![0xCDu8; 250_000];
    let mut slice_b_actual = slice_b_claimed.clone();
    slice_b_actual[0] ^= 0xFF; // the ON-TAPE bytes now disagree with the claim below

    let id_hash = sha256_hex(id_thunk_text.as_bytes());
    let guide_hash = sha256_hex(guide_text.as_bytes());
    let restore_hash = sha256_hex(restore_text.as_bytes());
    let slice_a_hash = sha256_hex(&slice_a);
    // The front index claims the hash of the UNFLIPPED bytes — what a
    // correctly-written tape would have. The actual on-tape bytes
    // (`slice_b_actual`, written below) are the flipped ones.
    let slice_b_claimed_hash = sha256_hex(&slice_b_claimed);

    let fi_files = vec![
        FrontIndexFile {
            position: 0,
            type_label: "id_thunk",
            size_bytes: Some(id_thunk_text.len() as u64),
            sha256_encrypted: Some(id_hash),
        },
        FrontIndexFile {
            position: 1,
            type_label: "system_guide",
            size_bytes: Some(guide_text.len() as u64),
            sha256_encrypted: Some(guide_hash),
        },
        FrontIndexFile {
            position: 2,
            type_label: "restore_sh",
            size_bytes: Some(restore_text.len() as u64),
            sha256_encrypted: Some(restore_hash),
        },
        FrontIndexFile {
            position: 3,
            type_label: "front_index",
            size_bytes: None,
            sha256_encrypted: None,
        },
        FrontIndexFile {
            position: 4,
            type_label: "data_slice",
            size_bytes: Some(slice_a.len() as u64),
            sha256_encrypted: Some(slice_a_hash),
        },
        FrontIndexFile {
            position: 5,
            type_label: "data_slice",
            size_bytes: Some(slice_b_claimed.len() as u64),
            sha256_encrypted: Some(slice_b_claimed_hash),
        },
        FrontIndexFile {
            position: 6,
            type_label: "seal_marker",
            size_bytes: None,
            sha256_encrypted: None,
        },
    ];
    assert_eq!(fi_files.len(), TOTAL_FILES as usize);
    assert_eq!(
        fi_files[CORRUPTED_POSITION as usize].position,
        CORRUPTED_POSITION
    );
    assert_eq!(
        fi_files[CORRUPTED_POSITION as usize].type_label,
        "data_slice"
    );

    let front_index_text = generate_front_index(label, &fi_files);
    let fi_hash = sha256_hex(front_index_text.as_bytes());

    // The seal marker's embedded copy fills in File 3's own size+hash (known
    // now, at "seal" time); its own entry (position 6) stays hash-and-size-
    // less, self-reference (`volume-format-v2.md` sec 4).
    let mut seal_files = fi_files.clone();
    seal_files[3].size_bytes = Some(front_index_text.len() as u64);
    seal_files[3].sha256_encrypted = Some(fi_hash.clone());
    let seal_text = generate_seal_marker(label, TOTAL_FILES, &fi_hash, &seal_files);

    let mut store = TapeStore::open(device, block_size, 1_000_000_000).unwrap();
    store
        .execute(
            &mut Cursor::new(id_thunk_text.as_bytes()),
            id_thunk_text.len() as u64,
            false,
        )
        .unwrap();
    store
        .execute(
            &mut Cursor::new(guide_text.as_bytes()),
            guide_text.len() as u64,
            false,
        )
        .unwrap();
    store
        .execute(
            &mut Cursor::new(restore_text.as_bytes()),
            restore_text.len() as u64,
            false,
        )
        .unwrap();
    store
        .execute(
            &mut Cursor::new(front_index_text.as_bytes()),
            front_index_text.len() as u64,
            false,
        )
        .unwrap();
    store
        .execute(
            &mut Cursor::new(slice_a.clone()),
            slice_a.len() as u64,
            false,
        )
        .unwrap();
    store
        .execute(
            &mut Cursor::new(slice_b_actual.clone()),
            slice_b_actual.len() as u64,
            false,
        )
        .unwrap();
    store
        .execute(
            &mut Cursor::new(seal_text.as_bytes()),
            seal_text.len() as u64,
            true,
        )
        .unwrap();

    CORRUPTED_POSITION
}

/// Leg 4 (`v2-open-questions.md` sec 10): a hand-corrupted tape must make
/// BOTH chain-walk implementations FAIL, and both must implicate the SAME
/// position — not merely "some" failure. Proves the bash reimplementation
/// doesn't just agree on pass/fail but on WHICH file, the load-bearing half
/// of heir independence.
#[test]
#[ignore]
fn mhvtl_restore_sh_verify_agrees_with_rust_on_corrupted_position() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    mhvtl_load();
    let label = "MHVTLM";

    let h = setup_mhvtl("corruption-parity");
    h.conn
        .execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'mhvtl', 'LTO-6', 2500000000, 'active')",
            rusqlite::params![label],
        )
        .unwrap();

    let corrupted_position = write_hand_corrupted_volume(&tape_dev(), BLOCK_SIZE, label);

    // (a) Rust: the SAME production `Store::confirm` chain walk must FAIL —
    // never an `Err` (fail-safe reporting via `Evidence.mismatches`,
    // `volume-format-v2.md` sec 5) — and implicate exactly
    // `corrupted_position`.
    let evidence = tape_confirm_evidence(&tape_dev(), BLOCK_SIZE, Tier::Integrity);
    assert!(
        !evidence.mismatches.is_empty(),
        "rust chain walk must FAIL on the hand-corrupted tape"
    );
    assert!(
        evidence
            .mismatches
            .iter()
            .any(|m| m.position == corrupted_position as u32
                && m.kind == MismatchKind::ContentHashMismatch),
        "expected a ContentHashMismatch at position {corrupted_position}, got {:?}",
        evidence.mismatches
    );

    // The production entry point must agree without erroring — same
    // property, via the actual CLI-facing function rather than the
    // position-preserving helper above.
    let report = volume::verify::volume_verify(
        &h.conn,
        &h.config,
        label,
        &tape_dev(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .expect("volume_verify must report failure via VerifyReport, not Err");
    assert!(
        report.failed > 0,
        "volume_verify must report a failure on the corrupted tape: {report:?}"
    );

    // Issue #259: this is the ONLY place in the tree that produces medium
    // evidence on real media, and until now it asserted the REPORT and not
    // the irreversible thing the report describes. A `ContentHashMismatch`
    // proves the medium bad (`src/store.rs`, `proves_medium_bad`), so
    // `quarantine_on_medium_evidence` has just written the catalog. Assert
    // the write, not the intention -- ADR-0012's 2026-09-17 amendment makes
    // this the fact that stops the volume counting as a copy, and the
    // 2026-09-18 amendment makes it reversible only by a clean full verify.
    let q = report
        .quarantine
        .as_ref()
        .expect("a ContentHashMismatch proves the medium bad, so verify must quarantine");
    assert!(
        q.proof
            .iter()
            .any(|m| m.position == corrupted_position as u32),
        "the quarantine's proof must name the corrupted position {corrupted_position}, got {:?}",
        q.proof
    );
    let condition: String = h
        .conn
        .query_row(
            "SELECT observed_condition FROM volumes WHERE label = ?1",
            rusqlite::params![label],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        condition, "quarantined",
        "the volume must be out of service in the CATALOG, not merely in the report"
    );
    let status: String = h
        .conn
        .query_row(
            "SELECT status FROM volumes WHERE label = ?1",
            rusqlite::params![label],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        status, "active",
        "issue #242: a verify never touches the operator's status column"
    );
    let events: i64 = h
        .conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE entity_type = 'volume' \
             AND action = 'verify_quarantined' AND field = 'observed_condition'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        events > 0,
        "the quarantine must be recorded in the audit trail"
    );

    // (b) bash: RESTORE.sh --verify must ALSO fail and print a FAIL line at
    // the SAME position.
    let script_path = h.root.path().join("RESTORE.sh");
    extract_restore_sh(&tape_dev(), BLOCK_SIZE, &script_path);

    let output = run_restore_sh_verify(&script_path, &tape_dev());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "RESTORE.sh --verify must FAIL on the hand-corrupted tape\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("VERIFY PASSED") && stdout.contains("VERIFY FAILED: 1 file(s)"),
        "must print VERIFY FAILED, never VERIFY PASSED, on a corrupted tape:\n{stdout}"
    );

    // Per-file lines are `FAIL     5  data_slice  ...` — token 0 is "FAIL",
    // token 1 is the position. Parsed rather than
    // matched as an exact-width substring so this isn't brittle to printf's
    // padding.
    let fail_positions: Vec<i32> = stdout
        .lines()
        .filter(|l| l.trim_start().starts_with("FAIL"))
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter_map(|s| s.parse::<i32>().ok())
        .collect();
    assert!(
        fail_positions.contains(&corrupted_position),
        "expected a FAIL line for position {corrupted_position}, got FAIL lines at \
         {fail_positions:?}\nfull output:\n{stdout}"
    );
}

/// **A clean full verify returns a quarantined volume to service, on real
/// media** (ADR-0012's 2026-09-18 amendment, issue #268; the on-media half
/// of issue #259).
///
/// Until that amendment nothing in the tree ever wrote `observed_condition`
/// back to `'ok'` — every one of the twelve write sites wrote
/// `'quarantined'` — so a quarantine was permanent whatever caused it. The
/// unit tests pin the seam; this pins that a real readback of a real
/// cartridge drives it, which is the direction an operator actually takes
/// after cleaning a drive.
#[test]
#[ignore]
fn mhvtl_a_clean_full_verify_returns_a_quarantined_volume_to_service() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    let label = "MHVTLBACK";
    let h = write_volume(
        "verify-returns-to-service",
        label,
        &[("alice", "alice-u", 2)],
    );

    // Put the volume where a failed verify would have put it. Seeded rather
    // than produced by corrupting the tape, because the point here is the
    // CLEAN readback: the bytes must genuinely be good for the clear to be
    // the thing under test.
    h.conn
        .execute(
            "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = ?1",
            rusqlite::params![label],
        )
        .unwrap();

    let report = volume::verify::volume_verify(
        &h.conn,
        &h.config,
        label,
        &tape_dev(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .expect("a clean full verify must not error");
    assert_eq!(report.failed, 0, "the tape is good: {report:?}");

    let cleared = report
        .cleared
        .as_ref()
        .expect("a clean FULL verify of a quarantined volume must return it to service");
    assert_eq!(cleared.previous_condition, "quarantined");

    let condition: String = h
        .conn
        .query_row(
            "SELECT observed_condition FROM volumes WHERE label = ?1",
            rusqlite::params![label],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        condition, "ok",
        "the catalog must show the volume back in service, not just the report"
    );
    let events: i64 = h
        .conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE entity_type = 'volume' \
             AND action = 'verify_cleared' AND field = 'observed_condition'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        events > 0,
        "the return to service is a fact and must be recorded"
    );
}

// ── #420: the short seal over real st (`volume-format-v2.md` §4.1-§4.3) ──────

/// A file of `bytes` pseudo-random bytes (xorshift, seeded): incompressible,
/// so a staged unit of it is as large on tape as it is on disk.
fn make_random_file(path: &Path, bytes: usize, seed: u64) {
    let mut x = seed | 1;
    let mut buf = Vec::with_capacity(bytes + 8);
    while buf.len() < bytes {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        buf.extend_from_slice(&x.to_le_bytes());
    }
    buf.truncate(bytes);
    fs::write(path, buf).unwrap();
}

/// Register, snapshot and stage `unit_name`, the directory `src`, as a unit
/// of `tenant`, which must already exist (several units share a tenant
/// here, which `add_unit` cannot do).
fn stage_unit_of(h: &mut Harness, tenant: &str, unit_name: &str, src: &Path) {
    unit::init_unit(
        &h.conn,
        &h.paths,
        &src.to_string_lossy(),
        tenant,
        Some(unit_name),
        &[],
        None,
    )
    .unwrap();
    h.source_dirs.push(src.to_path_buf());
    let sid = staging::snapshot_create(&h.conn, unit_name, &Config::default()).unwrap();
    staging::stage_create(&h.conn, &h.paths, &h.config, sid, true).unwrap();
}

/// `TAPECTL_TEST_EARLY_WARNING_AT` for as long as this lives (#420), removed
/// on drop, a failed assertion included. Process-global: these tests hold
/// `tape_lock` while it is set, and nothing else in this binary opens a
/// write store.
struct EarlyWarningHook;

impl EarlyWarningHook {
    fn set(bytes: u64) -> Self {
        std::env::set_var(tapectl::store::TEST_EARLY_WARNING_AT, bytes.to_string());
        EarlyWarningHook
    }
}

impl Drop for EarlyWarningHook {
    fn drop(&mut self) {
        std::env::remove_var(tapectl::store::TEST_EARLY_WARNING_AT);
    }
}

/// Each unit's write status on `label`, by unit name.
fn write_statuses(conn: &Connection, label: &str) -> Vec<(String, String)> {
    conn.prepare(
        "SELECT u.name, w.status FROM writes w
         JOIN volumes v ON v.id = w.volume_id
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE v.label = ?1 ORDER BY u.name",
    )
    .unwrap()
    .query_map([label], |r| Ok((r.get(0)?, r.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The `write_early_warning` events of `label` (#420, `layout-session.md`):
/// `(ended_after, details)` each, oldest first.
fn early_warning_events(conn: &Connection, label: &str) -> Vec<(String, String)> {
    conn.prepare(
        "SELECT new_value, details FROM events
         WHERE entity_type = 'volume' AND entity_label = ?1 AND action = 'write_early_warning'
         ORDER BY id",
    )
    .unwrap()
    .query_map([label], |r| Ok((r.get(0)?, r.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The tape positions of `unit`'s slices on `label`, in slice order.
fn slice_positions(conn: &Connection, label: &str, unit: &str) -> Vec<u32> {
    conn.prepare(
        "SELECT CAST(wp.position AS INTEGER) FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id
         JOIN volumes v ON v.id = w.volume_id
         JOIN stage_slices sl ON sl.id = wp.stage_slice_id
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE v.label = ?1 AND u.name = ?2 ORDER BY sl.slice_number",
    )
    .unwrap()
    .query_map([label, unit], |r| r.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// st's file number at end of data on `device`: the files the tape holds
/// (`mt eod`, then `mt status`), the count rule 6's second route reads.
fn files_at_end_of_data(device: &str) -> u32 {
    let mt = |args: &[&str]| {
        let out = Command::new("mt")
            .arg("-f")
            .arg(device)
            .args(args)
            .output()
            .expect("mt runs");
        assert!(out.status.success(), "mt {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    mt(&["rewind"]);
    mt(&["eod"]);
    let status = mt(&["status"]);
    let n = status
        .lines()
        .find_map(|l| l.trim().strip_prefix("File number="))
        .and_then(|rest| rest.split(',').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no file number in mt status:\n{status}"));
    mt(&["rewind"]);
    n
}

/// Run the RESTORE.sh at `script` with `args`, reading `device`.
fn restore_sh(script: &Path, device: &str, args: &[&str]) -> std::process::Output {
    Command::new("bash")
        .arg(script)
        .args(args)
        .env("TAPE_DEVICE", device)
        .output()
        .expect("RESTORE.sh runs")
}

fn changer(d: &MhvtlDevices, args: &[&str]) -> String {
    let out = Command::new("mtx")
        .arg("-f")
        .arg(&d.chg_sg)
        .args(args)
        .output()
        .expect("mtx runs");
    assert!(out.status.success(), "mtx {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// The storage slot the drive's cartridge came from, and a full slot holding
/// another cartridge of the drive's generation (`mtx status`, read as the
/// gate's `heir_slice_from_copy` reads it).
fn cartridge_slots(d: &MhvtlDevices) -> (String, String) {
    let status = changer(d, &["status"]);
    let loaded_prefix = format!("Data Transfer Element {}:Full (Storage Element ", d.dte);
    let first = status
        .lines()
        .find_map(|l| l.trim().strip_prefix(loaded_prefix.as_str()))
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("no cartridge in DTE {}:\n{status}", d.dte))
        .to_string();
    let second = status
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("Storage Element ") && l.contains(":Full"))
        .filter(|l| {
            // A data cartridge of the drive's generation: `[EF]<digits><gen>`,
            // as the gate selects it (never a cleaning cartridge, `CLN…`).
            l.split("VolumeTag=").nth(1).is_some_and(|tag| {
                let tag = tag.trim();
                tag.strip_suffix(d.gen.as_str())
                    .and_then(|t| t.strip_prefix(['E', 'F']))
                    .is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                    })
            })
        })
        .filter_map(|l| {
            l.strip_prefix("Storage Element ")?
                .split(':')
                .next()
                .map(str::to_string)
        })
        .find(|slot| *slot != first && slot.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or_else(|| panic!("no second {} cartridge in the library:\n{status}", d.gen));
    (first, second)
}

/// Put the cartridge in storage slot `load` into the drive, the one in it
/// going back to slot `unload`.
fn swap_cartridge(d: &MhvtlDevices, unload: &str, load: &str) {
    changer(d, &["unload", unload, &d.dte]);
    changer(d, &["load", load, &d.dte]);
    let _ = Command::new("mt")
        .args(["-f", &tape_dev(), "rewind"])
        .status();
}

/// **The short seal over real st, from the test hook** (#420;
/// `volume-format-v2.md` §4.1-§4.3, ADR-0012 items 110-114). mhvtl's medium
/// reaches its own early warning only near its 500 MB end, where it then
/// loses what is written; `TAPECTL_TEST_EARLY_WARNING_AT` makes the write
/// store answer as st does past a warning well before that, so everything
/// written reads back. Four units, in plan order: `op-unit` and `sa-whole`
/// (whole), `sb-cut` (ten 4 MiB slices, the warning inside them), `sc-after`
/// (planned after). Then, over the real tape:
/// - `volume write` seals short and returns Ok (exit 0): the event names K,
///   `volumes.ended_after` is K, K is a slice of `sb-cut` before its last,
///   the rows are completed/completed/range (sc-after has none), and end of data is right
///   after the seal at K+1, which states it;
/// - `volume verify` (full) passes, reading the seal at K+1;
/// - RESTORE.sh with the real `mt`, `dd`, `age` and `tar`: `--info`
///   says SEALED and where the tape ended, `--verify` passes with NOT ON
///   TAPE for the files after K, a whole unit restores byte for byte, and
///   the range unit restores what the tape holds and lists the rest;
/// - tapectl restores the whole unit;
/// - the owed slices of `sb-cut` and `sc-after` go onto a second cartridge
///   with an ordinary `volume write`, which seals full (item 288).
#[test]
#[ignore]
fn mhvtl_a_short_seal_at_the_test_hooks_warning_reads_back_over_real_st() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    mhvtl_load();
    let devs = discover_devices(false).expect("mhvtl devices");
    let mut h = setup_mhvtl("short-seal-hook");
    h.config.defaults.slice_size = "4M".into();
    for (tenant, operator) in [("op", true), ("alice", false), ("bob", false)] {
        tenant::add_tenant(&h.conn, &h.paths, tenant, None, operator).unwrap();
    }
    let root = h.root.path().to_path_buf();
    let src_op = make_source(&root, "op-unit", 1);
    let src_whole = make_source(&root, "sa-whole", 3);
    let src_cut = root.join("sb-cut");
    fs::create_dir_all(&src_cut).unwrap();
    make_random_file(&src_cut.join("forty-megs.bin"), 40 << 20, 420);
    fs::write(src_cut.join("small.txt"), b"the cut unit's small file\n").unwrap();
    let src_after = make_source(&root, "sc-after", 2);
    stage_unit_of(&mut h, "op", "op-unit", &src_op);
    stage_unit_of(&mut h, "alice", "sa-whole", &src_whole);
    stage_unit_of(&mut h, "alice", "sb-cut", &src_cut);
    stage_unit_of(&mut h, "bob", "sc-after", &src_after);

    let label = "MHVTLS";
    volume::write::volume_init(
        &h.conn,
        &h.config,
        volume::write::InitRequest::new(label),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();
    // 30 MiB from BOT: past File 0-3, the envelopes and the two small units
    // (well under 15 MiB), inside sb-cut's 40 MiB; checked below by the rows.
    {
        let _hook = EarlyWarningHook::set(30 << 20);
        volume::write::volume_write(
            &h.conn,
            &h.paths,
            &h.config,
            volume::write::WriteRequest::new(
                label,
                volume::write::WriteFlags {
                    force: true,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    full_confirm: false, // --full-confirm: the default tier; item 114's readback runs anyway
                    assume_yes: true,
                },
            ),
            volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
        )
        .expect("a short seal is a successful write");
    }

    // The catalog: the event, the ending, the rows.
    let events = early_warning_events(&h.conn, label);
    assert_eq!(events.len(), 1, "{events:?}");
    let k: u32 = events[0].0.parse().unwrap();
    assert!(
        events[0].1.contains("\"refusals\"") && events[0].1.contains("\"short\""),
        "{events:?}"
    );
    let (ended_after, status): (Option<i64>, String) = h
        .conn
        .query_row(
            "SELECT ended_after, status FROM volumes WHERE label = ?1",
            [label],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(ended_after, Some(i64::from(k)));
    assert_eq!(status, "sealed");
    let cut_slices = slice_positions(&h.conn, label, "sb-cut");
    assert!(
        cut_slices.first().is_some_and(|&p| p <= k) && cut_slices.last().is_some_and(|&p| p > k),
        "the warning must come inside sb-cut, before its last slice: K = {k}, its slices at \
         {cut_slices:?} (the hook's figure no longer lands in it)"
    );
    assert_eq!(
        write_statuses(&h.conn, label),
        [
            ("op-unit".to_string(), "completed".to_string()),
            ("sa-whole".to_string(), "completed".to_string()),
            ("sb-cut".to_string(), "range".to_string()),
        ],
        "sc-after was planned after the warning and has no row (item 288)"
    );

    // The tape: the short seal at K+1, and nothing after it.
    let seal_bytes = read_tape_file_at(&tape_dev(), BLOCK_SIZE, k as i32 + 1);
    let seal_text: String = String::from_utf8_lossy(&seal_bytes)
        .chars()
        .filter(|&c| c != '\0')
        .collect();
    let seal = format::parse_seal_marker(&seal_text).expect("the short seal parses");
    assert_eq!(seal.ended_after, Some(u64::from(k)));
    assert_eq!(seal.file_count as u32, k + 2);
    assert_eq!(
        files_at_end_of_data(&tape_dev()),
        k + 2,
        "end of data comes right after the seal's filemark"
    );

    // tapectl's full readback reads the seal where the catalog says.
    let report = volume::verify::volume_verify(
        &h.conn,
        &h.config,
        label,
        &tape_dev(),
        BLOCK_SIZE,
        Tier::Integrity,
    )
    .expect("volume verify of a short tape");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(report.passed > 0, "{report:?}");

    // The heir's path, with the real tools.
    let script = root.join("RESTORE.sh");
    extract_restore_sh(&tape_dev(), BLOCK_SIZE, &script);
    let info = restore_sh(&script, &tape_dev(), &["--info"]);
    let out = String::from_utf8_lossy(&info.stdout);
    assert!(info.status.success(), "{info:?}");
    assert!(
        out.contains(&format!("Seal marker: present (file {})", k + 1)),
        "{out}"
    );
    assert!(
        out.contains(&format!("this tape ended EARLY, after file {k}.")),
        "{out}"
    );
    let verify = restore_sh(&script, &tape_dev(), &["--verify"]);
    let out = String::from_utf8_lossy(&verify.stdout);
    assert!(verify.status.success(), "{verify:?}");
    assert!(out.contains("VERIFY PASSED: "), "{out}");
    // One line for the planned files after the end (ADR-0012 item 140).
    assert!(
        out.contains(&format!("NOT ON TAPE  files {} to ", k + 1)),
        "the planned files from K+1 are not on the tape: {out}"
    );
    assert_eq!(
        out.lines().filter(|l| l.starts_with("NOT ON TAPE")).count(),
        1,
        "{out}"
    );
    assert!(!out.contains("FAIL "), "{out}");
    let alice_key = h.paths.keys_dir.join("alice-primary.age.key");
    let key = alice_key.to_string_lossy().to_string();
    let heir_whole = root.join("heir-sa-whole");
    let restored = restore_sh(
        &script,
        &tape_dev(),
        &[
            "--restore",
            "--unit",
            "sa-whole",
            "--key",
            &key,
            "--to",
            &heir_whole.to_string_lossy(),
        ],
    );
    assert!(restored.status.success(), "{restored:?}");
    assert!(diff_recursive(&src_whole, &heir_whole));
    let heir_cut = root.join("heir-sb-cut");
    let refused = restore_sh(
        &script,
        &tape_dev(),
        &[
            "--restore",
            "--unit",
            "sb-cut",
            "--key",
            &key,
            "--to",
            &heir_cut.to_string_lossy(),
        ],
    );
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    // Layout 3: the script restores what this tape holds of the unit, leaves
    // out the members of the slices it does not hold, lists them, and says the
    // restore is incomplete (item 264; tests/heir_restore.rs asserts these
    // texts). It never reports a part as the whole.
    assert!(
        !refused.status.success(),
        "a unit this tape holds in part is no whole restore: {said}"
    );
    for want in [
        "NOT ON THIS CARTRIDGE: slices ",
        " of 13 of unit sb-cut (version 1)",
        "RESTORE INCOMPLETE: 2 path(s)",
    ] {
        assert!(said.contains(want), "{want:?} not in: {said}");
    }
    let damaged = fs::read_to_string(heir_cut.join(".tapectl-damaged-files.txt"))
        .expect("the damaged-file list is written in --to");
    for name in ["forty-megs.bin", "small.txt"] {
        assert!(
            damaged.lines().any(|l| l == name),
            "{name} is on the damaged-file list: {damaged}"
        );
    }

    // tapectl restores the whole unit.
    let dest = root.join("tapectl-sa-whole");
    restore_to(&h, "sa-whole", label, &dest);
    assert!(diff_recursive(&src_whole, &dest));

    // The owed slices of sb-cut and sc-after, on a second cartridge (item
    // 288: every unit continues; nothing is rewritten whole). T5.1 could not
    // run this on mhvtl: the coordinator checks this half on the tape.
    let (first, second) = cartridge_slots(&devs);
    swap_cartridge(&devs, &first, &second);
    let _ = Command::new("mt")
        .args(["-f", &tape_dev(), "erase"])
        .status();
    let label2 = "MHVTLT";
    let second_write = (|| -> tapectl::error::Result<()> {
        volume::write::volume_init(
            &h.conn,
            &h.config,
            volume::write::InitRequest::new(label2),
            volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
        )?;
        volume::write::volume_write(
            &h.conn,
            &h.paths,
            &h.config,
            volume::write::WriteRequest::new(
                label2,
                volume::write::WriteFlags {
                    force: true,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    full_confirm: false,
                    assume_yes: true,
                },
            ),
            volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
        )
    })();
    // The first cartridge back in the drive, whatever happened.
    swap_cartridge(&devs, &second, &first);
    second_write.expect("the rest of the staged sets is written to a second cartridge");
    // The home's copy floor is the default 2, so every slice is still owed:
    // the whole units have one copy, sb-cut's slices 1 to 7 one and the rest
    // none. sb-cut's owed run is then its whole set, from its lowest owed
    // slice, and the second cartridge is item 93's middle tape: it holds
    // every set whole (ADR-0012 items 93, 122 and 288; plan T5.1, "The plan,
    // exactly").
    let on_second = write_statuses(&h.conn, label2);
    let expected: Vec<(String, String)> = ["op-unit", "sa-whole", "sb-cut", "sc-after"]
        .iter()
        .map(|u| (u.to_string(), "completed".to_string()))
        .collect();
    assert_eq!(on_second, expected, "the rows on {label2}");
    let ended_after2: Option<i64> = h
        .conn
        .query_row(
            "SELECT ended_after FROM volumes WHERE label = ?1",
            [label2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ended_after2, None, "the second cartridge sealed full");
}

/// A copy of the staged one-slice unit `from`, named `name`, whose slice is
/// the file `slice` instead (its size and sha256 recorded as the slice's).
/// The shape of the acceptance run's fixture (ADR-0012 item 115): a write
/// that must put hundreds of megabytes on the tape without staging them
/// through a debug build's age, at four megabytes a second. The tape path —
/// st, its early warning, the store's retry, the seal and the readback — is
/// the real one; only where the slice's bytes come from is not.
fn synthetic_unit(
    conn: &Connection,
    from: &str,
    name: &str,
    slice: &Path,
    size: u64,
    sha256: &str,
) {
    use rusqlite::types::Value;
    fn clone_row(conn: &Connection, table: &str, id: i64, set: &[(&str, Value)]) -> i64 {
        let cols: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .filter(|c| c != "id")
            .collect();
        let select: Vec<String> = cols
            .iter()
            .map(|c| match set.iter().position(|(n, _)| n == c) {
                Some(i) => format!("?{}", i + 2),
                None => c.clone(),
            })
            .collect();
        let sql = format!(
            "INSERT INTO {table} ({}) SELECT {} FROM {table} WHERE id = ?1",
            cols.join(", "),
            select.join(", ")
        );
        let mut params: Vec<Value> = vec![Value::Integer(id)];
        params.extend(set.iter().map(|(_, v)| v.clone()));
        conn.execute(&sql, rusqlite::params_from_iter(params))
            .unwrap();
        conn.last_insert_rowid()
    }
    let (unit_id, snapshot_id, set_id, slice_id): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT u.id, s.id, ss.id, sl.id FROM units u
             JOIN snapshots s ON s.unit_id = u.id
             JOIN stage_sets ss ON ss.snapshot_id = s.id AND ss.status = 'staged'
             JOIN stage_slices sl ON sl.stage_set_id = ss.id
             WHERE u.name = ?1",
            [from],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("the unit to copy has one staged slice");
    let text = |s: &str| Value::Text(s.to_string());
    let unit = clone_row(
        conn,
        "units",
        unit_id,
        &[
            ("uuid", text(&format!("synthetic-{name}"))),
            ("name", text(name)),
            (
                "current_path",
                text(&format!("/nonexistent/synthetic/{name}")),
            ),
        ],
    );
    let snapshot = clone_row(
        conn,
        "snapshots",
        snapshot_id,
        &[("unit_id", Value::Integer(unit))],
    );
    let set = clone_row(
        conn,
        "stage_sets",
        set_id,
        &[
            ("snapshot_id", Value::Integer(snapshot)),
            ("stream_bytes", Value::Integer(size as i64)),
            ("total_encrypted_size", Value::Integer(size as i64)),
        ],
    );
    clone_row(
        conn,
        "stage_slices",
        slice_id,
        &[
            ("stage_set_id", Value::Integer(set)),
            ("size_bytes", Value::Integer(size as i64)),
            ("encrypted_bytes", Value::Integer(size as i64)),
            ("sha256_plain", text(sha256)),
            ("sha256_encrypted", text(sha256)),
            ("staging_path", text(&slice.to_string_lossy())),
        ],
    );
    // A write refuses a unit with no file table (item 265, §1.6), so the copy
    // carries the source's file table and id map: this test is about the end
    // of the cartridge, never about what the slices hold.
    for table in [
        "stage_files (stage_set_id, seq, kind, slice, path_id, size, sha256, start, \"end\", link_path_id) \
         SELECT ?2, seq, kind, slice, path_id, size, sha256, start, \"end\", link_path_id FROM stage_files",
        "stage_ids (stage_set_id, kind, id, name) SELECT ?2, kind, id, name FROM stage_ids",
    ] {
        conn.execute(
            &format!("INSERT INTO {table} WHERE stage_set_id = ?1"),
            rusqlite::params![set_id, set],
        )
        .unwrap();
    }
}

/// **A seal lost past the cartridge's end never seals** (#420; plan §5, the
/// gate's half of item 110 that mhvtl can prove). mhvtl's 500 MB cartridge
/// now behaves as st does at a real early warning: from about 2 MiB before
/// its end, st refuses one block write in two with ENOSPC (measured
/// 2026-10-20: the first refusal after 996 of 1000 blocks), and mhvtl then
/// keeps the filemarks but loses the data past its end. Two synthetic 400
/// MiB slices (`lost-a`, `lost-b`; the warning lands inside `lost-b`
/// whatever the metadata's size) are followed by two real small units. So,
/// over real st, with no test hook:
/// - real errno 28 reaches the writer, the store retries it, the slice in
///   flight is finished, its filemark written, and the session records the
///   warning (the event) and writes the short seal after `lost-b`;
/// - that seal is past the medium's end and is lost, so the confirm cannot
///   read it: the write is inconclusive (an error, exit 3), never sealed and
///   never quarantined;
/// - nothing counts as a copy (no `completed` row), and every unit, the cut
///   ones included, is still staged.
#[test]
#[ignore]
fn mhvtl_a_seal_lost_past_the_cartridges_end_never_seals() {
    if !mhvtl_enabled() {
        eprintln!("skip: TAPECTL_MHVTL not set or {} missing", tape_dev());
        return;
    }
    let _g = tape_lock();
    mhvtl_load();
    let mut h = setup_mhvtl("short-seal-lost");
    for (tenant, operator) in [("op", true), ("alice", false)] {
        tenant::add_tenant(&h.conn, &h.paths, tenant, None, operator).unwrap();
    }
    let root = h.root.path().to_path_buf();
    let src_op = make_source(&root, "op-unit", 1);
    let src_after = make_source(&root, "zz-after", 2);
    stage_unit_of(&mut h, "op", "op-unit", &src_op);
    stage_unit_of(&mut h, "alice", "zz-after", &src_after);

    let slice = root.join("synthetic-400MiB.bin");
    let size: u64 = 400 << 20;
    make_random_file(&slice, size as usize, 0x5ea1);
    let sha = Command::new("sha256sum").arg(&slice).output().unwrap();
    let sha = String::from_utf8_lossy(&sha.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    for name in ["lost-a", "lost-b"] {
        synthetic_unit(&h.conn, "zz-after", name, &slice, size, &sha);
    }

    let label = "MHVTLL";
    volume::write::volume_init(
        &h.conn,
        &h.config,
        volume::write::InitRequest::new(label),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    )
    .unwrap();
    let written = volume::write::volume_write(
        &h.conn,
        &h.paths,
        &h.config,
        volume::write::WriteRequest::new(
            label,
            volume::write::WriteFlags {
                force: true,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: false,
                assume_yes: true,
            },
        ),
        volume::write::WriteDrive::device(&tape_dev(), BLOCK_SIZE),
    );
    let err = written.expect_err("a seal past the cartridge's end must not seal");
    assert!(
        matches!(err, tapectl::error::TapectlError::ConfirmInconclusive(_)),
        "inconclusive, never a quarantine: {err}"
    );

    // The warning was st's own, and the session sealed short after lost-b.
    let events = early_warning_events(&h.conn, label);
    assert_eq!(events.len(), 1, "{events:?}");
    let k: u32 = events[0].0.parse().unwrap();
    assert_eq!(
        slice_positions(&h.conn, label, "lost-b"),
        [k],
        "the warning came in lost-b: {events:?}"
    );
    assert!(events[0].1.contains("\"short\""), "{events:?}");
    // The filemarks stayed: the tape holds K+2 files, the last (the seal)
    // empty — its bytes were past the end.
    assert_eq!(files_at_end_of_data(&tape_dev()), k + 2);

    // No copy, nothing sealed, everything still staged.
    let statuses = write_statuses(&h.conn, label);
    assert!(
        statuses.iter().all(|(_, s)| s != "completed"),
        "no write counts: {statuses:?}"
    );
    let status: String = h
        .conn
        .query_row(
            "SELECT status FROM volumes WHERE label = ?1",
            [label],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(status, "sealed");
    let staged: Vec<(String, String)> = h
        .conn
        .prepare(
            "SELECT u.name, ss.status FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id JOIN units u ON u.id = s.unit_id
             ORDER BY u.name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        staged,
        ["lost-a", "lost-b", "op-unit", "zz-after"].map(|u| (u.to_string(), "staged".to_string())),
        "the cut units (op-unit, zz-after) and the rest are still staged"
    );
    assert!(
        h.paths.home.exists() && slice.exists(),
        "the staged bytes are still there"
    );
    // Leave the cartridge blank for the next test.
    let _ = Command::new("mt")
        .args(["-f", &tape_dev(), "rewind"])
        .status();
    let _ = Command::new("mt")
        .args(["-f", &tape_dev(), "erase"])
        .status();
}
