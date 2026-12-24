//! A range carried (T5.3; ADR-0012 items 106, 122, 125, 127, 133 as item 288
//! supersedes it): a compaction carries a volume that holds a range, by
//! ciphertext, in slice order, and gives up nothing the volume alone holds,
//! onto another cartridge or by hand onto its own.
//!
//! A child of [`super`] (`span_proofs`) so that it builds on the same real
//! pieces: each tape is written by the real `volume write` over a
//! [`MemStore`], each stage set by the real `stage create`; `compact-read`,
//! `volume init`, `volume retire` and `compact-finish` are the real ones
//! over a medium in memory (`WriteDrive::over`), and an erase leaves in
//! the catalog what `cartridge erase` leaves (the real erase needs a drive).
//! No catalog row is made by hand, but those of a `volume rewrite` an
//! earlier tapectl left unfinished ([`left_by_a_rewrite`]).

use rusqlite::{params, Connection};

use super::*;
use crate::volume::recorded;
use crate::volume::recovery::{self, CompactReadReport};

/// [`Home::write`] with the full readback (`volume write --full-confirm`),
/// as a compaction's write is asked for.
fn write_full(h: &mut Home, label: &str, warn: Warn) {
    try_write_full(h, label, warn).unwrap_or_else(|e| panic!("volume write {label}: {e}"));
    crate::staging::post_seal::follow(
        &h.conn,
        &h.config,
        label,
        crate::staging::post_seal::AfterSeal::keeping(false),
    );
}

/// [`write_full`]'s write, its result given back (the medium is put back
/// either way) and no staging release.
fn try_write_full(h: &mut Home, label: &str, warn: Warn) -> Result<()> {
    let medium = h.tapes.remove(label).expect("the volume was made");
    let mut drive = Drive::new(&h.conn, label, medium, warn);
    let r = write::volume_write(
        &h.conn,
        &h.paths,
        &h.config,
        write::WriteRequest::new(
            label,
            write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash: false,
                full_confirm: true,
                assume_yes: true,
            },
        ),
        write::WriteDrive::over(DEVICE, BS, &mut drive),
    );
    h.tapes.insert(label.to_string(), drive.medium);
    r
}

fn volume_id(conn: &Connection, label: &str) -> i64 {
    conn.query_row(
        "SELECT id FROM volumes WHERE label = ?1",
        params![label],
        |r| r.get(0),
    )
    .unwrap()
}

fn volume_status(conn: &Connection, label: &str) -> String {
    conn.query_row(
        "SELECT status FROM volumes WHERE label = ?1",
        params![label],
        |r| r.get(0),
    )
    .unwrap()
}

// ── a source that holds only a range ──

const B1: &str = "kumquat-zspan-bravo";
const R1: [&str; 2] = ["RNG-T1", "RNG-T2"];

/// One unit of three slices at a copy target of 1, over two cartridges: the
/// early warning one byte into slice 2 ends tape 1, a range of 1-2 and
/// nothing else; tape 2 takes the owed slice 3, a range of 3-3. Every slice
/// then has its one copy and the version is current; tape 1 alone holds
/// slices 1 and 2.
fn range_only_home() -> Home {
    let mut h = Home::new(None, 1, "64K");
    h.unit(
        TENANT_ONE,
        B1,
        files("bravo-reel", &[50_000, 50_000, 50_000], 2),
    );
    h.stage(B1);
    assert_eq!(num_slices(&h.conn, B1), 3, "the unit is three slices");
    for label in R1 {
        h.volume(label);
    }
    write_full(&mut h, R1[0], Warn::InSlice(B1, 2));
    write_full(&mut h, R1[1], Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, R1[0]).unwrap(),
        [range(B1, 1, 2)],
        "tape 1 holds a range and nothing else"
    );
    assert_eq!(
        recorded::recorded_ranges(&h.conn, R1[1]).unwrap(),
        [range(B1, 3, 3)]
    );
    assert_eq!(snapshot_status(&h.conn, B1), "current");
    assert_eq!(slice_copies(&h.conn, B1), [1, 1, 1]);
    h
}

/// An ordinary `volume write` with no carrying source still refuses a
/// half-finished two-cartridge read-back: slices 1-2 are read back from tape
/// 1 and slice 3 stays released, the set is staged, and the write names the
/// slice and the `volume read-slices --from` remedy. (T5.2's case.)
#[test]
fn an_ordinary_write_still_refuses_a_half_finished_two_cartridge_read_back() {
    let mut h = range_only_home();
    h.volume("RNG-N");
    let mut store = copy_of(&h.tapes[R1[0]]);
    recovery::read_slices(
        &h.conn,
        &h.config,
        R1[0],
        B1,
        None,
        &mut store,
        ContactSite::new(
            &h.config,
            Operation::VolumeReadSlices,
            DEVICE,
            Medium::NoBackend,
        ),
    )
    .unwrap();
    let err = h
        .try_write("RNG-N", Warn::Never)
        .map(|_| ())
        .expect_err("slice 3 is released and not owed")
        .to_string();
    assert!(
        err.contains("slice 3") && err.contains("read-slices"),
        "{err}"
    );
    assert!(err.contains(&format!("--from {}", R1[1])), "{err}");
}

// ── a volume holding the tail of one unit and the head of another ──

const X2: &str = "kumquat-alpha-xray";
const Y2: &str = "kumquat-bravo-yankee";
const T2: [&str; 3] = ["TLH-T1", "TLH-T2", "TLH-T3"];

