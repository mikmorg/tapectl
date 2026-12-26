//! The span proofs (#478, tapectl 1.7.0): ADR-0012 items 93, 94, 127-131 and
//! 144, and item 136's proofs as far as a medium in memory can show them,
//! across the pieces different builds made (the planner, confirm, the
//! per-slice release, restore and rebuild). The mhvtl gate's span leg proves
//! the rest with a tape and the real `age` (item 136; RESTORE.sh's modes are
//! the gate's, item 70).
//!
//! Everything is real but the drive. The tenants, their keys and the escrow
//! recipient are made as `tapectl init` and `tenant add` make them; each unit
//! is a folder of files registered by `unit init`, its policy edited in its
//! dotfile as an operator edits it; `snapshot create` and `stage create` run
//! the real tar and age. Each cartridge is registered and each volume made by
//! the real `volume init` over a [`MemStore`], and each tape is written by the
//! real `volume write` ([`write::volume_write`] over
//! [`write::WriteDrive::over`]), followed by the release the CLI runs after it. The drive's
//! early warning is MemStore's own ([`MemStore::with_early_warning_after`]),
//! armed where a test puts it ([`Warn`]). No catalog row is made by hand.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::cli::cartridge::CartridgeCommands;
use crate::config::{Config, LtoBackendConfig, TapectlPaths};
use crate::error::Result;
use crate::staging::post_seal::{AfterSeal, StagingRelease};
use crate::store::{MemStore, Store};
use crate::tape::contact::{ContactSite, Medium, Operation};
use crate::volume::format::ParsedIndexEntry;
use crate::volume::recorded::{self, RecordedRange};
use crate::volume::restore::repair_tests::tests::{Reply, TestBay};
use crate::volume::restore::{RestoreOptions, RestoreReport, RestoreTarget};
use crate::volume::write;

/// The tape's block size: small, so a fixture's slices are a few blocks.
const BS: usize = 4096;
/// The drive: a path no device is at, so every fact check that reads the
/// hardware finds nothing and the injected store is the medium.
const DEVICE: &str = "/nonexistent/tapectl-span-proofs-nst";
const DEVICE_SG: &str = "/nonexistent/tapectl-span-proofs-sg";
const BACKEND: &str = "lto6span";

/// The tenants, named so that no name is a word a tape could hold by chance
/// (the isolation scan looks for each).
const OPERATOR: &str = "quince-operator-main";
const TENANT_ONE: &str = "persimmon-tenant-one";
const TENANT_TWO: &str = "persimmon-tenant-two";

/// Deterministic incompressible bytes, so tar's output is the input's size.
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

/// One unit's files: `(name, bytes)`, each name prefixed by the unit's tag.
type Files = Vec<(String, Vec<u8>)>;

fn files(tag: &str, sizes: &[usize], seed: u32) -> Files {
    sizes
        .iter()
        .enumerate()
        .map(|(i, &len)| {
            (
                format!("{tag}-part-{:04}.bin", i + 1),
                noise(len, seed + i as u32 * 7919),
            )
        })
        .collect()
}

/// When the drive's early warning comes on a write.
#[derive(Debug, Clone, Copy)]
enum Warn {
    /// Never: the tape seals full.
    Never,
    /// One byte into tape file of `unit`'s slice `n`, wherever the plan
    /// puts it (looked up in the plan's `write_positions` when the session
    /// starts writing): its first block reaches the warning.
    InSlice(&'static str, i64),
    /// After this many bytes on the medium: where the cartridge's nominal
    /// capacity ends, the estimate item 94 plans by.
    AtBytes(u64),
}

/// `m`'s files on a fresh medium whose early warning is after `at` bytes.
fn rearmed(m: MemStore, at: u64) -> MemStore {
    let mut armed = MemStore::new(BS).with_early_warning_after(at);
    armed.files = m.files;
    armed.syncs = m.syncs;
    armed
}

/// The drive a write sees: the volume's medium, its early warning armed as
/// [`Warn`] says.
struct Drive<'c> {
    medium: MemStore,
    conn: &'c Connection,
    label: String,
    warn: Warn,
}

impl<'c> Drive<'c> {
    fn new(conn: &'c Connection, label: &str, medium: MemStore, warn: Warn) -> Self {
        let medium = match warn {
            Warn::AtBytes(at) => rearmed(medium, at),
            _ => medium,
        };
        Drive {
            medium,
            conn,
            label: label.to_string(),
            warn,
        }
    }
}

impl Store for Drive<'_> {
    crate::delegate_store!(medium: capacity, early_warning, read_file, reposition_for_resume, reposition_at_most, blank_at_bot, eod_at_or_before, files_on_medium);
    fn execute(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64> {
        if let Warn::InSlice(unit, n) = self.warn {
            let at = planned_position(self.conn, &self.label, unit, n);
            if at == Some(self.medium.files.len() as i64) {
                let before = self
                    .medium
                    .files
                    .iter()
                    .map(|f| f.len() as u64)
                    .sum::<u64>();
                let medium = std::mem::replace(&mut self.medium, MemStore::new(BS));
                self.medium = rearmed(medium, before + 1);
                self.warn = Warn::Never;
            }
        }
        self.medium.execute(src, len, sync)
    }
}

/// A medium's recorded files on a fresh store (for a restore or a rebuild,
/// which read and never write).
fn copy_of(m: &MemStore) -> MemStore {
    let mut copy = MemStore::new(BS);
    copy.files = m.files.clone();
    copy.syncs = m.syncs.clone();
    copy
}

/// A tapectl home with its operator, two tenants and the escrow recipient,
/// a drive that declares `post_warning_bytes` (a span needs it, item 123),
/// and the volumes made in it, each medium as its last contact left it.
struct Home {
    conn: Connection,
    paths: TapectlPaths,
    config: Config,
    sources: PathBuf,
    tapes: BTreeMap<String, MemStore>,
    escrow_public: String,
    /// The files each unit was made of, by unit name.
    units: BTreeMap<String, Files>,
    _tmp: TempDir,
}

impl Home {
    /// `capacity`: the drive's `capacity_override` (a virtual drive's small
    /// cartridges), or `None` for LTO-6's own. `slice_size` is `[defaults]`.
    fn new(capacity: Option<&str>, min_copies: i32, slice_size: &str) -> Home {
        let tmp = TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        let staging = tmp.path().join("staging");
        let sources = tmp.path().join("sources");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&sources).unwrap();

        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config.defaults.slice_size = slice_size.to_string();
        config.defaults.min_copies = min_copies;
        config.backends.lto.push(LtoBackendConfig {
            name: BACKEND.into(),
            device_tape: DEVICE.into(),
            device_sg: DEVICE_SG.into(),
            generation: "LTO-6".into(),
            capacity_override: capacity.map(str::to_string),
            fill_ceiling: crate::config::DEFAULT_FILL_CEILING,
            enospc_buffer: "0".into(),
            post_warning_bytes: Some("64M".into()),
        });

        crate::tenant::add_tenant(&conn, &paths, OPERATOR, None, true).unwrap();
        for tenant in [TENANT_ONE, TENANT_TWO] {
            crate::tenant::add_tenant(&conn, &paths, tenant, None, false).unwrap();
        }
        let escrow = crate::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();
        Home {
            conn,
            paths,
            config,
            sources,
            tapes: BTreeMap::new(),
            escrow_public: escrow.keypair.public_key,
            units: BTreeMap::new(),
            _tmp: tmp,
        }
    }

    /// `unit init` of a folder of `files` for `tenant`.
    fn unit(&mut self, tenant: &str, name: &str, files: Files) {
        self.unit_in(tenant, name, files, None);
    }

    /// [`Self::unit`], in archive set `archive_set` when given.
    fn unit_in(&mut self, tenant: &str, name: &str, files: Files, archive_set: Option<&str>) {
        let dir = self.sources.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (file, bytes) in &files {
            fs::write(dir.join(file), bytes).unwrap();
        }
        crate::unit::init_unit_with_config(
            &self.conn,
            &self.config,
            dir.to_str().unwrap(),
            tenant,
            Some(name),
            &[],
            archive_set,
        )
        .unwrap();
        self.units.insert(name.to_string(), files);
    }

    /// `snapshot create` then `stage create` of `unit`: its stage set.
    fn stage(&self, unit: &str) -> i64 {
        let snapshot = crate::staging::snapshot_create(&self.conn, unit, &self.config).unwrap();
        crate::staging::stage_create(&self.conn, &self.paths, &self.config, snapshot, true)
            .unwrap_or_else(|e| panic!("stage create {unit}: {e}"))
    }

    /// `cartridge register` of a blank LTO-6 cartridge, then `volume init`
    /// of `label` on it (`--cartridge`: no chip serial can be read here).
    fn volume(&mut self, label: &str) {
        let barcode = format!("{label}-STK");
        crate::cli::cartridge::run(
            &self.conn,
            &self.config,
            &CartridgeCommands::Register {
                barcode: barcode.clone(),
                generation: "LTO-6".into(),
                capacity: None,
                serial: None,
                notes: None,
            },
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .unwrap();
        let mut medium = MemStore::new(BS);
        write::volume_init(
            &self.conn,
            &self.config,
            write::InitRequest {
                label,
                flags: write::WriteFlags::default(),
                generation: None,
                cartridge: write::CartridgeNaming {
                    cartridge: Some(&barcode),
                    barcode: None,
                },
            },
            write::WriteDrive::over(DEVICE, BS, &mut medium),
        )
        .unwrap_or_else(|e| panic!("volume init {label}: {e}"));
        self.tapes.insert(label.to_string(), medium);
    }

    /// `volume write` of `label` with the drive's early warning as `warn`,
    /// then the staging release `volume write` runs after a write that
    /// stood.
    fn write(&mut self, label: &str, warn: Warn) -> StagingRelease {
        self.try_write(label, warn)
            .unwrap_or_else(|e| panic!("volume write {label}: {e}"))
    }

    fn try_write(&mut self, label: &str, warn: Warn) -> Result<StagingRelease> {
        let medium = self.tapes.remove(label).expect("the volume was made");
        let mut drive = Drive::new(&self.conn, label, medium, warn);
        let r = write::volume_write(
            &self.conn,
            &self.paths,
            &self.config,
            write::WriteRequest::new(
                label,
                write::WriteFlags {
                    force: false,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    full_confirm: false,
                    assume_yes: true,
                },
            ),
            write::WriteDrive::over(DEVICE, BS, &mut drive),
        );
        self.tapes.insert(label.to_string(), drive.medium);
        r?;
        Ok(crate::staging::post_seal::follow(
            &self.conn,
            &self.config,
            label,
            AfterSeal::keeping(false),
        )
        .release)
    }

    fn files(&self, label: &str) -> &[Vec<u8>] {
        &self.tapes[label].files
    }

    /// The operator's identities, as `catalog rebuild --key` reads them.
    fn operator_identities(&self) -> Vec<crate::crypto::identity::AnyIdentity> {
        let ids =
            crate::crypto::keys::load_tenant_identities(&self.conn, &self.paths.keys_dir, OPERATOR)
                .unwrap()
                .identities;
        assert!(!ids.is_empty(), "the operator has a key");
        ids
    }
}

