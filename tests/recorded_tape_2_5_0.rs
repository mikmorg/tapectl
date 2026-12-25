//! The recorded 2.5.0 tapes (ADR-0012 item 371): two small tapes written by tapectl 2.5.0 on
//! mhvtl drives, kept under `tests/fixtures/recorded-2.5.0/` (the second in `tape-2/`), which
//! every later build must read, as `recorded-2.0.0` and `recorded-2.2.0`.
//!
//! WHAT THEY HOLD. The first holds what `recorded-2.2.0` holds, made from the same source trees,
//! and the first two slices of `charlie-span`, a unit its plan stopped inside, as a full tape's
//! does; the second holds the rest of it. A file of `charlie-span` was left out by a pattern.
//! From 2.5.0 the tapes state when a version was taken, what it left out and which tapectl
//! staged it.
//!
//! WHAT IT PROVES, with no device and no environment variable: every check
//! `tests/recorded_tape.rs` makes, of the first tape; and that both tapes rebuild into one
//! catalog that knows `charlie-span` whole and what it left out, and that the tape's own
//! RESTORE.sh and the tree's restore it across the two. tapectl's own restore across them is
//! `the_recorded_2_5_0_unit_restores_across_its_two_tapes` in `src/volume/span_proofs.rs`.
//!
//! THE RULE. This fixture is never re-recorded to make a test pass. A later build that cannot
//! read it has broken the format, and that is the owner's decision, as a change to a byte pin
//! (`tests/on_tape_golden.rs`) is.

#[path = "common/heir/mod.rs"]
mod heir;
#[path = "common/recorded/mod.rs"]
mod recorded;

use std::path::Path;

use heir::Heir;
use recorded::V2_5_0 as TAPE;

/// The second tape's label.
const SECOND: &str = "REC-0002";
/// The unit across both, and the file its pattern left out.
const SPANNING: &str = "charlie-span";
const LEFT_OUT: &str = "copying.partial";

#[test]
fn recorded_md_names_the_tar_that_made_the_tape() {
    recorded::recorded_md_names_the_tar_that_made_the_tape(&TAPE);
}

#[test]
fn catalog_rebuild_from_the_recorded_tape_matches_expected() {
    recorded::catalog_rebuild_from_the_recorded_tape_matches_expected(&TAPE);
}

#[test]
fn restore_unit_of_every_recorded_unit_gives_what_expected_says() {
    recorded::restore_unit_of_every_recorded_unit_gives_what_expected_says(&TAPE);
}

#[test]
fn restore_file_of_one_recorded_file_gives_what_expected_says() {
    recorded::restore_file_of_one_recorded_file_gives_what_expected_says(&TAPE);
}

#[test]
fn volume_verify_passes_on_the_recorded_tape() {
    recorded::volume_verify_passes_on_the_recorded_tape(&TAPE);
}

#[test]
fn the_recorded_tapes_own_restore_sh_restores_every_unit() {
    recorded::the_recorded_tapes_own_restore_sh_restores_every_unit(&TAPE);
}

#[test]
fn the_trees_restore_sh_restores_every_unit_of_the_recorded_tape() {
    recorded::the_trees_restore_sh_restores_every_unit_of_the_recorded_tape(&TAPE);
}

fn second_tape() -> Vec<Vec<u8>> {
    recorded::tape_files_in(&TAPE.dir().join("tape-2"))
}

/// The first tape alone gives the unit's first slices, and no copy of it;
/// with the second the version is whole, and its left-out list names the file.
#[test]
fn both_tapes_rebuild_the_unit_across_them_and_what_it_left_out() {
    let (home, _first, _) = recorded::rebuilt(&TAPE);
    let slices = |c: &rusqlite::Connection| -> Vec<(String, i64)> {
        c.prepare(
            "SELECT v.label, sl.slice_number FROM write_positions p
               JOIN writes w ON w.id = p.write_id
               JOIN volumes v ON v.id = w.volume_id
               JOIN stage_slices sl ON sl.id = p.stage_slice_id
               JOIN stage_sets ss ON ss.id = sl.stage_set_id
               JOIN snapshots s ON s.id = ss.snapshot_id
               JOIN units u ON u.id = s.unit_id
              WHERE u.name = ?1 ORDER BY sl.slice_number",
        )
        .unwrap()
        .query_map([SPANNING], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let status = |c: &rusqlite::Connection| -> String {
        c.query_row(
            "SELECT s.status FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
            [SPANNING],
            |r| r.get(0),
        )
        .unwrap()
    };
    let first = "REC-0001".to_string();
    assert_eq!(slices(&home.conn), [(first.clone(), 1), (first.clone(), 2)]);
    assert_eq!(status(&home.conn), "staged", "half of it is no copy");

    let mut second = recorded::store_of(second_tape());
    recorded::rebuild_tape(&home, &mut second, &TAPE, SECOND);
    let both = slices(&home.conn);
    assert_eq!(both[..2], [(first.clone(), 1), (first, 2)]);
    assert!(both.len() > 2, "{both:?}");
    for (i, (label, n)) in both.iter().enumerate().skip(2) {
        assert_eq!((label.as_str(), *n), (SECOND, i as i64 + 1), "{both:?}");
    }
    assert_eq!(status(&home.conn), "current", "the two tapes hold it whole");

    let left_out: Vec<String> = home
        .conn
        .prepare(
            "SELECT l.path FROM snapshot_left_out l JOIN snapshots s ON s.id = l.snapshot_id
               JOIN units u ON u.id = s.unit_id WHERE u.name = ?1",
        )
        .unwrap()
        .query_map([SPANNING], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(left_out, [LEFT_OUT]);
}

/// `script` restores the unit across both cartridges, asking for the second
/// once; the result is what EXPECTED says, without the file left out.
fn script_restores_across(script: &[u8], what: &str) {
    let want = recorded::expected(&TAPE);
    let keys = recorded::recorded_keys(&TAPE);
    let keys: Vec<(&'static str, &Path)> = keys.iter().map(|(n, p)| (*n, p.as_path())).collect();
    let first = recorded::tape_files(&TAPE);
    let h = Heir::recorded(&first, script, &want.tape.label, &keys);
    h.shelve(SECOND, &second_tape());
    let [unit] = want.spanning_unit.as_slice() else {
        panic!("one unit across both tapes")
    };
    assert_eq!(unit.name, SPANNING);
    let dest = h.dest("out");
    let key = h.keys["tenant-alpha"].to_string_lossy().into_owned();
    let to = dest.to_string_lossy().into_owned();
    let args = ["--restore", "--key", &key, "--to", &to, "--unit", SPANNING];
    let out = h.run_prompted(&args, |k, text| {
        assert_eq!(k, 1, "{what}: one cartridge change: {text}");
        h.load(SECOND);
        Some(String::new())
    });
    assert_eq!(out.code, 0, "{what}: {}", out.all());
    assert!(
        out.stdout.contains("RESTORE COMPLETE"),
        "{what}: {}",
        out.all()
    );
    recorded::assert_unit_restored(&TAPE, unit, &dest, what);
    assert!(!dest.join(LEFT_OUT).exists(), "{what}");
}

#[test]
fn the_tapes_own_restore_sh_restores_the_unit_across_both() {
    let mut script = recorded::tape_files(&TAPE)[2].clone();
    while script.last() == Some(&0) {
        script.pop();
    }
    script_restores_across(&script, "the tape's own RESTORE.sh");
}

#[test]
fn the_trees_restore_sh_restores_the_unit_across_both() {
    script_restores_across(
        tapectl::volume::heir::RESTORE_SH.as_bytes(),
        "the tree's RESTORE.sh",
    );
}