/// Two units of three slices, copy target 1, over three cartridges, every
/// tape fully read back: tape 1 holds x's head (1-2), tape 2 x's tail (3) and
/// y's head (1-2), tape 3 y's tail (3).
fn tail_and_head_home() -> Home {
    let mut h = Home::new(None, 1, "64K");
    h.unit(TENANT_ONE, X2, files("xray", &[50_000, 50_000, 50_000], 5));
    h.unit(
        TENANT_TWO,
        Y2,
        files("yankee", &[50_000, 50_000, 50_000], 6),
    );
    h.stage(X2);
    h.stage(Y2);
    for label in T2 {
        h.volume(label);
    }
    write_full(&mut h, T2[0], Warn::InSlice(X2, 2));
    write_full(&mut h, T2[1], Warn::InSlice(Y2, 2));
    write_full(&mut h, T2[2], Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, T2[1]).unwrap(),
        [range(X2, 3, 3), range(Y2, 1, 2)],
        "tape 2 holds the tail of x and the head of y"
    );
    assert_eq!(snapshot_status(&h.conn, X2), "current");
    assert_eq!(snapshot_status(&h.conn, Y2), "current");
    h
}

/// Both units restore whole from the cartridges as they are.
fn assert_both_restore(
    h: &Home,
    x_from: (&'static str, &'static str),
    y_from: (&'static str, &'static str),
) {
    for (unit, (start, next)) in [(X2, x_from), (Y2, y_from)] {
        let mut b = bay(h, start, &[Reply::Load(next)]);
        let (r, dest) = restore(
            h,
            unit,
            What::Unit,
            Some(start),
            &RestoreOptions::default(),
            &mut b,
        );
        r.unwrap_or_else(|e| panic!("restore {unit}: {e}"));
        assert_restored(h, unit, dest.path());
    }
}

// ── compaction of a range ──

/// `volume compact-read` of `label`, from a copy of its recorded medium.
fn compact_read_from(h: &Home, label: &str) -> Result<CompactReadReport> {
    let mut store = copy_of(&h.tapes[label]);
    recovery::compact_read(
        &h.conn,
        &h.config,
        label,
        &mut store,
        ContactSite::new(
            &h.config,
            Operation::VolumeCompactRead,
            DEVICE,
            Medium::NoBackend,
        ),
    )
}

fn compact_finish(h: &Home, label: &str) -> Result<()> {
    recovery::compact_finish(&h.conn, &h.config, label, true).map(|_| ())
}

/// The slices in staging: rows whose file is there.
fn slices_in_staging(h: &Home) -> usize {
    h.conn
        .prepare("SELECT staging_path FROM stage_slices WHERE staging_path IS NOT NULL")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter(|p| std::path::Path::new(p.as_ref().unwrap()).exists())
        .count()
}

/// Compaction's second step is `volume write`. What it adds to a bare write,
/// the release of staging after the seal, takes the compaction's slices
/// before `compact-finish` runs; the finish reads the catalog, never staging,
/// and retires the source all the same.
#[test]
fn compactions_write_step_is_volume_write_and_its_release_leaves_compact_finish_whole() {
    let mut h = Home::new(None, 1, "64K");
    h.unit(
        TENANT_ONE,
        B1,
        files("bravo-reel", &[50_000, 50_000, 50_000], 2),
    );
    h.stage(B1);
    for label in ["CW-SRC", "CW-DST"] {
        h.volume(label);
    }
    write_full(&mut h, "CW-SRC", Warn::Never);
    assert_eq!(slices_in_staging(&h), 0, "the first write released them");

    let read = compact_read_from(&h, "CW-SRC").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!((read.slices_read, slices_in_staging(&h)), (3, 3));
    write_full(&mut h, "CW-DST", Warn::Never);
    assert_eq!(slices_in_staging(&h), 0, "`volume write` released them");
    compact_finish(&h, "CW-SRC").unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(volume_status(&h.conn, "CW-SRC"), "retired");
    assert_eq!(snapshot_status(&h.conn, B1), "current");
    let mut b = bay(&h, "CW-DST", &[]);
    let (r, dest) = restore(
        &h,
        B1,
        What::Unit,
        Some("CW-DST"),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("restore: {e}"));
    assert_restored(&h, B1, dest.path());
}

/// A range-only source is compacted: read, written as the run it was onto a
/// new volume, and retired by `compact-finish`, which first asks that every
/// slice it holds is held elsewhere. The destination holds a range of 1-2,
/// the unit restores whole from it and the cartridge holding the rest, and
/// `compact-finish` refuses before the write while the range's slices have no
/// other holder.
#[test]
fn a_range_only_source_is_compacted_and_compact_finish_waits_for_the_other_holder() {
    let mut h = range_only_home();
    h.volume("RNG-C");
    let read = compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(read.slices_read, 2);
    let err = compact_finish(&h, R1[0])
        .expect_err("the range's slices are held by no other volume yet")
        .to_string();
    assert!(
        err.contains("2 live slice(s) have no copy on another volume"),
        "{err}"
    );
    assert_eq!(volume_status(&h.conn, R1[0]), "sealed");

    write_full(&mut h, "RNG-C", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "RNG-C").unwrap(),
        [range(B1, 1, 2)],
        "the carried run stays a range"
    );
    compact_finish(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(volume_status(&h.conn, R1[0]), "retired");
    assert_eq!(snapshot_status(&h.conn, B1), "current");
    assert_eq!(slice_copies(&h.conn, B1), [1, 1, 1]);
    let mut b = bay(&h, "RNG-C", &[Reply::Load(R1[1])]);
    let (r, dest) = restore(
        &h,
        B1,
        What::Unit,
        Some("RNG-C"),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("restore: {e}"));
    assert_restored(&h, B1, dest.path());
}

/// The volume holding the tail of one unit and the head of another is
/// compacted, and each unit restores whole from its cartridges.
#[test]
fn a_volume_holding_a_tail_and_a_head_is_compacted_and_each_unit_restores_whole() {
    let mut h = tail_and_head_home();
    h.volume("TLH-C");
    compact_read_from(&h, T2[1]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "TLH-C", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "TLH-C").unwrap(),
        [range(X2, 3, 3), range(Y2, 1, 2)]
    );
    compact_finish(&h, T2[1]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(volume_status(&h.conn, T2[1]), "retired");
    assert_both_restore(&h, (T2[0], "TLH-C"), ("TLH-C", T2[2]));
}

