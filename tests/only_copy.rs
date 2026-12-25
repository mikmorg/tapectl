//! A version staged, on no tape, that may not be stageable again: every
//! command that deletes its slices, or names one that does, says that they
//! may be the only copy of its data, and names their write first; and `audit`
//! says that a newest version on no tape is on no tape. The tape is rows a
//! write would have left; every command after them is the real binary's.

#[path = "common/cli.rs"]
mod cli;
use cli::{count, db, init_home, ok, run, shown, stderr, stdout};

use std::path::{Path, PathBuf};

const ONLY: &str = "THE STAGED FILES MAY BE THE ONLY COPY of solo v";

/// A home with unit `solo`, its v1 staged, in the folder returned.
fn staged() -> (tempfile::TempDir, PathBuf) {
    let home = init_home(&["--operator", "op"]);
    let dir = home.path().join("solo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let init = ["unit", "init", dir.to_str().unwrap()];
    ok(
        home.path(),
        &[&init[..], &["--tenant", "op", "--name", "solo"]].concat(),
    );
    ok(home.path(), &["snapshot", "create", "solo"]);
    ok(home.path(), &["stage", "create", "solo"]);
    (home, dir)
}

/// The rows a write of v`version` to `label` leaves: `sealed` and complete, or
/// stopped before its first slice.
fn write_rows(home: &Path, label: &str, version: i64, sealed: bool) {
    let (volume, write, position) = match sealed {
        true => ("sealed", "completed", "written"),
        false => ("initialized", "interrupted", "pending"),
    };
    db(home)
        .execute_batch(&format!(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status)
                  VALUES ('{label}', 'lto', 'lto0', 'LTO-6', 2500000000000, '{volume}');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                  SELECT ss.id, s.id, v.id, '{write}'
                    FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id, volumes v
                   WHERE s.version = {version} AND v.label = '{label}';
             INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                  SELECT w.id, sl.id, '5', '{position}'
                    FROM writes w JOIN stage_slices sl ON sl.stage_set_id = w.stage_set_id
                    JOIN volumes v ON v.id = w.volume_id
                   WHERE v.label = '{label}';
             INSERT INTO verification_sessions (volume_id, verify_type, completed_at, outcome)
                  SELECT id, 'full', datetime('now'), 'passed' FROM volumes
                   WHERE label = '{label}' AND {sealed};
             UPDATE snapshots SET status = 'current' WHERE version = {version} AND {sealed};",
        ))
        .unwrap();
}

fn slices(home: &Path) -> i64 {
    count(
        &db(home),
        "SELECT COUNT(*) FROM stage_slices WHERE staging_path IS NOT NULL",
    )
}

/// `said` has the sentence, and before `deletes` where that is there.
fn says_it_first(said: &str, deletes: &str) {
    let only = said.find(ONLY).unwrap_or_else(|| panic!("in: {said}"));
    let deletes = said
        .find(deletes)
        .unwrap_or_else(|| panic!("{deletes:?} in: {said}"));
    assert!(only < deletes, "{said}");
}

#[test]
fn every_command_that_deletes_or_names_a_deletion_says_it() {
    let (home, dir) = staged();
    let home = home.path();
    write_rows(home, "TAPE1", 1, false);

    // Control: with the folder as it was, the version can be staged again.
    for args in [
        &["unit", "remove", "solo"][..],
        &["stage", "clean"],
        &["stage", "create", "solo", "--version", "1"],
    ] {
        let out = run(home, args);
        assert!(!shown(&out).contains(ONLY), "{args:?}: {}", shown(&out));
    }
    std::fs::remove_dir_all(&dir).unwrap();

    // `unit remove`: the write that is open goes on, and only then the rest.
    let said = stderr(&run(home, &["unit", "remove", "solo"]));
    says_it_first(&said, "tapectl volume abort TAPE1");
    assert!(
        said.contains("`tapectl volume resume TAPE1` puts them on a tape instead"),
        "{said}"
    );
    assert!(said.contains("Only if that data is not wanted: "), "{said}");

    // A bare `stage clean` says why it kept the set.
    let said = stdout(&ok(home, &["stage", "clean"]));
    assert!(
        said.contains("cleaned 0 stage sets") && said.contains("(solo v1) kept: "),
        "{said}"
    );
    says_it_first(&said, "tapectl stage clean --unit solo --version 1 --force");
    // An unscoped `--force` keeps it, for the resume.
    let said = shown(&ok(home, &["stage", "clean", "--force"]));
    assert!(said.contains(ONLY) && !said.contains("Deleting"), "{said}");

    // `volume abort`: once it is done, that session is no longer the way on.
    let said = stdout(&ok(home, &["--yes", "volume", "abort", "TAPE1"]));
    assert!(
        said.contains(ONLY) && said.contains("`tapectl volume write <LABEL>` puts them"),
        "{said}"
    );
    let said = stderr(&run(home, &["unit", "remove", "solo"]));
    says_it_first(&said, "tapectl snapshot delete solo --version 1 --force");
    assert!(
        said.contains("`tapectl volume write <LABEL>` puts them"),
        "{said}"
    );
    let said = stderr(&run(home, &["stage", "create", "solo", "--version", "1"]));
    assert!(said.contains(ONLY), "{said}");

    // `snapshot delete`: refused, previewed, done.
    let delete = ["snapshot", "delete", "solo", "--version", "1"];
    let out = run(home, &delete);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(stderr(&out).contains(ONLY), "{}", shown(&out));
    let forced = [&delete[..], &["--force"]].concat();
    let out = ok(home, &[&["--dry-run"], &forced[..]].concat());
    assert!(stderr(&out).contains(ONLY), "{}", shown(&out));
    assert_eq!(slices(home), 1);
    // `--force` alone is not the word for it.
    let out = run(home, &forced);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(
        stderr(&out).contains(ONLY) && stderr(&out).contains("re-run with --yes"),
        "{}",
        shown(&out)
    );
    assert_eq!(slices(home), 1);
    let out = ok(home, &[&["--yes"], &forced[..]].concat());
    assert!(
        stderr(&out).contains(ONLY) && stderr(&out).contains("Deleting them now"),
        "{}",
        shown(&out)
    );
    assert_eq!(slices(home), 0);
}

