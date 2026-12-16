//! The fixtures the volume module's tests share: a catalog seeded with one
//! slice, a complete tape in a `MemStore` or on a `FakeTape`, the contact
//! site a test passes, and the catalog reads the tests assert on. They were
//! `volume::write`'s test module's, re-exported from write.rs's production
//! text for `volume::verify`'s, `volume::recovery`'s and
//! `volume::quarantine`'s tests after finding A5 moved those modules out
//! (round 2's backlog, from the A5/A6 split wave). Moved unchanged; test
//! code only (`#[cfg(test)] mod test_support;` in `volume/mod.rs`).

use std::io::Cursor;

use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::store::{MemStore, Store};
use crate::tape::contact::{ContactSite, Medium, Operation};
use crate::tape::drive_identity;
use crate::tape::mam::MamInfo;

use super::layout;

/// A device path for tests. NOT `/dev/null` and not `/dev/nstN`: no
/// ungated test may open a device node, and `detect`'s ladder would try.
/// Nothing here opens it — the contact seam never reads the drive.
pub(in crate::volume) const TEST_DEVICE: &str = "/nonexistent/tapectl-contact-test-nst";

/// The `ContactSite` a `MemStore` test has: no configured backend, which
/// is the honest description of a machine with no drive at all (ADR-0005's
/// DR shape), so nothing about a drive that is not there is invented.
///
/// Replaces the bare `None` these call sites used to pass for
/// `medium_serial` — the same absence, now carrying the reason for it.
pub(in crate::volume) fn site(operation: Operation) -> ContactSite<'static> {
    static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
    ContactSite::new(
        CFG.get_or_init(Config::default),
        operation,
        TEST_DEVICE,
        Medium::NoBackend,
    )
}

pub(in crate::volume) fn direct_hash(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

// --- read_slices / compact_read via MemStore (Store seam, C7) ----------
//
// Both entry points now take `&mut dyn Store` directly, so a `MemStore`
// drives the real function bodies end-to-end — no store-shaped inner
// twin needed. Each fixture builds just enough DB state (tenant, unit,
// snapshot, stage_set, stage_slice, volume, write, write_position) for
// the function's own SQL to find one slice, plus a MemStore holding that
// slice's true (unpadded) plaintext at the matching tape position.

/// Insert one tenant/unit/snapshot/stage_set/stage_slice/volume/write/
/// write_position chain for `label`/`unit_name`, with `slice_bytes` as
/// the slice's plaintext content recorded at tape `position`. Returns
/// the stage_slice id. `write_status`/`snapshot_status` let callers
/// exercise `compact_read`'s extra filters (`w.status = 'completed'`,
/// `s.status NOT IN ('reclaimable', 'purged')`).
pub(in crate::volume) fn seed_one_slice_fixture(
    conn: &Connection,
    label: &str,
    unit_name: &str,
    position: u32,
    slice_bytes: &[u8],
    write_status: &str,
    snapshot_status: &str,
) -> i64 {
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('t1', 0, 'active')",
        [],
    )
    .unwrap();
    let tenant_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
         VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
        params![unit_name, tenant_id],
    )
    .unwrap();
    let unit_id = conn.last_insert_rowid();
    conn.execute(
        &format!(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, '{snapshot_status}', '/tmp', 1, ?2)"
        ),
        params![unit_id, slice_bytes.len() as i64],
    )
    .unwrap();
    let snap_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
        params![snap_id],
    )
    .unwrap();
    let ss_id = conn.last_insert_rowid();
    let hash = direct_hash(slice_bytes);
    conn.execute(
        "INSERT INTO stage_slices
            (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
         VALUES (?1, 1, ?2, ?2, ?3, ?3)",
        params![ss_id, slice_bytes.len() as i64, hash],
    )
    .unwrap();
    let slice_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
        params![label],
    )
    .unwrap();
    let volume_id = conn.last_insert_rowid();
    conn.execute(
        &format!(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, '{write_status}')"
        ),
        params![ss_id, snap_id, volume_id],
    )
    .unwrap();
    let write_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO write_positions (write_id, stage_slice_id, position, status, sha256_on_volume)
         VALUES (?1, ?2, ?3, 'written', ?4)",
        params![write_id, slice_id, position.to_string(), hash],
    )
    .unwrap();
    slice_id
}