/// A volume is sized, as a compaction candidate, by what it holds: a range
/// counts its own slices, not its set's.
#[test]
fn a_volume_holding_a_range_is_a_compaction_candidate_sized_by_its_slices() {
    let h = range_only_home();
    let rows = crate::cli::report::compaction_candidate_rows(&h.conn).unwrap();
    let held = |label: &str| -> i64 {
        h.conn
            .query_row(
                "SELECT SUM(sl.encrypted_bytes) FROM write_positions wp
                   JOIN writes w ON w.id = wp.write_id
                   JOIN volumes v ON v.id = w.volume_id
                   JOIN stage_slices sl ON sl.id = wp.stage_slice_id
                  WHERE v.label = ?1 AND wp.status = 'written'",
                params![label],
                |r| r.get(0),
            )
            .unwrap()
    };
    for label in R1 {
        let row = rows
            .iter()
            .find(|r| r.label == label)
            .unwrap_or_else(|| panic!("{label} is a row: {rows:?}"));
        assert_eq!(row.live_bytes, held(label), "{label}");
    }
}

/// Two sources whose runs of one staging do not join are refused onto one
/// destination, by hand, before the second is read: tape 1 holds slices 1-2
/// of five, tape 2 slice 3, tape 3 slices 4-5; reading tape 1 and then
/// tape 3 would stage 1-2 and 4-5.
#[test]
fn two_sources_whose_runs_do_not_join_are_refused_naming_the_staging() {
    let mut h = Home::new(None, 1, "64K");
    let unit = "kumquat-zspan-delta";
    h.unit(TENANT_ONE, unit, files("delta-reel", &[50_000; 5], 9));
    h.stage(unit);
    assert_eq!(num_slices(&h.conn, unit), 5);
    for label in ["JN-T1", "JN-T2", "JN-T3"] {
        h.volume(label);
    }
    write_full(&mut h, "JN-T1", Warn::InSlice(unit, 2));
    write_full(&mut h, "JN-T2", Warn::InSlice(unit, 3));
    write_full(&mut h, "JN-T3", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "JN-T3").unwrap(),
        [range(unit, 4, 5)]
    );
    compact_read_from(&h, "JN-T1").unwrap_or_else(|e| panic!("{e}"));
    let err = compact_read_from(&h, "JN-T3")
        .expect_err("1-2 and 4-5 do not join")
        .to_string();
    assert!(
        err.contains(unit)
            && err.contains("1, 2, 4, 5")
            && err.contains("do not join into one unbroken stretch"),
        "{err}"
    );
    assert!(err.contains("Nothing was read or staged"), "{err}");
    // The joining neighbour is taken.
    compact_read_from(&h, "JN-T2").unwrap_or_else(|e| panic!("{e}"));
}

/// Two compacted volumes each rebuild, from the tape's own envelope, to the rows the writing catalog holds for it: its writes, its
/// positions and its ending, and the slice rows the manifest carries.
#[test]
fn two_compacted_volumes_rebuild_to_the_same_rows() {
    let mut h = range_only_home();
    let labels = ["RNG-C1", "RNG-C2"];
    for (source, label) in R1.into_iter().zip(labels) {
        h.volume(label);
        compact_read_from(&h, source).unwrap_or_else(|e| panic!("{e}"));
        write_full(&mut h, label, Warn::Never);
        compact_finish(&h, source).unwrap_or_else(|e| panic!("{e}"));
    }
    let mine = |rows: Vec<WriteRow>| -> Vec<WriteRow> {
        rows.into_iter()
            .filter(|r| labels.contains(&r.0.as_str()))
            .collect()
    };
    let dir = TempDir::new().unwrap();
    let fresh = crate::db::open(&dir.path().join("rebuilt.db")).unwrap();
    for label in labels {
        rebuild(&h, &fresh, label);
    }
    assert_eq!(mine(write_rows(&fresh)), mine(write_rows(&h.conn)));
    let pos = |rows: Vec<PositionRow>| -> Vec<PositionRow> {
        rows.into_iter()
            .filter(|r| labels.contains(&r.0.as_str()))
            .collect()
    };
    assert_eq!(pos(position_rows(&fresh)), pos(position_rows(&h.conn)));
    assert_eq!(slice_rows(&fresh), slice_rows(&h.conn));
    let vols = |rows: Vec<(String, bool, Option<i64>)>| -> Vec<(String, bool, Option<i64>)> {
        rows.into_iter()
            .filter(|r| labels.contains(&r.0.as_str()))
            .collect()
    };
    assert_eq!(vols(volume_rows(&fresh)), vols(volume_rows(&h.conn)));
}

// ── item 300: a carried run binds its generation in both directions (#590) ──

/// `volume` is made on an LTO-8 cartridge (the fixtures' cartridges are
/// LTO-6): its generation and capacity are the catalog's, as `volume init`
/// decides them from the medium.
fn make_lto8(h: &Home, volume: &str) {
    h.conn
        .execute(
            "UPDATE volumes SET media_type = 'LTO-8', capacity_bytes = 12000000000000
             WHERE label = ?1",
            params![volume],
        )
        .unwrap();
}

/// The drive is an LTO-8 now: it is the drive of the destination's write (a
/// drive writes its own generation and the one before it, so an LTO-6 drive
/// is no drive for an LTO-8 cartridge). The tapes already written stay what
/// they were, LTO-6.
fn lto8_drive(h: &mut Home) {
    h.config.backends.lto[0].generation = "LTO-8".into();
}

/// What the catalog and the cartridge hold of `volume`: nothing was written
/// since `files_before` (what `volume init` left on it).
fn assert_nothing_written(h: &Home, volume: &str, files_before: usize) {
    assert!(
        recorded::recorded_ranges(&h.conn, volume)
            .unwrap()
            .is_empty(),
        "no range was recorded on {volume}"
    );
    assert_eq!(
        h.tapes[volume].files.len(),
        files_before,
        "no file reached {volume}'s cartridge"
    );
}

