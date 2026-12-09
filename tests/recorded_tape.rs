//! The recorded tape (#552, plan T6.4): a small tape written by tapectl 2.0.0 on an mhvtl
//! drive, kept under `tests/fixtures/recorded-2.0.0/`, which every later build must read.
//!
//! WHAT IT HOLDS. Sixteen tape files, File 0 to the seal, each as the heir reads it (block
//! padded to 524,288 bytes): two tenants, the operator and the escrow recipient; a unit of
//! three slices whose root has mode 0750 and which has a nested folder, an empty file, an
//! empty folder, a name with a non-ASCII letter, a hard link and a symbolic link; and a zstd
//! unit and a gzip unit (each unit's own `.tapectl-unit.toml` is a member too). It was written through the real staging path (`stage create`: GNU
//! tar, the cut at member starts, each slice compressed alone, age) and `volume write`.
//! `RECORDED.md` names the tapectl commit, the tar that made it (GNU tar 1.35), the drive
//! emulation and the command line; `EXPECTED.toml` says what the tape holds, made from the
//! source trees alone; `keys/` holds test keys made for this fixture alone.
//!
//! WHAT IT PROVES, with no device and no environment variable: the candidate's catalog
//! rebuild from the tape matches EXPECTED; `restore unit` of every unit gives every path
//! with its recorded kind, size and sha256 and the root's mode; `volume verify` passes;
//! and the tape's OWN RESTORE.sh (File 2 of the fixture, never the tree's) restores every
//! unit under the heir harness, `mt` and `dd` standing in for the drive and serving the
//! fixture's tape files. The TREE's RESTORE.sh restores every unit of it too (ADR-0012 item
//! 317): one copy of the script serves every tape, so a later script reads this older tape.
//!
//! THE RULE. This fixture is never re-recorded to make a test pass. A later build that
//! cannot read it has broken the format, and that is the CTO's decision, as a change to a
//! byte pin (`tests/on_tape_golden.rs`) is. A failure here names the fixture file it
//! concerns; the answer is to find what the build changed, never to record again.
//!
//! THE CHECKS live in `tests/common/recorded/mod.rs`, shared with `tests/recorded_tape_2_2_0.rs`
//! (the post-quantum tape tapectl 2.2.0 wrote, `tests/fixtures/recorded-2.2.0/`); each test
//! here runs one of them against this fixture and keeps the name it has always had.

#[path = "common/heir/mod.rs"]
mod heir;
#[path = "common/recorded/mod.rs"]
mod recorded;

use recorded::V2_0_0 as TAPE;

// ---- the fixture itself ----

/// The fixture says what made it: the tapectl, the GNU tar (the test names it), the drive.
#[test]
fn recorded_md_names_the_tar_that_made_the_tape() {
    recorded::recorded_md_names_the_tar_that_made_the_tape(&TAPE);
}

// ---- tapectl reads it ----

/// `catalog rebuild` from the tape gives the catalog EXPECTED describes: the volume, the
/// tenants, every unit under its tenant at its version and with its compression, and each
/// unit's file rows (every path with its kind, size and sha256, and no other).
#[test]
fn catalog_rebuild_from_the_recorded_tape_matches_expected() {
    recorded::catalog_rebuild_from_the_recorded_tape_matches_expected(&TAPE);
}

/// `restore unit` of every unit, over the fixture's files with the catalog rebuilt from them,
/// gives every path with its recorded kind, size and sha256, and the root's mode.
#[test]
fn restore_unit_of_every_recorded_unit_gives_what_expected_says() {
    recorded::restore_unit_of_every_recorded_unit_gives_what_expected_says(&TAPE);
}

/// `restore file` of a nested file and of the hard link's second name, over the fixture's files:
/// each comes back as a regular file with its recorded size and sha256.
#[test]
fn restore_file_of_one_recorded_file_gives_what_expected_says() {
    recorded::restore_file_of_one_recorded_file_gives_what_expected_says(&TAPE);
}

/// `volume verify` (the full tier) passes on the recorded tape: every file reads and matches.
#[test]
fn volume_verify_passes_on_the_recorded_tape() {
    recorded::volume_verify_passes_on_the_recorded_tape(&TAPE);
}

// ---- the heir reads it ----

/// The tape's OWN RESTORE.sh (File 2 of the fixture, not the tree's), run under the heir
/// harness with the fixture's tape files served as `FAKE_FILES`, restores every unit; the
/// result is checked against EXPECTED as tapectl's restore is.
#[test]
fn the_recorded_tapes_own_restore_sh_restores_every_unit() {
    recorded::the_recorded_tapes_own_restore_sh_restores_every_unit(&TAPE);
}

/// The TREE's RESTORE.sh (`src/volume/heir/RESTORE.sh`, the bytes this build writes as File 2
/// of a new tape), run on the recorded tape's files, restores every unit (ADR-0012 item 317):
/// one copy of the script serves every tape, so a later script reads this older tape.
#[test]
fn the_trees_restore_sh_restores_every_unit_of_the_recorded_tape() {
    recorded::the_trees_restore_sh_restores_every_unit_of_the_recorded_tape(&TAPE);
}

/// The tree's RESTORE.sh on the recorded 2.0.0 tape, which requires nothing, with its X25519
/// keys and an `age` that says 1.2.1: no age check runs and the unit is restored, with no word
/// about age (a tape tapectl 2.0 or 2.1 wrote reads with any age that reads its keys). The
/// post-quantum key check (HEIR-1, ADR-0012 item 339) does not fire on an X25519 key.
#[test]
fn the_trees_restore_sh_reads_the_recorded_tape_with_an_age_saying_1_2_1() {
    let files = recorded::tape_files(&TAPE);
    let want = recorded::expected(&TAPE);
    let u = &want.unit[0];
    let keys = recorded::recorded_keys(&TAPE);
    let key_refs: Vec<(&'static str, &std::path::Path)> =
        keys.iter().map(|(n, p)| (*n, p.as_path())).collect();
    let h = heir::Heir::recorded(
        &files,
        tapectl::volume::heir::RESTORE_SH.as_bytes(),
        &want.tape.label,
        &key_refs,
    );
    let real = heir::heir_age_binary();
    h.put_tool(
        "age",
        &format!(
            "#!/bin/bash\nif [ \"${{1:-}}\" = --version ]; then echo 1.2.1; exit 0; fi\nexec {} \"$@\"\n",
            real.display()
        ),
    );
    let key = h.keys[recorded::key_name_of(&TAPE, &u.tenant)]
        .to_string_lossy()
        .into_owned();
    let dest = h.dest("out");
    let out = h.run(&[
        "--restore",
        "--key",
        &key,
        "--to",
        dest.to_str().unwrap(),
        "--unit",
        &u.name,
    ]);
    assert_eq!(out.code, 0, "{}", out.all());
    assert!(
        !out.stderr.contains("post-quantum") && !out.stderr.contains("age 1.3"),
        "{}",
        out.stderr
    );
    recorded::assert_unit_restored(&TAPE, u, &dest, "the tree's RESTORE.sh, age saying 1.2.1");
}