// ── issue #142: `verification_results` gets rows ──

/// A complete, self-consistent v2 tape in a `MemStore`: File 0 id thunk,
/// 1 guide, 2 RESTORE.sh, 3 front index, 4 data slice, 5 seal marker.
///
/// `slice_on_tape` is what actually lands at position 4; the front index
/// always claims the hash of `slice_claimed`. Pass the same bytes twice
/// for a clean tape, different bytes for a corrupted one — that is the
/// whole corruption mechanism, and it is exactly what a bit-rotted tape
/// looks like to the keyless chain walk.
pub(in crate::volume) fn mem_store_v2_tape(
    label: &str,
    slice_claimed: &[u8],
    slice_on_tape: &[u8],
) -> MemStore {
    mem_store_v2_tape_identified(label, MEM_TAPE_UUID, None, slice_claimed, slice_on_tape)
}

/// The uuid every `mem_store_v2_tape` fixture writes into File 0, so a
/// test that cares can put the same one on its `volumes` row.
pub(in crate::volume) const MEM_TAPE_UUID: &str = "11111111-2222-3333-4444-555555555555";

/// [`mem_store_v2_tape`] with File 0's cartridge identity spelled out:
/// `cartridge` is `[media].cartridge_serial` plus its identity source,
/// `None` meaning a pre-#192 thunk that omits both.
///
/// File 0 is generated by `layout::generate_file0` — the SAME
/// producer the write path uses — rather than hand-rolled TOML, so what
/// the contact check parses here is the bytes a real tape carries. A
/// hand-rolled thunk with no uuid parsed as an absence, which silently
/// disabled the corroboration these fixtures exist to exercise.
pub(in crate::volume) fn mem_store_v2_tape_identified(
    label: &str,
    uuid: &str,
    cartridge: Option<(&str, Option<&str>)>,
    slice_claimed: &[u8],
    slice_on_tape: &[u8],
) -> MemStore {
    const BS: usize = 4096;
    let (mam_serial, identity_source) = cartridge.unwrap_or(("", None));
    let id_thunk = layout::generate_file0(&layout::File0Params {
        label,
        uuid,
        media_type: "LTO-6",
        tapectl_version: "0.0.0-test",
        nominal_capacity: 2_500_000_000_000,
        mam_capacity: 2_400_000_000_000,
        total_files: 6,
        mam_manufacturer: "TESTCO",
        mam_serial,
        mam_length: 846,
        mam_loads: 1,
        created_at: "2026-09-16T00:00:00Z",
        cartridge_identity_source: identity_source,
    })
    .into_bytes();
    let guide = b"SYSTEM GUIDE\n".to_vec();
    let restore_sh = b"#!/bin/sh\n".to_vec();

    // Every content file's entry carries its true size + the sha256 of
    // its on-tape bytes; File 3 and the seal marker carry neither and
    // one, respectively (the two self-referential exclusions, §3).
    let mut files = vec![
        layout::FrontIndexFile {
            position: 0,
            type_label: "id_thunk",
            size_bytes: Some(id_thunk.len() as u64),
            sha256_encrypted: Some(direct_hash(&id_thunk)),
        },
        layout::FrontIndexFile {
            position: 1,
            type_label: "system_guide",
            size_bytes: Some(guide.len() as u64),
            sha256_encrypted: Some(direct_hash(&guide)),
        },
        layout::FrontIndexFile {
            position: 2,
            type_label: "restore_sh",
            size_bytes: Some(restore_sh.len() as u64),
            sha256_encrypted: Some(direct_hash(&restore_sh)),
        },
        layout::FrontIndexFile {
            position: 3,
            type_label: "front_index",
            size_bytes: None,
            sha256_encrypted: None,
        },
        layout::FrontIndexFile {
            position: 4,
            type_label: "data_slice",
            size_bytes: Some(slice_claimed.len() as u64),
            sha256_encrypted: Some(direct_hash(slice_claimed)),
        },
        layout::FrontIndexFile {
            position: 5,
            type_label: "seal_marker",
            size_bytes: None,
            sha256_encrypted: None,
        },
    ];

    let fi_text = layout::generate_front_index(label, &files);
    let fi_bytes = fi_text.clone().into_bytes();
    // The seal marker's embedded copy fills in File 3's own figures,
    // which are only known once File 3's bytes exist.
    files[3].size_bytes = Some(fi_bytes.len() as u64);
    files[3].sha256_encrypted = Some(direct_hash(&fi_bytes));
    let seal_text = layout::generate_seal_marker(label, 6, &direct_hash(&fi_bytes), &files);

    let mut store = MemStore::new(BS);
    for bytes in [
        id_thunk,
        guide,
        restore_sh,
        fi_bytes,
        slice_on_tape.to_vec(),
        seal_text.into_bytes(),
    ] {
        store
            .execute(&mut Cursor::new(bytes.clone()), bytes.len() as u64, false)
            .unwrap();
    }
    store
}