/// #590's trace: tape 1 (LTO-6) holds a version's head 1-2, tape 2 (LTO-6)
/// the rest. Compacting tape 1 onto an LTO-8 destination would leave the
/// version on two generations, which no one drive reads: the write is
/// refused, before the drive is touched, naming tape 2 and LTO-6, and the
/// source is not retired. Positive control: both tapes carried into the one
/// LTO-8 destination pass, and `compact-finish` retires both.
#[test]
fn a_head_compacted_to_another_generation_than_the_range_after_it_is_refused() {
    let mut h = range_only_home();
    h.volume("RNG-C");
    make_lto8(&h, "RNG-C");
    lto8_drive(&mut h);
    compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    let on_tape = h.tapes["RNG-C"].files.len();
    let err = try_write_full(&mut h, "RNG-C", Warn::Never)
        .expect_err("the head's destination is another generation than the range after it")
        .to_string();
    assert!(
        err.contains("volume \"RNG-C\" is LTO-8")
            && err.contains(&format!("volume \"{}\", which is LTO-6", R1[1]))
            && err.contains("ADR-0012 items 86 and 300")
            && err.contains("Nothing was written and the drive was not touched"),
        "{err}"
    );
    assert_nothing_written(&h, "RNG-C", on_tape);
    let finish = compact_finish(&h, R1[0])
        .expect_err("the source holds the only copy")
        .to_string();
    assert!(
        finish.contains("have no copy on another volume"),
        "{finish}"
    );
    assert_eq!(
        volume_status(&h.conn, R1[0]),
        "sealed",
        "nothing was retired"
    );

    // Both tapes of the version into the same destination: slices 1-2 and 3
    // join into the whole staging, which adjoins no range.
    compact_read_from(&h, R1[1]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "RNG-C", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "RNG-C").unwrap(),
        Vec::<_>::new(),
        "the destination holds the whole staging, not a range"
    );
    compact_finish(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    compact_finish(&h, R1[1]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(volume_status(&h.conn, R1[0]), "retired");
    assert_eq!(volume_status(&h.conn, R1[1]), "retired");
    assert_eq!(snapshot_status(&h.conn, B1), "current");
    assert_eq!(slice_copies(&h.conn, B1), [1, 1, 1]);
}

/// A carried middle run adjoins a range on each side. Tape 1 holds 1-2, tape
/// 2 slice 3 and tape 3 slices 4-5. Tape 1 is of the destination's
/// generation, so the direction item 86 had passes; tape 3 is not, and the
/// range that begins just after the run refuses it, naming tape 3.
#[test]
fn a_middle_run_compacted_to_another_generation_than_the_range_after_it_is_refused() {
    let mut h = Home::new(None, 1, "64K");
    let unit = "kumquat-zspan-delta";
    h.unit(TENANT_ONE, unit, files("delta-reel", &[50_000; 5], 9));
    h.stage(unit);
    assert_eq!(num_slices(&h.conn, unit), 5);
    for label in ["MD-T1", "MD-T2", "MD-T3", "MD-C"] {
        h.volume(label);
    }
    write_full(&mut h, "MD-T1", Warn::InSlice(unit, 2));
    write_full(&mut h, "MD-T2", Warn::InSlice(unit, 3));
    write_full(&mut h, "MD-T3", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "MD-T2").unwrap(),
        [range(unit, 3, 3)]
    );
    make_lto8(&h, "MD-T1");
    make_lto8(&h, "MD-C");
    lto8_drive(&mut h);
    compact_read_from(&h, "MD-T2").unwrap_or_else(|e| panic!("{e}"));
    let on_tape = h.tapes["MD-C"].files.len();
    let err = try_write_full(&mut h, "MD-C", Warn::Never)
        .expect_err("the range after the run is of another generation")
        .to_string();
    assert!(
        err.contains("volume \"MD-C\" is LTO-8")
            && err.contains("volume \"MD-T3\", which is LTO-6")
            && err.contains("ADR-0012 items 86 and 300"),
        "{err}"
    );
    assert_nothing_written(&h, "MD-C", on_tape);
    assert_eq!(volume_status(&h.conn, "MD-T2"), "sealed");

    // Positive control: once the range after it is of the destination's
    // generation too, the middle run is carried.
    make_lto8(&h, "MD-T3");
    write_full(&mut h, "MD-C", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "MD-C").unwrap(),
        [range(unit, 3, 3)]
    );
}

// ── #598: the low findings of area 8 ──

const S8: &str = "kumquat-zspan-sierra";
const S8_TAPES: [&str; 3] = ["SPL-1", "SPL-2", "SPL-3"];

/// 8-C2: a version of six slices at a copy target of 1 over three tapes, each
/// fully read back: 1-2, 3-4 and 5-6.
fn three_tape_span_home() -> Home {
    let mut h = Home::new(None, 1, "64K");
    h.unit(TENANT_ONE, S8, files("sierra-reel", &[50_000; 6], 13));
    h.stage(S8);
    assert_eq!(num_slices(&h.conn, S8), 6);
    for label in S8_TAPES {
        h.volume(label);
    }
    write_full(&mut h, S8_TAPES[0], Warn::InSlice(S8, 2));
    write_full(&mut h, S8_TAPES[1], Warn::InSlice(S8, 4));
    write_full(&mut h, S8_TAPES[2], Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, S8_TAPES[2]).unwrap(),
        [range(S8, 5, 6)]
    );
    h
}