/// `stage clean --force`, by unit and over all: with the only copy in its
/// scope it asks, and `--yes` answers; else it just releases.
#[test]
fn stage_clean_force_says_what_it_deletes() {
    for args in [
        &["stage", "clean", "--force"][..],
        &["stage", "clean", "--force", "--unit", "solo"],
        &["--json", "stage", "clean", "--force", "--unit", "solo"],
    ] {
        for folder in [true, false] {
            let (home, dir) = staged();
            let home = home.path();
            if !folder {
                std::fs::remove_dir_all(&dir).unwrap();
            }
            let out = run(home, args);
            let said = stderr(&out);
            assert_eq!(said.contains(ONLY), !folder, "{args:?}: {}", shown(&out));
            if !folder {
                assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
                assert!(said.contains("re-run with --yes"), "{args:?}: {said}");
                assert_eq!(slices(home), 1, "{args:?}: refused, and all there");
                let out = ok(home, &[&["--yes"], args].concat());
                assert!(stderr(&out).contains(ONLY), "{args:?}: {}", shown(&out));
            }
            assert_eq!(slices(home), 0, "{args:?}");
        }
    }
}

/// v1 on a tape, v2 staged: `audit` names v2 and its write, and exits 1, the
/// folder there or not; with the folder gone it does not say the tapes have
/// all there is. Written, it is clean again.
#[test]
fn audit_names_a_newest_version_that_is_only_staged() {
    let (home, dir) = staged();
    let home = home.path();
    ok(home, &["config", "set", "defaults.min_copies", "1"]);
    write_rows(home, "TAPE1", 1, true);
    ok(home, &["stage", "clean"]);
    let audit = || {
        let out = run(home, &["audit", "--action-plan", "--unit", "solo"]);
        (out.status.code(), stdout(&out))
    };
    let (code, said) = audit();
    assert_eq!(code, Some(0), "control: {said}");

    std::fs::write(dir.join("g.txt"), "y").unwrap();
    ok(home, &["snapshot", "create", "solo"]);
    ok(home, &["stage", "create", "solo"]);
    const WRITE: &str = "fix: tapectl volume write <NEW-LABEL> --init ";
    const NAMED: &str = "[dirty] solo: v2, the newest version, is staged and on no tape";
    let (code, said) = audit();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(NAMED) && said.contains(WRITE), "{said}");

    std::fs::rename(&dir, home.join("away")).unwrap();
    let (code, said) = audit();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(NAMED) && said.contains(WRITE), "{said}");
    assert!(
        said.contains("[source_missing] solo: ") && said.contains("v2 is only in staging"),
        "{said}"
    );
    assert!(
        !said.contains("are all there is of this unit") && !said.contains("mark-tape-only"),
        "{said}"
    );
    assert!(said.contains("ACTION PLAN (1 fix)"), "{said}");

    // Its write was interrupted: that session goes on.
    write_rows(home, "TAPE2", 2, false);
    let (_, said) = audit();
    assert!(said.contains("fix: tapectl volume resume TAPE2 "), "{said}");

    // Written: nothing of v2 left to say, and the folder's own fix is back.
    db(home)
        .execute_batch(
            "UPDATE volumes SET status = 'sealed'; UPDATE writes SET status = 'completed';
             UPDATE snapshots SET status = 'current';
             INSERT INTO verification_sessions (volume_id, verify_type, completed_at, outcome)
                  SELECT id, 'full', datetime('now'), 'passed' FROM volumes
                   WHERE label = 'TAPE2';",
        )
        .unwrap();
    let (_, said) = audit();
    assert!(
        !said.contains(NAMED) && said.contains("unit mark-tape-only solo"),
        "{said}"
    );
    std::fs::rename(home.join("away"), &dir).unwrap();
    let (code, said) = audit();
    assert_eq!(code, Some(0), "{said}");
}
