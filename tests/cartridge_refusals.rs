//! `cartridge` commands share `register`'s guards (ADR-0012 item 355, Q70),
//! through the real binary.

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::{count, db, ok, run, shown, stderr};

fn home() -> TempDir {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    ok(
        home.path(),
        &[
            "cartridge",
            "register",
            "--barcode",
            "L6-0001",
            "--generation",
            "LTO-6",
        ],
    );
    ok(
        home.path(),
        &[
            "cartridge",
            "register",
            "--barcode",
            "L6-0002",
            "--generation",
            "LTO-6",
        ],
    );
    home
}

fn chip_serial(home: &TempDir, barcode: &str, serial: &str) {
    db(home.path())
        .execute(
            "UPDATE cartridges SET serial_number = ?1 WHERE barcode = ?2",
            rusqlite::params![serial, barcode],
        )
        .unwrap();
}

fn events(home: &TempDir) -> i64 {
    count(&db(home.path()), "SELECT COUNT(*) FROM events")
}

/// U6: `edit --serial` refuses another cartridge's chip-confirmed serial,
/// as `register --serial` does.
#[test]
fn edit_serial_refuses_another_cartridges_chip_serial() {
    let home = home();
    chip_serial(&home, "L6-0001", "EW7VWMVKF6");
    let before = events(&home);
    let reg = run(
        home.path(),
        &[
            "cartridge",
            "register",
            "--barcode",
            "L6-0003",
            "--generation",
            "LTO-6",
            "--serial",
            "EW7VWMVKF6",
        ],
    );
    assert!(!reg.status.success());
    assert!(stderr(&reg).contains("CHIP-CONFIRMED"), "{}", shown(&reg));
    let out = run(
        home.path(),
        &[
            "cartridge",
            "edit",
            "L6-0002",
            "--serial",
            "EW7VWMVKF6",
            "--yes",
        ],
    );
    assert!(!out.status.success(), "{}", shown(&out));
    assert!(stderr(&out).contains("CHIP-CONFIRMED"), "{}", shown(&out));
    assert_eq!(events(&home), before);
    // positive control: its own chip serial, and a fresh one, are fine.
    ok(
        home.path(),
        &[
            "cartridge",
            "edit",
            "L6-0001",
            "--serial",
            "EW7VWMVKF6",
            "--yes",
        ],
    );
    ok(
        home.path(),
        &[
            "cartridge",
            "edit",
            "L6-0002",
            "--serial",
            "OTHER123",
            "--yes",
        ],
    );
}

/// U7: a refused serial consent leaves the generation as it was.
#[test]
fn a_refused_serial_consent_does_not_commit_the_generation() {
    let home = home();
    let out = run(
        home.path(),
        &[
            "cartridge",
            "edit",
            "L6-0001",
            "--generation",
            "LTO-7",
            "--serial",
            "X123",
        ],
    );
    assert!(
        !out.status.success(),
        "no tty and no --yes must refuse\n{}",
        shown(&out)
    );
    let conn = db(home.path());
    let mt: String = conn
        .query_row(
            "SELECT media_type FROM cartridges WHERE barcode = 'L6-0001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        mt, "LTO-6",
        "the generation must not be committed before consent"
    );
    drop(conn);
    // positive control: with --yes both apply.
    ok(
        home.path(),
        &[
            "cartridge",
            "edit",
            "L6-0001",
            "--generation",
            "LTO-7",
            "--serial",
            "X123",
            "--yes",
        ],
    );
    let conn = db(home.path());
    let mt: String = conn
        .query_row(
            "SELECT media_type FROM cartridges WHERE barcode = 'L6-0001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mt, "LTO-7");
}

/// U8: an empty barcode or serial is refused by register, relabel and edit.
#[test]
fn an_empty_barcode_or_serial_is_refused() {
    let home = home();
    let before = events(&home);
    for args in [
        vec![
            "cartridge",
            "register",
            "--barcode",
            " ",
            "--generation",
            "LTO-6",
        ],
        vec![
            "cartridge",
            "register",
            "--barcode",
            "L6-0009",
            "--generation",
            "LTO-6",
            "--serial",
            " ",
        ],
        vec!["cartridge", "relabel", "L6-0001", " "],
        vec!["cartridge", "edit", "L6-0001", "--serial", " ", "--yes"],
    ] {
        let out = run(home.path(), &args);
        assert!(!out.status.success(), "{args:?}\n{}", shown(&out));
        assert!(stderr(&out).contains("empty"), "{args:?}\n{}", shown(&out));
    }
    assert_eq!(events(&home), before);
    assert_eq!(
        count(&db(home.path()), "SELECT COUNT(*) FROM cartridges"),
        2
    );
}