/// #641 (ADR-0012 item 344): the compaction refusal counts the slices the
/// write would plan, as the write plans them. Tape 1 (1-2) is compacted,
/// tape 2's slices 3-4 are staged by `read-slices`, then tape 3 (5-6) is
/// compacted: the write plans 1-6, every slice of it staged, one unbroken
/// run. The refusal must not call 1, 2, 5, 6 a staging that does not join
/// while 3-4 sit staged between them, and the write then lays all six.
#[test]
fn a_compaction_read_whose_gap_is_already_staged_is_not_refused() {
    let mut h = three_tape_span_home();
    compact_read_from(&h, S8_TAPES[0]).unwrap_or_else(|e| panic!("{e}"));
    let mut store = copy_of(&h.tapes[S8_TAPES[1]]);
    recovery::read_slices(
        &h.conn,
        &h.config,
        S8_TAPES[1],
        S8,
        None,
        &mut store,
        ContactSite::new(
            &h.config,
            Operation::VolumeReadSlices,
            DEVICE,
            Medium::NoBackend,
        ),
    )
    .unwrap();
    compact_read_from(&h, S8_TAPES[2])
        .unwrap_or_else(|e| panic!("compact-read {}: {e}", S8_TAPES[2]));
    h.volume("SPL-C");
    write_full(&mut h, "SPL-C", Warn::Never);
    assert_eq!(
        laid_on(&h, "SPL-C"),
        (1..=6).map(|n| (S8.to_string(), n)).collect::<Vec<_>>(),
        "the write lays the run 1-6"
    );
}

const HEAD8: &str = "kumquat-alpha-hhh";
const TAIL8: &str = "kumquat-bravo-ttt";
const ORDER_TAPES: [&str; 3] = ["ORD-T1", "ORD-T2", "ORD-T3"];

const MID9: &str = "kumquat-mmm-whole";
const HEAD9: &str = "kumquat-zzz-head";
const TAIL9: &str = "kumquat-aaa-tail";
const ADDED9: &str = "kumquat-000-added";
const OWED9: &str = "kumquat-yyy-owed";
const ABC_TAPES: [&str; 3] = ["ABC-T1", "ABC-T2", "ABC-T3"];

/// A source holding A's tail (owed), C whole (queued) and B's head at its end
/// (owed): tape 2 of three. By name the order is A (`TAIL9`), C (`MID9`), B
/// (`HEAD9`), so a plain write laid tape 2 so; a compaction that took the
/// carried owed runs first would lay A, B, C.
fn tail_whole_head_home() -> Home {
    let mut h = Home::new(None, 1, "64K");
    h.unit(TENANT_ONE, TAIL9, files("tail-nine", &[50_000; 3], 31));
    h.stage(TAIL9);
    for label in ABC_TAPES {
        h.volume(label);
    }
    write_full(&mut h, ABC_TAPES[0], Warn::InSlice(TAIL9, 2));
    h.unit(TENANT_ONE, MID9, files("mid-nine", &[20_000], 32));
    h.stage(MID9);
    h.unit(TENANT_TWO, HEAD9, files("head-nine", &[50_000; 3], 33));
    h.stage(HEAD9);
    write_full(&mut h, ABC_TAPES[1], Warn::InSlice(HEAD9, 2));
    write_full(&mut h, ABC_TAPES[2], Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, ABC_TAPES[1]).unwrap(),
        [range(TAIL9, 3, 3), range(HEAD9, 1, 2)],
        "tape 2 holds A's tail, C whole, B's head"
    );
    h
}

/// The slices a volume holds in tape order: `(unit, slice number)`.
fn laid_on(h: &Home, label: &str) -> Vec<(String, i64)> {
    let mut stmt = h
        .conn
        .prepare(&format!(
            "SELECT u.name, sl.slice_number
               FROM write_positions wp
               JOIN writes w ON w.id = wp.write_id
               JOIN volumes v ON v.id = w.volume_id
               JOIN stage_slices sl ON sl.id = wp.stage_slice_id
               JOIN stage_sets ss ON ss.id = sl.stage_set_id
               JOIN snapshots s ON s.id = ss.snapshot_id
               JOIN units u ON u.id = s.unit_id
              WHERE v.label = ?1 AND wp.status = 'written'
                AND {holds_w}
              ORDER BY CAST(wp.position AS INTEGER)",
            holds_w = crate::policy::coverage::holds_slices("w")
        ))
        .unwrap();
    let rows = stmt
        .query_map(params![label], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    rows
}

fn a_c_b() -> Vec<(String, i64)> {
    vec![
        (TAIL9.to_string(), 3),
        (MID9.to_string(), 1),
        (HEAD9.to_string(), 1),
        (HEAD9.to_string(), 2),
    ]
}

/// Item 305 for a compaction: the same source, `compact-read` and
/// a compaction's write.
#[test]
fn a_compaction_lays_an_owed_and_a_queued_carried_set_in_the_sources_order() {
    let mut h = tail_whole_head_home();
    h.volume("ABC-C");
    compact_read_from(&h, ABC_TAPES[1]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "ABC-C", Warn::Never);
    assert_eq!(laid_on(&h, "ABC-C"), a_c_b());
}

// ── what a compaction's write takes, and what stops it ──

/// A compaction carries a run whose neighbour is held by a volume no full
/// readback covers (a quick confirm): a copy is what counts, and slice 3 was
/// never this compaction's.
#[test]
fn another_holder_without_a_full_readback_does_not_stop_a_compaction() {
    let mut h = Home::new(None, 1, "64K");
    h.unit(
        TENANT_ONE,
        B1,
        files("bravo-reel", &[50_000, 50_000, 50_000], 2),
    );
    h.stage(B1);
    for label in [R1[0], R1[1], "RNG-C"] {
        h.volume(label);
    }
    write_full(&mut h, R1[0], Warn::InSlice(B1, 2));
    h.write(R1[1], Warn::Never); // a quick confirm: write_verified = 0
    compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "RNG-C", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "RNG-C").unwrap(),
        [range(B1, 1, 2)]
    );
    compact_finish(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(slice_copies(&h.conn, B1), [1, 1, 1]);
}