// ── issue #435: `volume verify` names no volume; the loaded tape does ──

/// A catalog with one volume `label` carrying the uuid every
/// `mem_store_v2_tape` writes into File 0, and that tape on a
/// `FakeTape` (so every head motion is recorded).
pub(in crate::volume) fn loaded_fixture(
    label: &str,
) -> (Connection, i64, crate::tape::fake::FakeTape) {
    let conn = crate::db::open_memory().unwrap();
    let good = b"intact slice bytes, repeated a few times. ".repeat(4);
    seed_one_slice_fixture(&conn, label, "lv-unit", 4, &good, "completed", "staged");
    conn.execute(
        "UPDATE volumes SET uuid = ?1 WHERE label = ?2",
        params![MEM_TAPE_UUID, label],
    )
    .unwrap();
    let volume_id: i64 = conn
        .query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            params![label],
            |r| r.get(0),
        )
        .unwrap();
    let mem = mem_store_v2_tape(label, &good, &good);
    let fake = crate::tape::fake::FakeTape::with_files(mem.files.clone(), 4096);
    (conn, volume_id, fake)
}

pub(in crate::volume) fn fake_store(fake: &crate::tape::fake::FakeTape) -> crate::store::TapeStore {
    crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap()
}

/// The contacts of the catalog: `(operation, volume_id, outcome, detail)`
/// for each row, oldest first.
#[allow(clippy::type_complexity)]
pub(in crate::volume) fn contact_rows(
    conn: &Connection,
) -> Vec<(String, Option<i64>, Option<String>, Option<String>)> {
    conn.prepare("SELECT operation, volume_id, outcome, detail FROM cartridge_contacts ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The volume's `volumes.status`, read straight from the row rather than
/// from a report — the whole point of issue #234 is what the CATALOG
/// says afterwards, not what the command printed.
pub(in crate::volume) fn volume_status(conn: &Connection, label: &str) -> String {
    conn.query_row(
        "SELECT status FROM volumes WHERE label = ?1",
        params![label],
        |r| r.get(0),
    )
    .unwrap()
}

/// `volumes.observed_condition`, read straight from the row — companion
/// to `volume_status` for ADR-0012's 2026-09-17 amendment (issue #242):
/// a verify's quarantine finding moves this column now, never `status`.
pub(in crate::volume) fn volume_condition(conn: &Connection, label: &str) -> String {
    conn.query_row(
        "SELECT observed_condition FROM volumes WHERE label = ?1",
        params![label],
        |r| r.get(0),
    )
    .unwrap()
}

/// Every `events` row recorded against a volume, as `(action, old, new)`.
pub(in crate::volume) fn volume_events(
    conn: &Connection,
    label: &str,
) -> Vec<(String, String, String)> {
    conn.prepare(
        "SELECT action, COALESCE(old_value, ''), COALESCE(new_value, '')
         FROM events WHERE entity_type = 'volume' AND entity_label = ?1
         ORDER BY id",
    )
    .unwrap()
    .query_map(params![label], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap()
}

/// The File 0 of the recovery-read fixtures below: it states the format
/// this tapectl reads and nothing about the volume, so the contact has
/// no identity to corroborate (an absence, as for a pre-#192 thunk) and
/// the read goes on. A one-byte filler there is no File 0 at all, which
/// the contact now refuses (#476: claims that do not parse).
fn claims_only_file0() -> Vec<u8> {
    b"[volume]\nmagic = \"tapectl-volume-v3\"\nlayout_version = 3\nrequires = []\n".to_vec()
}

/// The filler file at `position` of a fixture tape: File 0 states a
/// readable format; the rest is one byte.
pub(in crate::volume) fn filler_at(position: u32) -> Vec<u8> {
    if position == 0 {
        claims_only_file0()
    } else {
        vec![0u8]
    }
}

pub(in crate::volume) fn mem_store_with_slice_at(position: u32, bytes: &[u8]) -> MemStore {
    let mut store = MemStore::new(4096);
    for p in 0..=position {
        let file = if p == position {
            bytes.to_vec()
        } else {
            filler_at(p)
        };
        store
            .execute(&mut Cursor::new(file.clone()), file.len() as u64, false)
            .unwrap();
    }
    store
}

pub(in crate::volume) const FW_BS: u64 = 512 * 1024;

pub(in crate::volume) fn fw_put_file(store: &mut MemStore, position: usize, bytes: Vec<u8>) {
    if store.files.len() <= position {
        store.files.resize(position + 1, Vec::new());
        store.syncs.resize(position + 1, false);
    }
    store.files[position] = bytes;
}

/// A site whose drive DID report a medium serial — the corroboration
/// path's `Some(serial)`, now inseparable from the MAM reading the
/// contact records.
pub(in crate::volume) fn site_observed(operation: Operation, mam: &MamInfo) -> ContactSite<'_> {
    static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
    static BK: std::sync::OnceLock<crate::config::LtoBackendConfig> = std::sync::OnceLock::new();
    ContactSite::new(
        CFG.get_or_init(Config::default),
        operation,
        TEST_DEVICE,
        Medium::Observed {
            backend: BK.get_or_init(|| crate::config::LtoBackendConfig {
                name: "lto0".to_string(),
                device_tape: TEST_DEVICE.to_string(),
                device_sg: "/nonexistent/tapectl-contact-test-sg".to_string(),
                generation: "LTO-6".to_string(),
                capacity_override: None,
                fill_ceiling: 0.95,
                enospc_buffer: "1GiB".to_string(),
                post_warning_bytes: None,
            }),
            mam,
        },
    )
}

/// A MAM reading carrying just a serial — the only field every
/// corroboration call site here ever used.
pub(in crate::volume) fn mam_serial(serial: &str) -> MamInfo {
    MamInfo {
        serial: Some(serial.to_string()),
        ..MamInfo::default()
    }
}

/// `(operation, outcome, detail)` of the one contact row, asserted BY
/// VALUE — `is_some()` cannot tell `ok` from `failed`, which is the
/// whole question these tests ask.
pub(in crate::volume) fn only_contact(
    conn: &Connection,
) -> (String, Option<String>, Option<String>) {
    conn.query_row(
        "SELECT operation, outcome, detail FROM cartridge_contacts",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

pub(in crate::volume) fn contact_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
        .unwrap()
}

pub(in crate::volume) fn identity_with_serial(
    serial: Option<&str>,
) -> drive_identity::DriveIdentity {
    drive_identity::DriveIdentity {
        serial: serial.map(str::to_string),
        vendor: Some("HP".to_string()),
        model: Some("Ultrium 6-SCSI".to_string()),
        firmware_rev: Some("35GD".to_string()),
    }
}

/// A volume row plus one slice at position 4, and a MemStore holding
/// a complete v2 tape that claims to be `on_tape_label`.
///
/// When the two labels differ, this is the wrong cartridge in the
/// drive — the whole point.
pub(in crate::volume) fn wrong_tape(
    conn: &Connection,
    catalog_label: &str,
    on_tape_label: &str,
    unit: &str,
) -> MemStore {
    let data = b"contact fixture slice bytes, repeated. ".repeat(4);
    seed_one_slice_fixture(conn, catalog_label, unit, 4, &data, "completed", "staged");
    mem_store_v2_tape(on_tape_label, &data, &data)
}

pub(in crate::volume) fn volume_id(conn: &Connection, label: &str) -> i64 {
    conn.query_row(
        "SELECT id FROM volumes WHERE label = ?1",
        params![label],
        |r| r.get(0),
    )
    .unwrap()
}

/// A config whose one backend claims [`TEST_DEVICE`], so the
/// post-command reading resolves a drive (the default [`site`] has
/// none — the DR shape — and so takes no reading).
pub(in crate::volume) fn swept_config(staging: &std::path::Path) -> Config {
    let mut config = Config::default();
    config.staging.directory = staging.to_string_lossy().into_owned();
    config.backends.lto.push(crate::config::LtoBackendConfig {
        name: "lto0".to_string(),
        device_tape: TEST_DEVICE.to_string(),
        device_sg: "/nonexistent/tapectl-contact-test-sg".to_string(),
        generation: "LTO-6".to_string(),
        capacity_override: None,
        fill_ceiling: 0.95,
        enospc_buffer: "1GiB".to_string(),
        post_warning_bytes: None,
    });
    config
}
/// The `requires` fence fixtures (issue #476) the verify and recovery
/// tests share: a loaded tape whose File 0 states a `requires` line, and
/// the ways File 0 fails to identify it.
pub(in crate::volume) mod requires_fence {
    use super::*;
    use std::path::Path;

    use crate::tape::fake::{FakeTape, Op};
    use crate::volume::format::rewrite_file0;

    /// How a File 0 states what it requires (ADR-0012 item 336): one
    /// feature, which this tapectl knows.
    pub(in crate::volume) const STATED: &str = "\nrequires = [\"mlkem768x25519\"]\n";

    /// [`loaded_fixture`] with File 0's `requires` line replaced by `to`
    /// (`STATED` leaves the tape as written — the positive control, which
    /// also proves the fixture states `requires = ["mlkem768x25519"]`,
    /// item 336).
    pub(in crate::volume) fn fixture(label: &str, to: &str) -> (Connection, i64, FakeTape) {
        let (conn, volume_id, fake) = loaded_fixture(label);
        let old = fake.state().files[0].clone();
        fake.state().files[0] = rewrite_file0(&old, STATED, to);
        (conn, volume_id, fake)
    }

    /// How File 0 fails to identify the tape in the verify tests.
    #[derive(Debug, Clone, Copy)]
    pub(in crate::volume) enum File0Fails {
        /// It reads, and does not parse (DI-2's damaged File 0).
        Damaged,
        /// Its read fails.
        Unreadable,
    }

    const DAMAGED_FILE0: &str = "\nrequires = [\"mlkem768x25519\"]\n!! damaged !!\n";

    pub(in crate::volume) fn fail_file0(fake: &FakeTape, how: File0Fails) {
        match how {
            File0Fails::Damaged => {
                let old = fake.state().files[0].clone();
                fake.state().files[0] = rewrite_file0(&old, STATED, DAMAGED_FILE0);
            }
            File0Fails::Unreadable => fake.state().unreadable.push(0),
        }
    }

    pub(in crate::volume) const UNKNOWN: &str = "\nrequires = [\"unknown-feature\"]\n";

    /// The refusal `check_id_thunk_readable` gives the File 0 now on the tape.
    fn expected_refusal(fake: &FakeTape) -> String {
        let file0 = fake.state().files[0].clone();
        crate::volume::format::check_id_thunk_readable(&String::from_utf8_lossy(&file0))
            .expect_err("the fixture's File 0 is fenced")
            .to_string()
    }

    pub(in crate::volume) fn assert_refusal(err: &str, fake: &FakeTape) {
        assert!(err.contains("\"unknown-feature\""), "{err}");
        assert!(err.contains("newer tapectl"), "{err}");
        assert_eq!(err, expected_refusal(fake), "the text raw and rebuild give");
    }

    /// File 0 was read, once, and nothing else was: no front index, no
    /// slice, no seal.
    pub(in crate::volume) fn assert_only_file0_was_read(fake: &FakeTape) {
        let ops = fake.ops();
        assert_eq!(
            ops.iter().filter(|o| **o == Op::ReadHead(0)).count(),
            1,
            "File 0, once: {ops:?}"
        );
        assert!(
            ops.iter()
                .all(|o| matches!(o, Op::Rewind | Op::ReadHead(0))),
            "the tape was asked for more than File 0: {ops:?}"
        );
    }

    pub(in crate::volume) fn config_with_staging(dir: &Path) -> Config {
        let mut config = Config::default();
        config.staging.directory = dir.to_string_lossy().into_owned();
        config
    }
}
