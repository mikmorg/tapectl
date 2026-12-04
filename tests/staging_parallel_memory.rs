//! What a stage holds in memory while its slices are encrypted and written
//! on threads of their own (#601): the bytes in flight between the stream
//! reader, the encryption and the slice file's writer are bounded by
//! `staging::files`' two budgets (16 MiB of plaintext, 16 MiB of
//! ciphertext), never by the slice or the file.
//!
//! Measured on a real `stage create` (tar, the cut, age, the files) with a
//! counting `#[global_allocator]`: bytes allocated minus bytes freed, the
//! high-water mark above what was live before the stage. The allocator is
//! process-wide, so this file is its own test binary (as
//! `restore_memory.rs` is).
//!
//! The case: one 72 MiB file staged at 64 MiB slices. A stage that held a
//! slice whole would peak above 64 MiB; one that held the file, above 72.
//! The bound asserted is 48 MiB: the two budgets, the stream reader's
//! buffers and the catalog's, with room to spare.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use tapectl::config::{Config, TapectlPaths};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(l);
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            if new >= l.size() {
                grew(new - l.size());
            } else {
                LIVE.fetch_sub(l.size() - new, Ordering::Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const MIB: usize = 1024 * 1024;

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

#[test]
fn a_stage_holds_its_budgets_not_its_slices() {
    let tmp = TempDir::new().unwrap();
    let paths = TapectlPaths::new(tmp.path().join("home"));
    paths.ensure_dirs().unwrap();
    let conn = tapectl::db::open(&paths.db_file).unwrap();
    let staging = tmp.path().join("staging");
    let src = tmp.path().join("src");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&src).unwrap();

    let mut config = Config::default();
    config.staging.directory = staging.to_string_lossy().into_owned();
    config.defaults.slice_size = "64M".to_string();
    config.defaults.compression = "none".to_string();
    tapectl::tenant::add_tenant(&conn, &paths, "memory-operator", None, true).unwrap();
    tapectl::tenant::add_tenant(&conn, &paths, "memory-tenant", None, false).unwrap();
    tapectl::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();

    {
        let bytes = noise(72 * MIB, 601);
        fs::write(src.join("big.bin"), &bytes).unwrap();
    }
    tapectl::unit::init_unit_with_config(
        &conn,
        &config,
        src.to_str().unwrap(),
        "memory-tenant",
        Some("memory"),
        &[],
        None,
    )
    .unwrap();
    // A file written within two seconds of its hash is hashed twice (git's
    // racy case); sleep so the staging is the ordinary one.
    std::thread::sleep(std::time::Duration::from_millis(2_200));
    let snapshot = tapectl::staging::snapshot_create(&conn, "memory", &config).unwrap();

    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    tapectl::staging::stage_create(&conn, &paths, &config, snapshot, true).unwrap();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);

    let (slices, max_cut): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), MAX(size_bytes) FROM stage_slices",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    eprintln!(
        "stage create: {slices} slices, the largest cut {} MiB, peak heap {:.1} MiB",
        max_cut as usize / MIB,
        peak as f64 / MIB as f64
    );
    assert!(slices >= 2, "the file is a run of slices: {slices}");
    assert!(
        max_cut as usize > 48 * MIB,
        "positive control: a slice is larger than the bound ({max_cut} bytes)"
    );
    assert!(
        peak >= 4 * MIB,
        "positive control: the count sees the stage's blocks ({peak} bytes)"
    );
    assert!(
        peak < 48 * MIB,
        "the stage peaked at {:.1} MiB, past the 48 MiB its budgets allow",
        peak as f64 / MIB as f64
    );
}