/// A compaction whose destination ends early: `compact-finish` refuses while
/// the source alone holds a slice. The release after the write counts the
/// source's own copy, so it can take slices the next destination needs: the
/// way on is `compact-read` again, then a `volume write` onto another
/// cartridge. Then the source is retired and the unit restores from the two.
#[test]
fn a_compaction_whose_destination_ends_early_finishes_onto_another_cartridge() {
    for floor in [2, 1] {
        a_short_destination_is_followed_by_another(floor);
    }
}

fn a_short_destination_is_followed_by_another(floor: u32) {
    let mut h = Home::new(None, 1, "64K");
    h.unit(
        TENANT_ONE,
        B1,
        files("bravo-reel", &[50_000, 50_000, 50_000], 2),
    );
    h.stage(B1);
    for label in ["WHL-T1", "WHL-C1", "WHL-C2"] {
        h.volume(label);
    }
    write_full(&mut h, "WHL-T1", Warn::Never);
    h.config.defaults.min_copies = floor as _;
    compact_read_from(&h, "WHL-T1").unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "WHL-C1", Warn::InSlice(B1, 2));
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "WHL-C1").unwrap(),
        [range(B1, 1, 2)]
    );
    let err = compact_finish(&h, "WHL-T1")
        .expect_err("slice 3 is on the source alone")
        .to_string();
    assert!(
        err.contains("1 live slice(s) have no copy on another volume"),
        "{err}"
    );
    assert_eq!(volume_status(&h.conn, "WHL-T1"), "sealed");
    compact_read_from(&h, "WHL-T1").unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "WHL-C2", Warn::Never);
    let laid = laid_on(&h, "WHL-C2");
    assert_eq!(laid.last(), Some(&(B1.to_string(), 3)), "{laid:?}");
    compact_finish(&h, "WHL-T1").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(volume_status(&h.conn, "WHL-T1"), "retired");
    let mut b = bay(&h, "WHL-C1", &[Reply::Load("WHL-C2")]);
    let (r, dest) = restore(
        &h,
        B1,
        What::Unit,
        Some("WHL-C1"),
        &RestoreOptions::default(),
        &mut b,
    );
    r.unwrap_or_else(|e| panic!("restore: {e}"));
    assert_restored(&h, B1, dest.path());
}

/// The other holder is quarantined: slice 3 has no live holder and its staged
/// file was released, so the compaction's write owes a slice nothing can
/// write. It is refused before the tape is touched, and the source stays.
#[test]
fn a_quarantined_other_holder_refuses_a_compactions_write() {
    let mut h = range_only_home();
    h.conn
        .execute(
            "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = ?1",
            params![R1[1]],
        )
        .unwrap();
    h.volume("RNG-C");
    let on_tape = h.tapes["RNG-C"].files.len();
    compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    let err = try_write_full(&mut h, "RNG-C", Warn::Never)
        .expect_err("slice 3 is owed and nothing can write it")
        .to_string();
    assert!(err.contains("slice 3"), "{err}");
    assert_nothing_written(&h, "RNG-C", on_tape);
    compact_finish(&h, R1[0]).expect_err("the source alone holds 1-2");
    assert_eq!(volume_status(&h.conn, R1[0]), "sealed");
}