// ── catalog reads ──

/// Where the plan put `unit`'s slice `n` on `label`, once it is planned.
fn planned_position(conn: &Connection, label: &str, unit: &str, n: i64) -> Option<i64> {
    conn.query_row(
        "SELECT CAST(wp.position AS INTEGER) FROM write_positions wp
           JOIN writes w ON w.id = wp.write_id
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_slices sl ON sl.id = wp.stage_slice_id
           JOIN snapshots s ON s.id = w.snapshot_id
           JOIN units u ON u.id = s.unit_id
          WHERE v.label = ?1 AND u.name = ?2 AND sl.slice_number = ?3",
        params![label, unit, n],
        |r| r.get(0),
    )
    .ok()
}

fn position_of(conn: &Connection, label: &str, unit: &str, n: i64) -> i64 {
    planned_position(conn, label, unit, n)
        .unwrap_or_else(|| panic!("{unit} slice {n} is not planned on {label}"))
}

/// `(unit, writes.status)` of the volume, by unit name.
fn writes_of(conn: &Connection, label: &str) -> Vec<(String, String)> {
    conn.prepare(
        "SELECT u.name, w.status FROM writes w
           JOIN volumes v ON v.id = w.volume_id
           JOIN snapshots s ON s.id = w.snapshot_id
           JOIN units u ON u.id = s.unit_id
          WHERE v.label = ?1 ORDER BY u.name",
    )
    .unwrap()
    .query_map(params![label], |r| Ok((r.get(0)?, r.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn rows(want: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = want
        .iter()
        .map(|(u, s)| (u.to_string(), s.to_string()))
        .collect();
    v.sort();
    v
}

fn stage_set_of(conn: &Connection, unit: &str) -> i64 {
    conn.query_row(
        "SELECT ss.id FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
           JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
        params![unit],
        |r| r.get(0),
    )
    .unwrap()
}

fn stage_set_status(conn: &Connection, unit: &str) -> String {
    conn.query_row(
        "SELECT status FROM stage_sets WHERE id = ?1",
        params![stage_set_of(conn, unit)],
        |r| r.get(0),
    )
    .unwrap()
}

fn snapshot_status(conn: &Connection, unit: &str) -> String {
    conn.query_row(
        "SELECT s.status FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
        params![unit],
        |r| r.get(0),
    )
    .unwrap()
}

fn num_slices(conn: &Connection, unit: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM stage_slices WHERE stage_set_id = ?1",
        params![stage_set_of(conn, unit)],
        |r| r.get(0),
    )
    .unwrap()
}

/// Each slice's copies, in slice order (item 127).
fn slice_copies(conn: &Connection, unit: &str) -> Vec<i64> {
    crate::policy::coverage::slice_copies(conn, stage_set_of(conn, unit))
        .unwrap()
        .into_iter()
        .map(|s| s.copies)
        .collect()
}

/// The unit's copies as `audit` counts a unit's current versions.
fn unit_copies(conn: &Connection, unit: &str) -> i64 {
    let id: i64 = conn
        .query_row("SELECT id FROM units WHERE name = ?1", [unit], |r| r.get(0))
        .unwrap();
    conn.query_row(
        &format!(
            "SELECT {}",
            crate::policy::coverage::copy_count_expr(
                &crate::policy::coverage::CoverageQuery::current_unit("?1")
            )
        ),
        [id],
        |r| r.get(0),
    )
    .unwrap()
}

/// The slices of `unit` whose staged file was released (item 129): the
/// release recorded, the path cleared and the file gone, all three together.
fn released_slices(conn: &Connection, unit: &str) -> Vec<i64> {
    let rows: Vec<(i64, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT slice_number, released_at, staging_path
               FROM stage_slices WHERE stage_set_id = ?1 ORDER BY slice_number",
        )
        .unwrap()
        .query_map(params![stage_set_of(conn, unit)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut released = Vec::new();
    for (n, released_at, path) in rows {
        match (released_at, path) {
            (Some(_), None) => released.push(n),
            (None, Some(p)) => assert!(
                Path::new(&p).exists(),
                "{unit} slice {n} is kept, so its staged file is there: {p}"
            ),
            (released_at, path) => {
                panic!("{unit} slice {n}: released_at {released_at:?} with staging_path {path:?}")
            }
        }
    }
    released
}

/// File 0's `requires` line, as the tape holds it.
fn requires_line(files: &[Vec<u8>]) -> String {
    String::from_utf8_lossy(&files[0])
        .lines()
        .find(|l| l.starts_with("requires = "))
        .expect("File 0 states requires")
        .to_string()
}

/// A tape's front index (File 3), from its recorded bytes.
fn front_index(files: &[Vec<u8>]) -> Vec<ParsedIndexEntry> {
    let raw = crate::volume::format::without_nul_padding(&files[3]);
    crate::volume::format::parse_front_index(&String::from_utf8_lossy(raw)).unwrap()
}

fn range(unit: &str, first_slice: i64, last_slice: i64) -> RecordedRange {
    RecordedRange {
        unit: unit.into(),
        version: 1,
        first_slice,
        last_slice,
    }
}

/// The volume's `(sealed, ended_after)`.
fn sealing(conn: &Connection, label: &str) -> (bool, Option<i64>) {
    conn.query_row(
        "SELECT sealed_at IS NOT NULL, ended_after FROM volumes WHERE label = ?1",
        params![label],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

// ── item 93: two copies over three tapes ──

const A93: &str = "kumquat-whole-alpha";
// Named so that it sorts after the whole units: the queue takes the units in
// name order (item 288), and item 93's layout has the set that spans last.
const B93: &str = "kumquat-zspan-bravo";
const C93: &str = "kumquat-whole-charlie";
const T93: [&str; 3] = ["SPN93-T1", "SPN93-T2", "SPN93-T3"];

/// Item 93's catalog: `a` and `c` whole, `b` spannable in three slices, at a
/// copy target of 2, three blank volumes; nothing written yet.
fn home_93() -> Home {
    let mut h = Home::new(None, 2, "64K");
    h.unit(TENANT_ONE, A93, files("alpha-ledger", &[20_000], 1));
    h.unit(
        TENANT_ONE,
        B93,
        files("bravo-reel", &[50_000, 50_000, 50_000], 2),
    );
    h.unit(TENANT_TWO, C93, files("charlie-notes", &[20_000], 3));
    for unit in [A93, B93, C93] {
        h.stage(unit);
    }
    assert_eq!(num_slices(&h.conn, A93), 1);
    assert_eq!(num_slices(&h.conn, B93), 3, "b is three slices");
    assert_eq!(num_slices(&h.conn, C93), 1);
    for label in T93 {
        h.volume(label);
    }
    h
}

/// THE item 93 proof, from the real write: two copies of a spannable `b`
/// over three tapes. Tape 1 holds the whole units first and `b` last, and
/// the early warning inside `b`'s slice 2 ends its range at 1-2. Tape 2
/// begins with `b`'s owed run, the whole set, and holds it whole. Tape 3
/// begins with the owed run 3-3 and seals full. The rows are `range`,
/// `completed`, `range`; every slice is on two volumes; the version is
/// `current` once one sealed volume set holds every slice (item 128); and
/// staging is released slice by slice as each slice meets the floor (item
/// 129), the whole units' sets as each meets it.
#[test]
fn item_93_two_copies_over_three_tapes_are_range_completed_range() {
    let mut h = home_93();

    // Tape 1: a and c whole first, b last; the warning one byte into b's
    // slice 2 ends the tape after it.
    let release = h.write(T93[0], Warn::InSlice(B93, 2));
    let c = &h.conn;
    let a1 = position_of(c, T93[0], A93, 1);
    let c1 = position_of(c, T93[0], C93, 1);
    let b1 = position_of(c, T93[0], B93, 1);
    assert_eq!(
        [c1, b1],
        [a1 + 1, a1 + 2],
        "whole units first, the spannable set last (item 83)"
    );
    assert_eq!(
        sealing(c, T93[0]),
        (true, Some(b1 + 1)),
        "ended after slice 2"
    );
    assert_eq!(
        writes_of(c, T93[0]),
        rows(&[(A93, "completed"), (B93, "range"), (C93, "completed")])
    );
    assert_eq!(
        requires_line(h.files(T93[0])),
        "requires = [\"mlkem768x25519\"]"
    );
    assert_eq!(
        recorded::recorded_ranges(c, T93[0]).unwrap(),
        [range(B93, 1, 2)]
    );
    assert_eq!(
        snapshot_status(c, B93),
        "staged",
        "a range alone (item 128)"
    );
    assert_eq!(slice_copies(c, B93), [1, 1, 0]);
    assert_eq!(unit_copies(c, B93), 0, "a range is not a copy on its own");
    assert!(
        matches!(release, StagingRelease::Retained { .. }),
        "{release:?}"
    );
    assert!(
        released_slices(c, B93).is_empty(),
        "no slice has two copies"
    );
    for unit in [A93, B93, C93] {
        assert_eq!(stage_set_status(c, unit), "staged", "{unit}");
    }

    // Tape 2: b's owed run is the whole set (1-2 owe one copy, 3 two), first.
    let release = h.write(T93[1], Warn::Never);
    let c = &h.conn;
    let first = position_of(c, T93[1], B93, 1);
    assert!(
        first < position_of(c, T93[1], A93, 1) && first < position_of(c, T93[1], C93, 1),
        "the owed run first (item 122)"
    );
    assert_eq!(sealing(c, T93[1]), (true, None), "a full seal");
    assert_eq!(
        writes_of(c, T93[1]),
        rows(&[(A93, "completed"), (B93, "completed"), (C93, "completed")])
    );
    assert!(recorded::recorded_ranges(c, T93[1]).unwrap().is_empty());
    assert_eq!(
        snapshot_status(c, B93),
        "current",
        "tape 2 holds every slice on a sealed volume (item 128)"
    );
    assert_eq!(slice_copies(c, B93), [2, 2, 1]);
    assert_eq!(unit_copies(c, B93), 1, "tape 2's whole copy");
    // The release: a and c have their two copies; b's slices 1 and 2 have
    // theirs and are released, slice 3 is kept (item 129).
    assert!(
        matches!(release, StagingRelease::Released(..)),
        "{release:?}"
    );
    assert_eq!(stage_set_status(c, A93), "cleaned");
    assert_eq!(stage_set_status(c, C93), "cleaned");
    assert_eq!(stage_set_status(c, B93), "staged");
    assert_eq!(released_slices(c, B93), [1, 2]);

    // Tape 3: the owed run 3-3, first and alone; a full seal, still a range.
    h.write(T93[2], Warn::Never);
    let c = &h.conn;
    assert_eq!(sealing(c, T93[2]), (true, None));
    assert_eq!(writes_of(c, T93[2]), rows(&[(B93, "range")]));
    assert_eq!(
        recorded::recorded_ranges(c, T93[2]).unwrap(),
        [range(B93, 3, 3)]
    );
    assert_eq!(
        slice_copies(c, B93),
        [2, 2, 2],
        "every slice on two volumes"
    );
    assert_eq!(unit_copies(c, B93), 2, "item 127: the least-covered slice");
    assert_eq!(snapshot_status(c, B93), "current");
    assert_eq!(released_slices(c, B93), [1, 2, 3]);
    let keep = recorded::keep_together(c, T93[2]).unwrap();
    let tapes: Vec<&str> = keep[0].tapes.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(
        (keep.len(), tapes),
        (1, vec![T93[0], T93[2]]),
        "tapes 1 and 3 are one copy (item 134)"
    );
    for (label, holds) in [(T93[0], [1, 2]), (T93[2], [3, 3])] {
        assert_eq!(
            requires_line(h.files(label)),
            "requires = [\"mlkem768x25519\"]",
            "{label} holds {holds:?}"
        );
    }
}

// ── item 94: a spannable set larger than one tape, over three tapes ──

const W94: &str = "medlar-whole-waiting";
const S94: &str = "medlar-span-sequoia";
const T94: [&str; 3] = ["SPN94-T1", "SPN94-T2", "SPN94-T3"];
/// The cartridges' nominal capacity, the drive's `capacity_override` (a
/// virtual drive's small cartridges): about 2 MB past a tape's own files.
/// Each tape's early warning comes AT it, the plan's own estimate (X11), or
/// sooner: item 147 makes that the proofs' premise, where 1.7.0's needed it
/// past nominal to fit `W` after the span's tail. The figure also puts tape
/// 1's warning about three blocks into `S`'s slice 16 at nominal and about
/// three blocks before slice 15 ends at 1% sooner, so the 1% proof moves a
/// cut; its positive control says so if the tape's own files ever grow. They
/// grew by five blocks with 1.8.0's RESTORE.sh (#498, ADR-0012 items 181, 182
/// and 184), and the figure by the same 20,480 bytes, which keeps every cut
/// where it was. With staging on tar (T4.5) `S`'s slices hold whole members
/// (its dotfile alone in slice 1, each file a run of 128K slices), so the
/// figure is three blocks into tape 1's slice 17 at nominal and about three
/// and a half blocks before slice 16 ends at 1% sooner. Layout 3's envelopes
/// carry each staging's file table and id map (T4.6, §1.4, §1.6): the tape's
/// own files grew by four blocks (720,896 bytes before `S`'s slice 1), and
/// the figure by the same 16,384 bytes. Layout 3's RESTORE.sh (T4.10, a new
/// script in the tree) is far smaller than 1.8.0's: the tape's own files
/// shrank, and the figure by the same 245,760 bytes. Since T4.11
/// the figure is computed from File 2's size in blocks (RESTORE.sh alone,
/// `build.rs`), so a change to the script moves it by exactly what the tape's
/// own files moved and every cut stays where it was. Layout 3's File 1 and
/// RECOVERY.md (T4.13) moved the bytes before `S`'s slice 1 from 552,960 to
/// 585,728, and the figure by the same 32,768. The unit's root is a member
/// (ADR-0012 item 306, #594): the file table of each staging gained a row and
/// slice 1 a folder's header and extension header, which pushed every cut
/// earlier by four blocks, and the figure moved by the same 16,384 bytes.
/// Item 336 (step 2b) seals everything to post-quantum recipients, whose age
/// stanza is 1,557 bytes against X25519's 98: measured, the tape's own files
/// before `S`'s slice 1 grew to 704,512 bytes (the envelopes), and each of
/// `S`'s full 128K slices to 34 blocks, so slice 16 ends at 2,789,376 bytes.
/// The figure moved by 110,592 bytes (27 blocks) to 2,801,664: three blocks
/// into slice 17 at nominal, and at 1% sooner (2,773,648) 3.8 blocks before
/// slice 16 ends, the placement the proofs had. Item 336's step 7a added to
/// RECOVERY.md an entry for an age older than 1.3 ("unknown identity type"),
/// and each of the four envelopes before `S`'s slice 1 grew by a block:
/// measured, the files before slice 1 grew from 708,608 to 724,992 bytes and
/// slice 16 now ends at 2,809,856, so the figure moved by the same 16,384
/// bytes: three blocks into slice 17 at nominal and 3.9 blocks before slice 16
/// ends at 1% sooner, as before. With 2.5.0, whose MANIFEST and operator
/// `catalog.db` carry when each version was taken, what it left out and how it
/// was staged, the files before slice 1 are 860,160 bytes: 32,768 more than at
/// the last measurement beside RESTORE.sh's own growth, not all of it those
/// facts'. Slice 16 ended at 2,945,024, so the figure moved by the same 32,768
/// bytes. Since 2.5.0's reread a staging also records the keys whose files
/// opened its slices (`decrypt_proof`), which `catalog.db` carries: measured,
/// the files before slice 1 grew to 876,544 bytes, 16,384 more, and slice 16
/// ends at 2,961,408, so the figure moved by the same 16,384 bytes: three
/// blocks into slice 17 at nominal and 4.3 blocks before slice 16 ends at 1%
/// sooner. 2,658,304 bytes is the rest of the figure: a change to any other
/// file before `S`'s slice 1 still moves it by hand, as above.
const CAP94: u64 = 2_658_304 + RESTORE_SH_BLOCKS * BS as u64;
/// File 2's size in blocks: RESTORE.sh, padded to the block.
const RESTORE_SH_BLOCKS: u64 = (crate::volume::heir::RESTORE_SH.len() as u64).div_ceil(BS as u64);

/// Item 94's catalog at a copy target of 1: `W` whole (under half a tape)
/// staged first, so 1.6.0's order would put it first, then `S`, which may
/// span and is about 2.4 tapes; three blank volumes. `S` and `W` together
/// fit three tapes with room to spare, so the late start 1.7.0 computed
/// would have put `W` before `S` on tape 1; item 147 does not.
fn home_94() -> Home {
    let mut h = Home::new(Some(&CAP94.to_string()), 1, "128K");
    h.unit(
        TENANT_TWO,
        W94,
        files("waiting-ledger", &[380_000, 380_000], 21),
    );
    h.unit(TENANT_ONE, S94, files("sequoia-reel", &[775_000; 6], 22));
    h.stage(W94);
    h.stage(S94);
    for label in T94 {
        h.volume(label);
    }
    h
}

/// The block-padded bytes of `unit`'s slices: its size to the plan.
fn padded_bytes(conn: &Connection, unit: &str) -> u64 {
    let sizes: Vec<i64> = conn
        .prepare("SELECT encrypted_bytes FROM stage_slices WHERE stage_set_id = ?1")
        .unwrap()
        .query_map(params![stage_set_of(conn, unit)], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    sizes
        .iter()
        .map(|&b| (b as u64).div_ceil(BS as u64) * BS as u64)
        .sum()
}

/// `(first slice, last slice, first position)` of `unit`'s written slices
/// on `label`.
fn written_run(conn: &Connection, label: &str, unit: &str) -> (i64, i64, i64) {
    conn.query_row(
        "SELECT MIN(sl.slice_number), MAX(sl.slice_number), MIN(CAST(wp.position AS INTEGER))
           FROM write_positions wp
           JOIN writes w ON w.id = wp.write_id
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_slices sl ON sl.id = wp.stage_slice_id
           JOIN snapshots s ON s.id = w.snapshot_id
           JOIN units u ON u.id = s.unit_id
          WHERE v.label = ?1 AND u.name = ?2 AND wp.status = 'written'",
        params![label, unit],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

/// The bytes on `label`'s medium, its seal included.
fn tape_bytes(h: &Home, label: &str) -> u64 {
    h.files(label).iter().map(|f| f.len() as u64).sum()
}

/// The labels of the tapes holding a range of `unit` that `label` completes,
/// in slice order (item 134's "keep these together").
fn span_tapes(conn: &Connection, label: &str) -> Vec<String> {
    let keep = recorded::keep_together(conn, label).unwrap();
    assert_eq!(keep.len(), 1, "one whole copy across tapes: {keep:?}");
    keep[0].tapes.iter().map(|t| t.label.clone()).collect()
}

/// THE item 94 proof, from the real write, with item 147's start and each
/// tape's early warning AT the nominal capacity, the plan's own estimate
/// (X11). `S` is larger than one tape and allows spanning, so `stage
/// create` admits it. On tape 1 it starts right after the owed runs (there
/// are none: right after the tape's own files), ahead of the whole unit `W`
/// that 1.6.0's order puts first, and from there it touches three tapes,
/// the fewest. Behind `W` it would touch three as well, so 1.7.0's late
/// start put `W` first here; item 147 starts `S` first all the same, and
/// `W` waits, staged and named. Tape 2 is the owed run, to its warning; `W`
/// still waits. Tape 3 is the rest of `S`, then `W` after its tail within
/// item 113's bound (item 123), and seals full. The three ranges join end
/// to end, every slice has its one copy, the version is `current` only once
/// tape 3 seals (item 128), and each tape's slices are released after it
/// (item 129).
#[test]
fn item_94_a_set_larger_than_one_tape_starts_first_and_the_unit_it_displaces_follows_its_tail() {
    let mut h = home_94();
    let n = num_slices(&h.conn, S94);
    let s_bytes = padded_bytes(&h.conn, S94);
    let w_bytes = padded_bytes(&h.conn, W94);
    assert!(s_bytes > CAP94, "S is larger than one tape: {s_bytes}");

    // Tape 1: S first, W waits.
    h.write(T94[0], Warn::AtBytes(CAP94));
    let c = &h.conn;
    assert_eq!(writes_of(c, T94[0]), rows(&[(S94, "range")]));
    let (first, k1, s1) = written_run(c, T94[0], S94);
    assert_eq!(first, 1);
    assert!(sealing(c, T94[0]).1.is_some(), "the warning ended tape 1");
    let fixed: u64 = h.files(T94[0])[..s1 as usize]
        .iter()
        .map(|f| f.len() as u64)
        .sum();
    assert!(
        front_index(h.files(T94[0]))[s1 as usize - 1].type_label != "data_slice",
        "S's slice 1 is the tape's first data file"
    );
    assert_eq!(recorded::waiting_units(c, T94[0]).unwrap(), [W94]);
    assert_eq!(
        recorded::recorded_ending(c, T94[0]).unwrap().deferred_units,
        [W94]
    );
    assert_eq!(stage_set_status(c, W94), "staged");
    // The estimate (X11): each tape holds the bound less the tape's own
    // files. S is more than that, so it is item 94's set, and from where it
    // started it touches three tapes. So it would behind W: 1.7.0 put W
    // first here, and item 147 does not.
    let room = CAP94 - fixed;
    assert!(s_bytes > room, "larger than one tape by X11's estimate");
    let tapes_from = |start: u64| 1 + (s_bytes - (CAP94 - start)).div_ceil(room);
    assert_eq!(tapes_from(fixed), 3, "the fewest tapes");
    assert_eq!(
        tapes_from(fixed + w_bytes),
        3,
        "behind W it would touch three too: the case 1.7.0 and item 147 lay out differently"
    );
    assert_eq!(snapshot_status(c, S94), "staged");
    assert_eq!(released_slices(c, S94), (1..=k1).collect::<Vec<_>>());

    // Tape 2: the owed run, from K1+1, to the warning; W still waits.
    h.write(T94[1], Warn::AtBytes(CAP94));
    let c = &h.conn;
    assert_eq!(writes_of(c, T94[1]), rows(&[(S94, "range")]));
    let (first, k2, _) = written_run(c, T94[1], S94);
    assert_eq!(first, k1 + 1, "the owed run continues the range");
    assert!(k2 < n, "tape 2 ends inside S");
    assert_eq!(recorded::waiting_units(c, T94[1]).unwrap(), [W94]);
    assert_eq!(snapshot_status(c, S94), "staged", "item 128: not yet");
    assert_eq!(released_slices(c, S94), (1..=k2).collect::<Vec<_>>());

    // Tape 3: the rest of S, then W after its tail, within the bound; a full
    // seal, the warning never reached.
    h.write(T94[2], Warn::AtBytes(CAP94));
    let c = &h.conn;
    assert_eq!(sealing(c, T94[2]), (true, None));
    assert_eq!(
        writes_of(c, T94[2]),
        rows(&[(S94, "range"), (W94, "completed")])
    );
    let (first, last, _) = written_run(c, T94[2], S94);
    assert_eq!((first, last), (k2 + 1, n));
    assert!(
        position_of(c, T94[2], W94, 1) > position_of(c, T94[2], S94, n),
        "W after S's tail"
    );
    assert!(
        tape_bytes(&h, T94[2]) <= CAP94,
        "item 123: W keeps item 113's bound"
    );
    assert!(recorded::waiting_units(c, T94[2]).unwrap().is_empty());
    assert_eq!(
        recorded::recorded_ranges(c, T94[2]).unwrap(),
        [range(S94, k2 + 1, n)]
    );
    assert_eq!(slice_copies(c, S94), vec![1; n as usize]);
    assert_eq!(
        snapshot_status(c, S94),
        "current",
        "item 128: every slice sealed"
    );
    assert_eq!(unit_copies(c, S94), 1);
    assert_eq!(released_slices(c, S94), (1..=n).collect::<Vec<_>>());
    assert_eq!(stage_set_status(c, W94), "cleaned");
    assert_eq!(span_tapes(c, T94[2]), T94);
}

/// Item 147's reason, from the real write: each tape's early warning 1%
/// before the nominal capacity, as a worn cartridge's may come. The cuts
/// come sooner (the positive control: tape 1's range ends before it does at
/// nominal, and tape 3 takes more of `S`), yet the span touches the same
/// three tapes as at nominal. The slack item 147 leaves on the span's last
/// tape, where `W` follows its tail, takes the slices the early warnings
/// pushed there, and `W` still fits after them within item 113's bound.
/// 1.7.0's late start spent that slack on whole units before the set on its
/// first tape, so by X11's estimate an early warning could cost it a tape
/// (#492).
#[test]
fn item_94_a_warning_1_percent_before_nominal_costs_the_span_no_tape() {
    let at_nominal = written_94();
    let mut h = home_94();
    let n = num_slices(&h.conn, S94);
    for label in T94 {
        h.write(label, Warn::AtBytes(CAP94 - CAP94 / 100));
    }
    let c = &h.conn;

    let (_, k1, _) = written_run(c, T94[0], S94);
    let (_, k1_nominal, _) = written_run(&at_nominal.conn, T94[0], S94);
    assert!(
        k1 < k1_nominal,
        "positive control: the 1% warning must cut tape 1 sooner than the nominal one \
         (slice {k1}, at nominal {k1_nominal}); if not, CAP94 no longer moves a cut"
    );
    let (tail_from, _, _) = written_run(c, T94[2], S94);
    assert!(tail_from < written_run(&at_nominal.conn, T94[2], S94).0);

    // No more tapes than at nominal: the ranges join end to end over the
    // same three, and S ends on tape 3.
    let mut next = 1;
    for label in T94 {
        let (first, last, _) = written_run(c, label, S94);
        assert_eq!(first, next, "{label}: the range continues the one before");
        next = last + 1;
    }
    assert_eq!(next, n + 1, "S ends on tape 3");
    assert_eq!(span_tapes(c, T94[2]), span_tapes(&at_nominal.conn, T94[2]));
    assert_eq!(span_tapes(c, T94[2]), T94);
    assert_eq!(slice_copies(c, S94), vec![1; n as usize]);
    assert_eq!(snapshot_status(c, S94), "current");

    // W still follows S's tail on tape 3, within the bound.
    assert_eq!(sealing(c, T94[2]), (true, None));
    assert_eq!(
        writes_of(c, T94[2]),
        rows(&[(S94, "range"), (W94, "completed")])
    );
    assert!(position_of(c, T94[2], W94, 1) > position_of(c, T94[2], S94, n));
    assert!(tape_bytes(&h, T94[2]) <= CAP94);
}

// ── item 131: tapectl's restore across the cartridges ──

/// [`home_93`] with its three tapes written by item 93's layout.
fn written_93() -> Home {
    let mut h = home_93();
    h.write(T93[0], Warn::InSlice(B93, 2));
    h.write(T93[1], Warn::Never);
    h.write(T93[2], Warn::Never);
    h
}

/// [`home_94`] with its three tapes written, each tape's early warning at
/// the nominal capacity, [`CAP94`] (item 147).
fn written_94() -> Home {
    let mut h = home_94();
    for label in T94 {
        h.write(label, Warn::AtBytes(CAP94));
    }
    h
}

/// H1's scripted bay ([`TestBay`]) over copies of every medium of `h`, with
/// `start` in the drive and an operator who answers the prompts by `script`.
fn bay(h: &Home, start: &str, script: &[Reply]) -> TestBay {
    TestBay {
        carts: h
            .tapes
            .iter()
            .map(|(label, m)| (label.clone(), Box::new(copy_of(m)) as Box<dyn Store>))
            .collect(),
        open: Some(start.to_string()),
        physical: Some(start.to_string()),
        attended: true,
        script: script.iter().copied().collect(),
        asked: Vec::new(),
        releases: 0,
    }
}

fn restore_site(h: &Home) -> ContactSite<'_> {
    ContactSite::new(&h.config, Operation::RestoreUnit, DEVICE, Medium::NoBackend)
}

/// What a restore is of: the whole unit, or one file of it.
#[derive(Clone, Copy)]
enum What<'a> {
    Unit,
    File(&'a str),
}

/// `restore unit` / `restore file` of `unit` v1 into a fresh directory
/// through `bay`: `--from label`, or the loaded tape when `from` is `None`.
fn restore(
    h: &Home,
    unit: &str,
    what: What<'_>,
    from: Option<&str>,
    options: &RestoreOptions,
    bay: &mut TestBay,
) -> (Result<RestoreReport>, TempDir) {
    let dest = TempDir::new().unwrap();
    let dest_dir = dest.path().to_string_lossy().into_owned();
    let target = match what {
        What::Unit => RestoreTarget::Unit {
            dest_dir: &dest_dir,
        },
        What::File(file_path) => RestoreTarget::File {
            file_path,
            dest_dir: &dest_dir,
        },
    };
    let r = match from {
        Some(label) => crate::volume::restore::restore_unit_from_bay(
            &h.conn,
            &h.paths,
            &h.config,
            unit,
            label,
            1,
            target,
            options,
            bay,
            restore_site(h),
        ),
        None => crate::volume::restore::restore_unit_from_loaded_bay(
            &h.conn,
            &h.paths,
            &h.config,
            &crate::volume::restore::RestoreRequest {
                unit,
                target,
                from: None,
                version: None,
                options: options.clone(),
                dry_run: false,
            },
            bay,
            restore_site(h),
        ),
    };
    (r, dest)
}

/// Every file of `unit` is in `dest`, byte for byte.
fn assert_restored(h: &Home, unit: &str, dest: &Path) {
    for (file, bytes) in &h.units[unit] {
        assert!(
            fs::read(dest.join(file)).ok().as_ref() == Some(bytes),
            "{unit}: {file} is not restored byte for byte"
        );
    }
}

/// Item 131 on item 93's tapes, written by the real write: `restore unit`
/// from tape 1 reads its range and asks for the live whole copy on tape 2
/// for the rest (a whole copy first, not tape 3's range), by label; from
/// tape 2 alone it needs no other cartridge; `--from` tape 3, which does not
/// hold slice 1, is no longer refused (item 266: a restore may start on any
/// tape of a span): it asks for the whole copy on tape 2 and restores the
/// version whole, and answered "skip" (I do not have it) it restores the files
/// tape 3 holds whole and lists the rest. Every restored file is
/// byte-identical.
#[test]
fn item_131_restore_unit_crosses_the_written_cartridges() {
    let h = written_93();

    let mut b = bay(&h, T93[0], &[Reply::Load(T93[1])]);
    let (r, dest) = restore(
        &h,
        B93,
        What::Unit,
        Some(T93[0]),
        &RestoreOptions::default(),
        &mut b,
    );
    let report = r.unwrap_or_else(|e| panic!("from {}: {e}", T93[0]));
    assert_restored(&h, B93, dest.path());
    assert_eq!(report.slices, 3);
    assert_eq!(b.asked_labels(), [T93[1]], "the whole copy, by label");
    let prompt = &b.asked[0].1;
    assert!(
        prompt.contains("slice 3 is next") && prompt.contains(&format!("cartridge {}-STK", T93[1])),
        "{prompt}"
    );

    let mut b = bay(&h, T93[1], &[]);
    let (r, dest) = restore(
        &h,
        B93,
        What::Unit,
        Some(T93[1]),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("from {}: {e}", T93[1]));
    assert_restored(&h, B93, dest.path());
    assert!(b.asked.is_empty(), "tape 2 holds the version whole");

    // Item 266: tape 3 holds only the last slice. A restore started on it asks
    // for the cartridge that holds slice 1 (the whole copy), by label...
    let mut b = bay(&h, T93[2], &[Reply::Load(T93[1])]);
    let (r, dest) = restore(
        &h,
        B93,
        What::Unit,
        Some(T93[2]),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("from {}: {e}", T93[2]));
    assert_restored(&h, B93, dest.path());
    assert_eq!(b.asked_labels(), [T93[1]], "the whole copy, by label");

    // ...and "I do not have it" restores what tape 3 holds whole and lists the
    // rest: the files of the last slice are there and the others are named.
    let mut b = bay(&h, T93[2], &[Reply::Skip]);
    let (r, dest) = restore(
        &h,
        B93,
        What::Unit,
        Some(T93[2]),
        &RestoreOptions::default(),
        &mut b,
    );
    let err = r
        .expect_err("files that no cartridge given holds are listed")
        .to_string();
    assert!(err.contains("INCOMPLETE"), "{err}");
    let last = num_slices(&h.conn, B93) as u64;
    let rows = crate::db::stage_files::load(&h.conn, stage_set_of(&h.conn, B93)).unwrap();
    let on_tape_3: Vec<&str> = rows
        .iter()
        .filter(|r| r.slice == last && r.kind == crate::volume::filetable::Kind::File)
        .map(|r| r.path.as_str())
        .collect();
    assert!(!on_tape_3.is_empty(), "tape 3 holds a file whole");
    for (file, bytes) in &h.units[B93] {
        let there = fs::read(dest.path().join(file)).ok();
        if on_tape_3.contains(&file.as_str()) {
            assert_eq!(there.as_ref(), Some(bytes), "{file} is on tape 3");
        } else {
            assert!(there.is_none(), "{file} is not on tape 3");
            assert!(err.contains(file.as_str()), "{file} is named: {err}");
        }
    }
    assert_eq!(b.asked_labels(), [T93[1]], "asked once, not again");

    // A whole unit of the same tapes restores as in 1.6.0.
    let mut b = bay(&h, T93[0], &[]);
    let (r, dest) = restore(
        &h,
        C93,
        What::Unit,
        Some(T93[0]),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap();
    assert_restored(&h, C93, dest.path());
    assert!(b.asked.is_empty());
}

/// Item 131 on item 94's tapes, which hold the version only as three
/// ranges: `restore unit --from` tape 1 asks for tapes 2 and 3 in slice
/// order; `restore unit` of the loaded tape 1 does the same; `restore file`
/// of a file whose bytes are on the later tapes reads across the cartridges. Every file comes back byte for byte.
#[test]
fn item_131_restore_crosses_three_written_ranges() {
    let h = written_94();
    let later = [Reply::Load(T94[1]), Reply::Load(T94[2])];

    let mut b = bay(&h, T94[0], &later);
    let (r, dest) = restore(
        &h,
        S94,
        What::Unit,
        Some(T94[0]),
        &RestoreOptions::default(),
        &mut b,
    );
    let report = r.unwrap_or_else(|e| panic!("--from {}: {e}", T94[0]));
    assert_restored(&h, S94, dest.path());
    // Every slice that holds a member is read; a last slice that holds only
    // the stream's tail (tar's end blocks) is not.
    let rows = crate::db::stage_files::load(&h.conn, stage_set_of(&h.conn, S94)).unwrap();
    let slice_size =
        crate::volume::restore::stage_facts(&h.conn, stage_set_of(&h.conn, S94), &rows)
            .unwrap()
            .slice_size;
    let member_slices = rows
        .iter()
        .flat_map(|r| r.slices(slice_size))
        .collect::<std::collections::BTreeSet<u64>>()
        .len();
    assert_eq!(report.slices, member_slices);
    assert!(member_slices as i64 <= num_slices(&h.conn, S94));
    assert_eq!(b.asked_labels(), [T94[1], T94[2]], "in slice order");
    for (prompt, (label, first)) in b.asked.iter().zip([
        (T94[1], written_run(&h.conn, T94[1], S94).0),
        (T94[2], written_run(&h.conn, T94[2], S94).0),
    ]) {
        assert!(
            prompt.1.contains(&format!("slice {first} is next"))
                && prompt.1.contains(&format!("cartridge {label}-STK")),
            "{}",
            prompt.1
        );
    }

    let mut b = bay(&h, T94[0], &later);
    let (r, dest) = restore(
        &h,
        S94,
        What::Unit,
        None,
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("loaded {}: {e}", T94[0]));
    assert_restored(&h, S94, dest.path());
    assert_eq!(b.asked_labels(), [T94[1], T94[2]]);

    let (file, bytes) = h.units[S94].last().unwrap().clone();
    let mut b = bay(&h, T94[0], &later);
    let (r, dest) = restore(
        &h,
        S94,
        What::File(&file),
        Some(T94[0]),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("restore file {file}: {e}"));
    assert_eq!(fs::read(dest.path().join(&file)).unwrap(), bytes);
    // Only the slices that hold the file are read (the archive's catalogue
    // is no slice any more): the later tapes that hold some of them are
    // asked for, in slice order, and no other.
    let rows = crate::db::stage_files::load(&h.conn, stage_set_of(&h.conn, S94)).unwrap();
    let row = rows.iter().find(|r| r.path == file).unwrap();
    let slice_size =
        crate::volume::restore::stage_facts(&h.conn, stage_set_of(&h.conn, S94), &rows)
            .unwrap()
            .slice_size;
    let wanted: Vec<i64> = row.slices(slice_size).map(|n| n as i64).collect();
    let holds = |label: &str| {
        let (first, last, _) = written_run(&h.conn, label, S94);
        wanted.iter().any(|n| (first..=last).contains(n))
    };
    let expected: Vec<&str> = T94[1..].iter().copied().filter(|l| holds(l)).collect();
    assert!(!expected.is_empty(), "the file's bytes are on a later tape");
    assert_eq!(
        b.asked_labels(),
        expected,
        "the file's slices, and no other, are read from the later tapes"
    );

    // The whole unit written after the span's tail restores alone.
    let mut b = bay(&h, T94[2], &[]);
    let (r, dest) = restore(
        &h,
        W94,
        What::Unit,
        Some(T94[2]),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap();
    assert_restored(&h, W94, dest.path());
    assert!(b.asked.is_empty());
}

// ── catalog rebuild of each tape (items 130 and 144) ──

/// Every write: `(label, unit, status, snapshot status)`.
type WriteRow = (String, String, String, String);

fn write_rows(conn: &Connection) -> Vec<WriteRow> {
    conn.prepare(
        "SELECT v.label, u.name, w.status, s.status FROM writes w
           JOIN volumes v ON v.id = w.volume_id
           JOIN snapshots s ON s.id = w.snapshot_id
           JOIN units u ON u.id = s.unit_id
          ORDER BY v.label, u.name",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Every position: `(label, unit, slice, position, status)`.
type PositionRow = (String, String, i64, i64, String);

fn position_rows(conn: &Connection) -> Vec<PositionRow> {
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

/// Every slice row: `(unit, slice, size, encrypted size, sha256_plain,
/// sha256_encrypted)`.
type SliceRow = (String, i64, i64, i64, String, String);

fn slice_rows(conn: &Connection) -> Vec<SliceRow> {
    conn.prepare(
        "SELECT u.name, sl.slice_number, sl.size_bytes, sl.encrypted_bytes, sl.sha256_plain,
                sl.sha256_encrypted
           FROM stage_slices sl
           JOIN stage_sets ss ON ss.id = sl.stage_set_id
           JOIN snapshots s ON s.id = ss.snapshot_id
           JOIN units u ON u.id = s.unit_id
          ORDER BY u.name, sl.slice_number",
    )
    .unwrap()
    .query_map([], |r| {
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

/// Every volume: `(label, sealed, ended_after)`.
fn volume_rows(conn: &Connection) -> Vec<(String, bool, Option<i64>)> {
    conn.prepare("SELECT label, sealed_at IS NOT NULL, ended_after FROM volumes ORDER BY label")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// `catalog rebuild --from-volume` of `label` into `fresh`, with the
/// operator's key, from a copy of the recorded medium.
fn rebuild(h: &Home, fresh: &Connection, label: &str) -> crate::volume::rebuild::RebuildReport {
    let scratch = TempDir::new().unwrap();
    let mut store = copy_of(&h.tapes[label]);
    crate::volume::rebuild::rebuild_from_store(
        fresh,
        &mut store,
        &h.operator_identities(),
        Some(label),
        "recovered",
        Some(BACKEND),
        scratch.path(),
        "memstore",
        ContactSite::new(
            &h.config,
            Operation::CatalogRebuild,
            "memstore",
            Medium::NoBackend,
        ),
    )
    .unwrap_or_else(|e| panic!("rebuild of {label}: {e}"))
}

/// Items 130 and 144 on item 93's tapes, written by the real write: each
/// tape rebuilt into an empty catalog, in every order, gives the writing
/// catalog's rows: the writes (`range`, `completed`, `range` and the whole
/// units'), every position and its status, every slice row with the hashes
/// staged, and each volume's ending. The spanning version is `staged`
/// exactly while no rebuilt set of sealed volumes holds every slice, and
/// the rebuild that completes it promotes it (item 144); at the end it has
/// its two copies.
#[test]
fn items_130_and_144_each_tape_rebuilt_in_any_order_gives_the_writing_catalogs_rows() {
    let h = written_93();
    let (writes, positions, slices, volumes) = (
        write_rows(&h.conn),
        position_rows(&h.conn),
        slice_rows(&h.conn),
        volume_rows(&h.conn),
    );
    let orders: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for order in orders {
        let dir = TempDir::new().unwrap();
        let fresh = crate::db::open(&dir.path().join("rebuilt.db")).unwrap();
        for (i, &n) in order.iter().enumerate() {
            let report = rebuild(&h, &fresh, T93[n]);
            let rebuilt = &order[..=i];
            let whole = rebuilt.contains(&1) || (rebuilt.contains(&0) && rebuilt.contains(&2));
            assert_eq!(
                snapshot_status(&fresh, B93),
                if whole { "current" } else { "staged" },
                "{order:?} after {}",
                T93[n]
            );
            let before = &order[..i];
            let whole_before = before.contains(&1) || (before.contains(&0) && before.contains(&2));
            // Promoted by the rebuild that completes it, unless tape 2 came
            // first: that rebuild inserts the version current.
            let promoted_now = whole && !whole_before && i > 0;
            assert_eq!(
                report.versions_promoted,
                if promoted_now {
                    vec![format!("{B93} v1")]
                } else {
                    Vec::new()
                },
                "{order:?} after {}",
                T93[n]
            );
        }
        // A Layout 3 block states no spanning key: the rows a rebuild records
        // are the rows the write recorded.
        assert_eq!(write_rows(&fresh), writes, "{order:?}");
        assert_eq!(position_rows(&fresh), positions, "{order:?}");
        assert_eq!(slice_rows(&fresh), slices, "{order:?}");
        assert_eq!(volume_rows(&fresh), volumes, "{order:?}");
        assert_eq!(slice_copies(&fresh, B93), [2, 2, 2], "{order:?}");
        assert_eq!(unit_copies(&fresh, B93), 2, "{order:?}");
    }
}

/// Items 130 and 144 on item 94's tapes: rebuilt one by one into an empty
/// catalog, last tape first, the version is `staged` until the third, and
/// the three give the writing catalog's rows.
#[test]
fn items_130_and_144_item_94s_tapes_rebuilt_give_the_writing_catalogs_rows() {
    let h = written_94();
    let dir = TempDir::new().unwrap();
    let fresh = crate::db::open(&dir.path().join("rebuilt.db")).unwrap();
    for (i, label) in [T94[2], T94[0], T94[1]].into_iter().enumerate() {
        let report = rebuild(&h, &fresh, label);
        assert_eq!(
            snapshot_status(&fresh, S94),
            if i < 2 { "staged" } else { "current" },
            "after {label}"
        );
        assert_eq!(
            report.versions_promoted,
            if i < 2 {
                Vec::new()
            } else {
                vec![format!("{S94} v1")]
            }
        );
    }
    assert_eq!(write_rows(&fresh), write_rows(&h.conn));
    assert_eq!(position_rows(&fresh), position_rows(&h.conn));
    assert_eq!(slice_rows(&fresh), slice_rows(&h.conn));
    assert_eq!(volume_rows(&fresh), volume_rows(&h.conn));
    assert_eq!(unit_copies(&fresh, S94), 1);
}

// ── the tapes' own bytes ──

/// The `requires` line of the tape's seal, its last file.
fn seal_requires_line(files: &[Vec<u8>]) -> String {
    let seal = crate::volume::format::without_nul_padding(files.last().unwrap());
    String::from_utf8_lossy(seal)
        .lines()
        .find(|l| l.starts_with("requires = "))
        .expect("the seal states requires")
        .to_string()
}

/// The members of the tape's operator envelope, `(name, bytes)` in tar
/// order, opened with the operator's key from the recorded bytes.
fn operator_envelope(h: &Home, label: &str) -> Vec<(String, Vec<u8>)> {
    let files = h.files(label);
    let entry = front_index(files)
        .into_iter()
        .find(|e| e.type_label == "operator_envelope")
        .expect("an operator envelope");
    let size = entry.size_bytes.expect("sized") as usize;
    let ciphertext = &files[entry.position as usize][..size];
    let identities = h.operator_identities();
    let decryptor = age::Decryptor::new(ciphertext).unwrap();
    let mut reader = decryptor
        .decrypt(identities.iter().map(|i| i as &dyn age::Identity))
        .unwrap();
    let mut tar_bytes = Vec::new();
    reader.read_to_end(&mut tar_bytes).unwrap();
    let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
    archive
        .entries()
        .unwrap()
        .map(|m| {
            let mut m = m.unwrap();
            let name = m.path().unwrap().to_string_lossy().into_owned();
            let mut bytes = Vec::new();
            m.read_to_end(&mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

fn member(members: &[(String, Vec<u8>)], name: &str) -> String {
    let (_, bytes) = members
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no {name} in the envelope"));
    String::from_utf8(bytes.clone()).unwrap()
}

/// The `[[units]]` block of `unit` in a MANIFEST.toml, as text: from its
/// header to the next unit's.
fn manifest_block(manifest: &str, unit: &str) -> String {
    manifest
        .split("[[units]]\n")
        .find(|b| b.starts_with(&format!("name = \"{unit}\"\n")))
        .unwrap_or_else(|| panic!("no block of {unit}: {manifest}"))
        .to_string()
}

/// Item 125 from the real write, as Layout 3 states it (§1.9, §5.3; item
/// 288): on every tape whose plan holds a slice of a spannable set, the
/// operator envelope's block of it lists every slice of the set, giving
/// `tape_position` only to the slices this tape's plan holds; whole units'
/// blocks give a position to every slice; no block states the old span key, and
/// `requires` is empty (D1). RECOVERY.md has its section on a unit across
/// tapes where the block gives a slice no position (T4.13 rewrites it).
#[test]
fn every_tape_of_the_written_span_lists_every_slice_and_positions_its_own() {
    let h = written_93();
    for (label, planned) in [
        (T93[0], vec![1, 2, 3]),
        (T93[1], vec![1, 2, 3]),
        (T93[2], vec![3]),
    ] {
        let members = operator_envelope(&h, label);
        let text = member(&members, "MANIFEST.toml");
        let manifest = crate::volume::envelope::parse_manifest(&text).unwrap();
        let b = manifest
            .units
            .iter()
            .find(|u| u.name == B93)
            .unwrap_or_else(|| panic!("{label} lists {B93}"));
        assert_eq!(
            b.slices.iter().map(|s| s.number).collect::<Vec<_>>(),
            [1, 2, 3],
            "{label}: every slice of the set"
        );
        let positioned: Vec<i64> = b
            .slices
            .iter()
            .filter(|s| s.tape_position.is_some())
            .map(|s| s.number)
            .collect();
        assert_eq!(positioned, planned, "{label}: this tape's plan");
        for s in &b.slices {
            if let Some(p) = s.tape_position {
                assert_eq!(p, position_of(&h.conn, label, B93, s.number), "{label}");
            }
        }
        assert!(!text.contains(concat!("may", "_span")), "{label}: {text}");
        assert!(manifest_block(&text, B93).contains("payload = \"tar\"\n"));
        for whole in manifest.units.iter().filter(|u| u.name != B93) {
            assert!(
                whole.slices.iter().all(|s| s.tape_position.is_some()),
                "{label}: {}",
                whole.name
            );
            assert!(!manifest_block(&text, &whole.name).contains(concat!("may", "_span")));
        }
        let recovery = member(&members, "RECOVERY.md");
        assert_eq!(
            recovery.contains("## A unit across tapes"),
            planned != [1, 2, 3],
            "{label}: {recovery}"
        );
        assert_eq!(
            seal_requires_line(h.files(label)),
            "requires = [\"mlkem768x25519\"]",
            "{label}"
        );
    }
}

// ── the isolation scan (`volume-format-v3.md` §2) ──

/// Everything the isolation invariant says no plaintext file may reveal,
/// for `h`: tenant, unit and file names, each file's sha256 and each
/// slice's `sha256_plain`, and every key's `age1…` recipient and
/// fingerprint, the escrow recipient's among them.
fn needles(h: &Home) -> Vec<String> {
    let mut needles: Vec<String> = [OPERATOR, TENANT_ONE, TENANT_TWO]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for (unit, files) in &h.units {
        needles.push(unit.clone());
        for (file, bytes) in files {
            needles.push(file.clone());
            needles.push(sha_hex(bytes));
        }
    }
    let mut stmt = h
        .conn
        .prepare("SELECT sha256_plain FROM stage_slices")
        .unwrap();
    needles.extend(
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap()),
    );
    let mut stmt = h
        .conn
        .prepare("SELECT fingerprint, public_key FROM encryption_keys")
        .unwrap();
    for row in stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
    {
        let (fingerprint, public_key) = row.unwrap();
        needles.extend([fingerprint, public_key]);
    }
    assert!(needles.contains(&h.escrow_public), "the escrow recipient");
    needles.sort();
    needles.dedup();
    needles
}

fn sha_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// Every needle found in `bytes`, by raw bytes.
fn found<'a>(bytes: &[u8], needles: &'a [String]) -> Vec<&'a str> {
    needles
        .iter()
        .filter(|n| bytes.windows(n.len()).any(|w| w == n.as_bytes()))
        .map(String::as_str)
        .collect()
}

/// The isolation scan of every tape of `h`: the plaintext files (Files 0
/// to 3 and the seal, the last) hold none of `needles` nor another tape's
/// label; every other file is age ciphertext and holds none either.
fn scan_every_tape(h: &Home) {
    let needles = needles(h);
    assert!(
        needles.iter().all(|n| n.len() >= 15),
        "a short needle matches ordinary words: {needles:?}"
    );
    for (label, medium) in &h.tapes {
        let files = &medium.files;
        let seal = files.len() - 1;
        let plaintext = [0, 1, 2, 3, seal];
        let mut others: Vec<String> = h.tapes.keys().filter(|l| *l != label).cloned().collect();
        others.extend(needles.iter().cloned());
        for (pos, bytes) in files.iter().enumerate() {
            assert!(
                found(bytes, &others).is_empty(),
                "{label} file {pos} reveals {:?}",
                found(bytes, &others)
            );
            if !plaintext.contains(&pos) {
                assert!(
                    bytes.starts_with(b"age-encryption.org/v1"),
                    "{label} file {pos} is not age ciphertext"
                );
            }
        }
        // Controls: the same search finds a needle planted in File 1, and
        // finds what File 0 holds by design.
        let mut planted = files[1].clone();
        let mid = planted.len() / 2;
        planted.splice(mid..mid, TENANT_ONE.bytes());
        assert_eq!(found(&planted, &others), [TENANT_ONE]);
        assert_eq!(
            found(&files[0], std::slice::from_ref(label)),
            [label.as_str()]
        );
        assert!(
            String::from_utf8_lossy(crate::volume::format::without_nul_padding(&files[seal]))
                .contains("[seal]"),
            "{label}: the last file is the seal"
        );
    }
}

/// The isolation scan (`volume-format-v3.md` §2, §5.3: nothing new is
/// readable without a key) over every raw tape image of item 93's span:
/// no tenant, unit or file name, no plaintext hash, no key, and no other
/// tape's label is anywhere on a tape in the clear, File 1, the front index
/// and the seal included.
#[test]
fn no_tape_of_the_written_span_reveals_a_tenant_unit_file_hash_or_key() {
    let h = written_93();
    assert_eq!(h.tapes.len(), 3);
    scan_every_tape(&h);
}

/// The isolation scan over every raw tape image of item 94's span.
#[test]
fn no_tape_of_a_three_range_span_reveals_a_tenant_unit_file_hash_or_key() {
    let h = written_94();
    assert_eq!(h.tapes.len(), 3);
    scan_every_tape(&h);
}

// ── a short seal under the one rule (item 288) ──

const A0: &str = "loquat-whole-alpha";
const B0: &str = "loquat-whole-bravo";
const C0: &str = "loquat-whole-charlie";
const SET0: &str = "loquat-plain-set";
const T0: [&str; 3] = ["OFF16-V1", "OFF16-V2", "OFF16-V3"];

/// The `details` of the volume's `write_completed` event.
fn write_completed(conn: &Connection, label: &str) -> String {
    conn.query_row(
        "SELECT e.details FROM events e JOIN volumes v ON v.id = e.entity_id
          WHERE e.entity_type = 'volume' AND e.action = 'write_completed' AND v.label = ?1",
        params![label],
        |r| r.get(0),
    )
    .unwrap()
}

/// A short seal under the one rule, for units that never opted in to
/// anything: the tape is cut by the early warning inside `b`. The rows are
/// the three-way split (item 288): `a` completed, `b` a range of the slices
/// that reached the tape, and `c`, planned after the warning and not
/// written, has no row; `c` is named in `deferred_units` and in the
/// `write_completed` event as `unwritten_units`, and stays staged. The bytes
/// state `requires = ["mlkem768x25519"]` and every block gives every slice a
/// position. The next write lays `b`'s owed slice first, then `c`, and `b` is whole across
/// the two tapes.
#[test]
fn a_short_seal_leaves_a_range_and_a_set_planned_and_not_written() {
    let mut h = Home::new(None, 1, "64K");
    crate::cli::archive_set::run(
        &h.conn,
        &h.config,
        &crate::cli::archive_set::ArchiveSetCommands::Create {
            name: SET0.into(),
            policy: Default::default(),
        },
        crate::cli::Globals::default(),
    )
    .unwrap();
    h.unit_in(
        TENANT_ONE,
        A0,
        files("loquat-alpha", &[20_000], 11),
        Some(SET0),
    );
    h.unit_in(
        TENANT_ONE,
        B0,
        files("loquat-bravo", &[50_000, 50_000, 50_000], 12),
        Some(SET0),
    );
    h.unit_in(
        TENANT_TWO,
        C0,
        files("loquat-charlie", &[20_000], 13),
        Some(SET0),
    );
    for unit in [A0, B0, C0] {
        h.stage(unit);
    }
    assert_eq!(num_slices(&h.conn, B0), 3);
    for label in T0 {
        h.volume(label);
    }

    h.write(T0[0], Warn::InSlice(B0, 2));
    let label = T0[0];
    {
        let c = &h.conn;
        let a1 = position_of(c, label, A0, 1);
        let b1 = position_of(c, label, B0, 1);
        assert_eq!(
            planned_position(c, label, C0, 1),
            None,
            "c was planned and not written: its positions went with its row"
        );
        assert_eq!(sealing(c, label), (true, Some(b1 + 1)), "{label}");
        assert!(b1 > a1);
        assert_eq!(
            writes_of(c, label),
            rows(&[(A0, "completed"), (B0, "range")]),
            "{label}"
        );
        assert_eq!(
            recorded::recorded_ranges(c, label).unwrap(),
            [range(B0, 1, 2)]
        );
        assert!(recorded::keep_together(c, label).unwrap().is_empty());
        assert_eq!(
            recorded::recorded_ending(c, label).unwrap(),
            recorded::RecordedEnding {
                ended_after: Some(b1 + 1),
                range_units: vec![range(B0, 1, 2)],
                deferred_units: vec![C0.into()],
                ..recorded::RecordedEnding::default()
            },
            "{label}"
        );
        assert_eq!(
            write_completed(c, label),
            serde_json::json!({
                "ending": "short",
                "ended_after": b1 + 1,
                "unwritten_units": [C0],
                "range_units": [{"unit": B0, "first_slice": 1, "last_slice": 2}],
            })
            .to_string(),
            "{label}"
        );
        assert_eq!(stage_set_status(c, C0), "staged");
        assert_eq!(snapshot_status(c, B0), "staged", "item 128: not yet");
        let files = h.files(label);
        assert_eq!(
            requires_line(files),
            "requires = [\"mlkem768x25519\"]",
            "{label}"
        );
        assert_eq!(
            seal_requires_line(files),
            "requires = [\"mlkem768x25519\"]",
            "{label}"
        );
        let members = operator_envelope(&h, label);
        let text = member(&members, "MANIFEST.toml");
        assert!(!text.contains(concat!("may", "_span")), "{label}: {text}");
    }

    // The next write: b's owed slice first, then c; b is whole across them.
    h.write(T0[1], Warn::Never);
    let c = &h.conn;
    assert_eq!(
        writes_of(c, T0[1]),
        rows(&[(B0, "range"), (C0, "completed")])
    );
    assert!(
        position_of(c, T0[1], B0, 3) < position_of(c, T0[1], C0, 1),
        "the owed run leads the queue"
    );
    assert_eq!(recorded::keep_together(c, T0[1]).unwrap().len(), 1);
    assert_eq!(snapshot_status(c, B0), "current");
}

// ── the recorded 2.5.0 tapes (ADR-0012 item 371) ──

/// `charlie-span` starts on the first recorded 2.5.0 tape and ends on the
/// second (`tests/recorded_tape_2_5_0.rs`): from a catalog rebuilt from both,
/// `restore unit` from the first asks for the second once, by label, and
/// gives every file with its recorded hash, and not the file left out.
#[test]
fn the_recorded_2_5_0_unit_restores_across_its_two_tapes() {
    const BLOCK: usize = 524_288;
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recorded-2.5.0");
    let tape = |dir: &Path| -> MemStore {
        let mut store = MemStore::new(BLOCK);
        store.files = (0..)
            .map(|n| dir.join(format!("file-{n:03}")))
            .take_while(|p| p.exists())
            .map(|p| fs::read(p).unwrap())
            .collect();
        assert!(store.files.len() >= 5, "{}", dir.display());
        store.syncs = vec![true; store.files.len()];
        store
    };
    let key =
        |name: &str| crate::crypto::keys::KeyFile::read(&dir.join(format!("keys/{name}.key")));
    let tapes = [("REC-0001", dir.clone()), ("REC-0002", dir.join("tape-2"))];

    let home = TempDir::new().unwrap();
    let paths = TapectlPaths::new(home.path().to_path_buf());
    paths.ensure_dirs().unwrap();
    let conn = crate::db::open(&paths.db_file).unwrap();
    let config = Config::default();
    let identities = crate::crypto::keys::KeyFile::all_identities(&[key("operator").unwrap()]);
    for (label, dir) in &tapes {
        let scratch = TempDir::new().unwrap();
        crate::volume::rebuild::rebuild_from_store(
            &conn,
            &mut tape(dir),
            &identities,
            Some(label),
            "recovered",
            Some("recorded"),
            scratch.path(),
            "recorded",
            ContactSite::new(
                &config,
                Operation::CatalogRebuild,
                "recorded",
                Medium::NoBackend,
            ),
        )
        .unwrap_or_else(|e| panic!("rebuild of {label}: {e}"));
    }

    let mut b = TestBay {
        carts: tapes
            .iter()
            .map(|(l, d)| (l.to_string(), Box::new(tape(d)) as Box<dyn Store>))
            .collect(),
        open: Some("REC-0001".into()),
        physical: Some("REC-0001".into()),
        attended: true,
        script: [Reply::Load("REC-0002")].into_iter().collect(),
        asked: Vec::new(),
        releases: 0,
    };
    let dest = TempDir::new().unwrap();
    let to = dest.path().to_string_lossy().into_owned();
    let options = RestoreOptions {
        keys: vec![key("tenant-alpha").unwrap()],
        ..RestoreOptions::default()
    };
    let report = crate::volume::restore::restore_unit_from_bay(
        &conn,
        &paths,
        &config,
        "charlie-span",
        "REC-0001",
        1,
        RestoreTarget::Unit { dest_dir: &to },
        &options,
        &mut b,
        ContactSite::new(
            &config,
            Operation::RestoreUnit,
            "recorded",
            Medium::NoBackend,
        ),
    )
    .unwrap_or_else(|e| panic!("restore across the two: {e}"));
    assert!(report.success);
    assert_eq!(b.asked_labels(), ["REC-0002"]);

    let expected: toml::Value =
        toml::from_str(&fs::read_to_string(dir.join("EXPECTED.toml")).unwrap()).unwrap();
    let paths = expected["spanning_unit"][0]["path"].as_array().unwrap();
    let mut files = 0;
    for p in paths.iter().filter(|p| p["kind"].as_str() == Some("file")) {
        let name = p["path"].as_str().unwrap();
        let bytes = fs::read(dest.path().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            Some(format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes)).as_str()),
            p["sha256"].as_str(),
            "{name}"
        );
        files += 1;
    }
    assert!(files >= 7, "{files} files compared");
    assert!(!dest.path().join("copying.partial").exists());
}

// T5.3: a range carried by compaction, onto another cartridge or its own.
#[path = "range_carry_proofs.rs"]
mod range_carry_proofs;
// T5.7: compression, proven for each algorithm carried.
#[path = "compression_proofs.rs"]
mod compression_proofs;