/// Slices already staged that the write would not plan (their copies meet
/// the floor and no source carries them) cannot make the run a compaction
/// writes break, so they do not refuse its read (8-C2). Tape 1's slices 1-2
/// are staged by `read-slices`, then tape 3 (5-6) is compacted: the write
/// lays only 5-6.
#[test]
fn staged_slices_the_write_would_not_plan_do_not_refuse_a_compaction() {
    let mut h = three_tape_span_home();
    let mut store = copy_of(&h.tapes[S8_TAPES[0]]);
    recovery::read_slices(
        &h.conn,
        &h.config,
        S8_TAPES[0],
        S8,
        None,
        &mut store,
        ContactSite::new(
            &h.config,
            Operation::VolumeReadSlices,
            DEVICE,
            Medium::NoBackend,
        ),
    )
    .unwrap();
    let read = compact_read_from(&h, S8_TAPES[2]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(read.slices_read, 2, "the two slices the source held");
    h.volume("SPL-C");
    write_full(&mut h, "SPL-C", Warn::Never);
    assert_eq!(
        recorded::recorded_ranges(&h.conn, "SPL-C").unwrap(),
        [range(S8, 5, 6)],
        "the run the source held, and only it"
    );
}

/// 8-3: a compaction lays the stagings in the order the source held them
/// (`volume-format-v3.md` §5.4), owed runs both, and not in unit-name order.
#[test]
fn a_compaction_lays_the_carried_stagings_in_the_order_the_source_held_them() {
    let mut h = Home::new(None, 1, "64K");
    h.unit(TENANT_ONE, TAIL8, files("tail-reel", &[50_000; 3], 21));
    h.stage(TAIL8);
    for label in ORDER_TAPES {
        h.volume(label);
    }
    write_full(&mut h, ORDER_TAPES[0], Warn::InSlice(TAIL8, 2));
    h.unit(TENANT_TWO, HEAD8, files("head-reel", &[50_000; 3], 22));
    h.stage(HEAD8);
    write_full(&mut h, ORDER_TAPES[1], Warn::InSlice(HEAD8, 2));
    write_full(&mut h, ORDER_TAPES[2], Warn::Never);
    let source = [
        (TAIL8.to_string(), 3),
        (HEAD8.to_string(), 1),
        (HEAD8.to_string(), 2),
    ];
    assert_eq!(laid_on(&h, ORDER_TAPES[1]), source, "the tail first");
    h.volume("ORD-C");
    compact_read_from(&h, ORDER_TAPES[1]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "ORD-C", Warn::Never);
    assert_eq!(laid_on(&h, "ORD-C"), source, "the source's order");
}

/// Item 305: whatever else is staged goes onto a compaction's tape after
/// every carried set, owed first (item 289's order among them): a set with
/// its tail owed (`OWED9`, a range on another tape) before a set queued
/// (`ADDED9`, first by name).
#[test]
fn the_sets_staged_beside_a_compaction_follow_every_carried_set_owed_first() {
    let mut h = tail_whole_head_home();
    h.volume("ABC-T4");
    h.unit(TENANT_ONE, OWED9, files("owed-nine", &[50_000; 3], 34));
    h.stage(OWED9);
    write_full(&mut h, "ABC-T4", Warn::InSlice(OWED9, 2));
    h.unit(TENANT_TWO, ADDED9, files("added-nine", &[20_000], 35));
    h.stage(ADDED9);
    h.volume("ABC-C");
    compact_read_from(&h, ABC_TAPES[1]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "ABC-C", Warn::Never);
    let mut expected = a_c_b();
    expected.push((OWED9.to_string(), 3));
    expected.push((ADDED9.to_string(), 1));
    assert_eq!(laid_on(&h, "ABC-C"), expected);
}

// ── the by-hand way onto the source's own cartridge ──

/// `volume retire`, `--yes`.
fn retire(h: &Home, label: &str) -> Result<()> {
    crate::cli::volume::volume_retire(
        &h.conn,
        &h.config,
        label,
        crate::cli::Globals {
            yes: true,
            ..crate::cli::Globals::default()
        },
    )
}

/// What `cartridge erase` of `label`'s cartridge leaves: the cartridge
/// blank, the volume erased, the cartridge available (the real erase needs a
/// drive).
fn erase_cartridge_of(h: &mut Home, label: &str) {
    let c = &h.conn;
    let volume = volume_id(c, label);
    assert!(
        crate::policy::coverage::is_given_up(c, volume).unwrap(),
        "`cartridge erase` refuses a volume still in service"
    );
    let barcode = format!("{label}-STK");
    let (cartridge, was): (i64, String) = c
        .query_row(
            "SELECT id, status FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let tx = c.unchecked_transaction().unwrap();
    crate::destructive::record_cartridge_erased(
        &tx,
        crate::destructive::ErasedBy::TheErase,
        (cartridge, &barcode, &was),
        &[(volume, "retired")],
        "available",
        None,
    )
    .unwrap();
    tx.commit().unwrap();
    h.tapes.insert(label.to_string(), MemStore::new(BS));
}

/// `volume init LABEL` on `source`'s erased cartridge.
fn init_on_cartridge_of(h: &mut Home, source: &str, label: &str) {
    let mut medium = h.tapes.remove(source).expect("the cartridge's medium");
    write::volume_init(
        &h.conn,
        &h.config,
        write::InitRequest {
            label,
            flags: write::WriteFlags::default(),
            generation: None,
            cartridge: write::CartridgeNaming {
                cartridge: Some(&format!("{source}-STK")),
                barcode: None,
            },
        },
        write::WriteDrive::over(DEVICE, BS, &mut medium),
    )
    .unwrap_or_else(|e| panic!("volume init {label}: {e}"));
    h.tapes.insert(label.to_string(), medium);
}

/// The operator guide's "Compacting in place": `compact-read`, `volume
/// retire`, `cartridge erase`, then a write onto the same cartridge, of a
/// source whose every slice another volume holds. The source holds a unit
/// whole or a range of it, and the copies left after the retirement are below
/// the floor or meet it: the new volume holds what the source held, and the
/// unit restores from it. Proven on virtual tape too (2026-12-23), with the
/// real `cartridge erase`.
#[test]
fn a_volume_with_another_copy_is_compacted_onto_its_own_cartridge_by_hand() {
    for (span, floor_after) in [(false, 2), (false, 1), (true, 2), (true, 1)] {
        let what = format!("span {span}, floor {floor_after}");
        let mut h = Home::new(None, 2, "64K");
        h.unit(TENANT_ONE, B1, files("bravo-reel", &[50_000; 3], 2));
        h.stage(B1);
        let tapes: &[&str] = if span {
            &["HND-A", "HND-B", "HND-A2"]
        } else {
            &["HND-A", "HND-B"]
        };
        for (i, label) in tapes.iter().enumerate() {
            h.volume(label);
            let warn = if span && i == 0 {
                Warn::InSlice(B1, 2)
            } else {
                Warn::Never
            };
            write_full(&mut h, label, warn);
        }
        assert_eq!(slice_copies(&h.conn, B1), [2, 2, 2], "{what}");
        assert_eq!(slices_in_staging(&h), 0, "{what}: released");
        h.config.defaults.min_copies = floor_after;

        compact_read_from(&h, "HND-A").unwrap_or_else(|e| panic!("{what}: {e}"));
        retire(&h, "HND-A").unwrap_or_else(|e| panic!("{what}: {e}"));
        erase_cartridge_of(&mut h, "HND-A");
        init_on_cartridge_of(&mut h, "HND-A", "HND-N");
        write_full(&mut h, "HND-N", Warn::Never);
        let held: Vec<_> = (1..=if span { 2 } else { 3 })
            .map(|n| (B1.to_string(), n))
            .collect();
        assert_eq!(laid_on(&h, "HND-N"), held, "{what}: what the source held");
        assert_eq!(slice_copies(&h.conn, B1), [2, 2, 2], "{what}");
        assert_eq!(volume_status(&h.conn, "HND-A"), "erased", "{what}");
        // The new volume alone, or with the span's other tape.
        h.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = 'HND-B'",
                [],
            )
            .unwrap();
        let after: &[Reply] = if span { &[Reply::Load("HND-A2")] } else { &[] };
        let mut b = bay(&h, "HND-N", after);
        let (r, dest) = restore(
            &h,
            B1,
            What::Unit,
            Some("HND-N"),
            &RestoreOptions::default(),
            &mut b,
        );
        r.unwrap_or_else(|e| panic!("{what}: restore: {e}"));
        assert_restored(&h, B1, dest.path());
    }
}

/// Where the source alone holds a slice there is no way onto its own
/// cartridge: `volume retire` refuses, `--yes` or not, before anything is
/// lost, and the staged slices go onto another cartridge.
#[test]
fn a_volume_holding_the_only_copy_is_not_compacted_in_place() {
    let mut h = range_only_home();
    compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    let err = retire(&h, R1[0]).expect_err("the only copy").to_string();
    assert!(err.contains("LAST eligible copy"), "{err}");
    assert_eq!(volume_status(&h.conn, R1[0]), "sealed");
    h.volume("RNG-C");
    write_full(&mut h, "RNG-C", Warn::Never);
    retire(&h, R1[0]).unwrap_or_else(|e| panic!("another copy exists now: {e}"));
}

// ── a `volume rewrite` an earlier tapectl left unfinished ──

/// Where `volume rewrite` (until 2.4.0) could stop once its source was
/// retired, as the catalog shows it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Stop {
    /// The erase failed or never ran.
    Retired,
    /// The cartridge erased, no new volume yet.
    Erased,
    /// The new volume initialised, its write failed or never ran.
    Initialized,
    /// The new volume sealed short of the slices.
    Short,
}

/// Compare by hand with what the command itself left (it ran, before its
/// removal, over the same home): the source retired by an event that names
/// it, the slices staged under `compact-<SOURCE>`, and its two rows.
fn left_by_a_rewrite(stop: Stop) -> Home {
    let mut h = range_only_home();
    compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    let source = volume_id(&h.conn, R1[0]);
    let state = match stop {
        Stop::Retired => "retired",
        Stop::Erased => "erased",
        Stop::Initialized | Stop::Short => "initialized",
    };
    h.conn
        .execute(
            "UPDATE volumes SET status = 'retired' WHERE id = ?1",
            params![source],
        )
        .unwrap();
    h.conn
        .execute(
            "INSERT INTO events (entity_type, entity_id, entity_label, action, field,
                                 old_value, new_value, details)
             VALUES ('volume', ?1, ?2, 'retired', 'status', 'sealed', 'retired', ?3)",
            params![
                source,
                R1[0],
                r#"{"by":"volume rewrite","consent":"typed_flag","destination":"RNG-N"}"#
            ],
        )
        .unwrap();
    h.conn
        .execute(
            "UPDATE cartridges SET status = 'pending_erase' WHERE barcode = 'RNG-T1-STK'",
            [],
        )
        .unwrap();
    h.conn
        .execute(
            "INSERT INTO pending_rewrites (source_volume_id, destination_label, consent, state,
                                           window_opened_at)
             VALUES (?1, 'RNG-N', 'typed_flag', ?2, datetime('now'))",
            params![source, state],
        )
        .unwrap();
    h.conn
        .execute(
            "INSERT INTO pending_rewrite_sets (rewrite_id, stage_set_id) VALUES (?1, ?2)",
            params![h.conn.last_insert_rowid(), stage_set_of(&h.conn, B1)],
        )
        .unwrap();
    if stop != Stop::Retired {
        erase_cartridge_of(&mut h, R1[0]);
    }
    if matches!(stop, Stop::Initialized | Stop::Short) {
        init_on_cartridge_of(&mut h, R1[0], "RNG-N");
    }
    if stop == Stop::Short {
        try_write_full(&mut h, "RNG-N", Warn::InSlice(B1, 1)).unwrap();
    }
    h
}

/// A catalog that holds an unfinished rewrite has a way on with the ordinary
/// commands, from every step it could stop at, whatever the volume held
/// alone: the staged slices are a `volume write`'s to take. The two tables
/// that recorded it are read by nothing.
#[test]
fn a_rewrite_left_unfinished_is_finished_by_an_ordinary_write() {
    for stop in [Stop::Retired, Stop::Erased, Stop::Initialized, Stop::Short] {
        let mut h = left_by_a_rewrite(stop);
        // The new volume of the rewrite where it stands ready, else another.
        let dest = match stop {
            Stop::Erased => {
                init_on_cartridge_of(&mut h, R1[0], "RNG-N");
                "RNG-N"
            }
            Stop::Initialized => "RNG-N",
            Stop::Retired | Stop::Short => {
                h.volume("RNG-X");
                "RNG-X"
            }
        };
        write_full(&mut h, dest, Warn::Never);
        assert_eq!(
            laid_on(&h, dest),
            [(B1.to_string(), 1), (B1.to_string(), 2)],
            "{stop:?}: the slices the source held alone"
        );
        assert_eq!(slices_in_staging(&h), 0, "{stop:?}: staging is released");
        assert_eq!(snapshot_status(&h.conn, B1), "current", "{stop:?}");
        let mut b = bay(&h, dest, &[Reply::Load(R1[1])]);
        let (r, to) = restore(
            &h,
            B1,
            What::Unit,
            Some(dest),
            &RestoreOptions::default(),
            &mut b,
        );
        r.unwrap_or_else(|e| panic!("{stop:?}: restore: {e}"));
        assert_restored(&h, B1, to.path());
    }
}

/// The staging lost as well, while the retired source's tape is not yet
/// erased: a retired volume still reads, so `volume compact-read` stages its
/// slices again.
#[test]
fn a_rewrite_that_stopped_before_its_erase_is_read_again_from_its_source() {
    let mut h = left_by_a_rewrite(Stop::Retired);
    let staged =
        std::path::Path::new(&h.config.staging.directory).join(format!("compact-{}", R1[0]));
    assert!(staged.is_dir(), "{staged:?}");
    std::fs::remove_dir_all(&staged).unwrap();
    assert_eq!(slices_in_staging(&h), 0);
    h.volume("RNG-X");
    compact_read_from(&h, R1[0]).unwrap_or_else(|e| panic!("{e}"));
    write_full(&mut h, "RNG-X", Warn::Never);
    assert_eq!(slice_copies(&h.conn, B1), [1, 1, 1]);
}
