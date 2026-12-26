//! `volume verify`'s exit status, through the real binary (issue #356).
//!
//! CTO ruling, 2026-09-28: 0 = passed; 2 = the verify failed and PROVED THE
//! MEDIUM BAD (the volume is quarantined); 3 = inconclusive — a drive or
//! transport failure, or any error the verify stopped on, with the volume
//! untouched. Before it, every failure and every error exited 2, so a script
//! could not tell "replace the tape" from "clean the drive" without parsing
//! `--json` (and an error prints no JSON at all).
//!
//! The report-driven half — a quarantine exits 2, a failure without medium
//! evidence exits 3 — is unit-tested beside `verify_exit_code` in
//! `src/cli/volume.rs`, on the same `quarantine` field the message and
//! `--json` read. What only the binary can show is the ERROR half: `main`
//! maps every error of a `volume verify` invocation to 3 — a command line
//! that does not parse included — and leaves every other command's errors
//! at 2. No tape is touched: the drive paths here do not exist.

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::run as tapectl;

fn initialised_home() -> TempDir {
    cli::init_home(&["--no-escrow"])
}

/// A drive that is off: no node at its path (review 17 U1).
const NO_DRIVE: &str = "/nonexistent/tapectl-verify-exit-nst";
/// A node that exists and is no tape drive: it opens, and nothing a drive
/// is asked works on it.
const NOT_A_DRIVE: &str = "/dev/null";

/// An unknown label: the verify stopped before reading anything. Not a
/// finding about any medium, so not 2.
#[test]
fn a_verify_that_errors_before_reading_exits_3() {
    let home = initialised_home();
    let out = tapectl(
        home.path(),
        &["volume", "verify", "NOSUCHVOL", "--device", NO_DRIVE],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("volume not found: NOSUCHVOL"),
        "the error itself is printed unchanged: {stderr}"
    );
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");

    // Positive control: the same error from a command that is not a verify
    // keeps the ordinary error code, so 3 above is the verify mapping and not
    // a change to every error.
    let out = tapectl(home.path(), &["volume", "info", "NOSUCHVOL"]);
    assert!(!out.status.success());
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A drive that cannot be opened is the transport side of the line: the
/// verify proves nothing about the tape and must leave the volume as it was.
/// Until #356 this exited 2 — the code a script now reads as "the medium is
/// bad".
#[test]
fn a_verify_whose_drive_cannot_be_opened_exits_3_and_touches_nothing() {
    let home = initialised_home();
    let db = home.path().join(".tapectl").join("tapectl.db");
    {
        let conn = tapectl::db::open(&db).unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status)
             VALUES ('L6-EXIT', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
    }

    // A drive that is off is said by name (review 17 U1), and one that is
    // there and cannot be driven fails at the transport: both are "no
    // verdict".
    for (device, says) in [
        (NO_DRIVE, "no drive answers at"),
        (NOT_A_DRIVE, "tape I/O error"),
    ] {
        let out = tapectl(
            home.path(),
            &["volume", "verify", "L6-EXIT", "--device", device, "--json"],
        );
        // Under --json the error is the JSON document on stdout (ADR-0012
        // item 212), its exit_code the process's.
        let stderr = String::from_utf8_lossy(&out.stdout);
        assert!(stderr.contains(says), "{device}: stdout: {stderr}");
        assert!(stderr.contains("\"exit_code\": 3"), "stdout: {stderr}");
        assert_eq!(out.status.code(), Some(3), "stdout: {stderr}");
    }

    let conn = tapectl::db::open(&db).unwrap();
    let (status, condition): (String, String) = conn
        .query_row(
            "SELECT status, observed_condition FROM volumes WHERE label = 'L6-EXIT'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (status.as_str(), condition.as_str()),
        ("sealed", "ok"),
        "an inconclusive verify leaves the volume untouched"
    );
}

/// ADR-0012 items 216 and 220, through the binary. A label typed in the
/// wrong case is named back with the catalog's own, and the exit stays 3;
/// the ssh warning, held until the first tape contact, is never printed for
/// it. The positive control: a verify of the label the catalog holds
/// reaches for the drive, and the warning comes before that open fails — so
/// its absence above is the label failing first, not a warning gone. The
/// drive of the control is a node that exists and is no drive: one that is
/// off is refused before any tape work, and so before the warning (review
/// 17 U1), which the last lines hold.
#[test]
fn a_mistyped_label_is_named_back_and_never_warned_about_ssh() {
    let home = initialised_home();
    let db = home.path().join(".tapectl").join("tapectl.db");
    {
        let conn = tapectl::db::open(&db).unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                  status)
             VALUES ('L6-EXIT', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
    }
    let over_ssh = |label: &str, device: &str| {
        cli::tapectl(home.path())
            .args(["volume", "verify", label, "--device", device])
            .env("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22")
            .env_remove("TMUX")
            .env_remove("STY")
            .output()
            .expect("failed to spawn tapectl binary")
    };
    const WARNING: &str = "is running over ssh outside tmux or screen";

    let out = over_ssh("l6-exit", NO_DRIVE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: volume not found: l6-exit — did you mean \"L6-EXIT\"?"),
        "stderr: {stderr}"
    );
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(!stderr.contains(WARNING), "stderr: {stderr}");

    let out = over_ssh("L6-EXIT", NOT_A_DRIVE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    let warned = stderr
        .find(WARNING)
        .unwrap_or_else(|| panic!("stderr: {stderr}"));
    let failed = stderr
        .find("error: ")
        .unwrap_or_else(|| panic!("stderr: {stderr}"));
    assert!(
        warned < failed,
        "the warning precedes the tape work: {stderr}"
    );
    assert_eq!(stderr.matches(WARNING).count(), 1, "once: {stderr}");

    // A drive that is off: no tape work starts, so nothing is warned about.
    let out = over_ssh("L6-EXIT", NO_DRIVE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(stderr.contains("error: no drive answers at"), "{stderr}");
    assert!(!stderr.contains(WARNING), "stderr: {stderr}");
}

/// Issue #435: a verify with no label reaches for the drive like any other
/// and, when it cannot, exits 3 and leaves the catalog as it was — the same
/// "no verdict" a named volume's verify gives.
#[test]
fn a_verify_with_no_label_whose_drive_cannot_be_opened_exits_3() {
    let home = initialised_home();
    for (device, says) in [
        (NO_DRIVE, "no drive answers at"),
        (NOT_A_DRIVE, "tape I/O error"),
    ] {
        let out = tapectl(home.path(), &["volume", "verify", "--device", device]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(says), "{device}: stderr: {stderr}");
        assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    }

    // The loaded-tape form accepts every flag the named form does.
    let out = tapectl(
        home.path(),
        &[
            "volume", "verify", "--quick", "--device", NO_DRIVE, "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--dry-run` is refused (issue #241) — no verdict, so 3 as well; still
/// non-zero, which is all `tests/dry_run_contract.rs` asks.
#[test]
fn a_refused_dry_run_verify_exits_3() {
    let home = initialised_home();
    let out = tapectl(
        home.path(),
        &[
            "--dry-run",
            "volume",
            "verify",
            "NOSUCHVOL",
            "--device",
            NO_DRIVE,
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `volume verify` command line that does not PARSE is not a finding about
/// any medium either. Until the review of #356 caught it, clap's own exit
/// code for a usage error — 2 — leaked through, so a script with a missing
/// label or a mistyped flag got the code that now means "retire this
/// cartridge". Every shape of parse failure clap reports for a verify is
/// covered: a missing required argument, an unknown flag, a flag missing its
/// value, a conflict, an extra positional, and a global flag before the
/// subcommand (the lenient reparse must still find `volume verify` behind
/// it). No home is needed: the parse fails before one is touched.
#[test]
fn a_verify_command_line_that_does_not_parse_exits_3() {
    let home = TempDir::new().unwrap();
    for (args, says) in [
        // Issue #435: a verify with no label is a command now (it verifies
        // the loaded tape), so a missing label is not a parse failure. A
        // flag it does not have, and a conflict between two it does, still
        // are — with no label to hide behind.
        (&["volume", "verify", "--bogus"][..], "unexpected argument"),
        (
            &["volume", "verify", "L6-X", "--bogus"][..],
            "unexpected argument",
        ),
        (
            &["volume", "verify", "L6-X", "--device"][..],
            "a value is required",
        ),
        (
            &["volume", "verify", "L6-X", "--full", "--quick"][..],
            "cannot be used with",
        ),
        (
            &["volume", "verify", "L6-X", "L6-Y"][..],
            "unexpected argument",
        ),
        (
            &["--json", "volume", "verify", "--full", "--quick"][..],
            "cannot be used with",
        ),
        (
            &["--home", "/nonexistent/h", "volume", "verify", "--bogus"][..],
            "unexpected argument",
        ),
    ] {
        let out = tapectl(home.path(), args);
        // Under --json the message is the JSON error on stdout (ADR-0012
        // item 212); otherwise clap's text on stderr.
        let stderr = if args.contains(&"--json") {
            String::from_utf8_lossy(&out.stdout)
        } else {
            String::from_utf8_lossy(&out.stderr)
        };
        assert!(
            stderr.contains(says),
            "{args:?}: clap's own message is printed unchanged: {stderr}"
        );
        assert_eq!(out.status.code(), Some(3), "{args:?}: {stderr}");
    }
}

/// The mapping is for `volume verify` only: `--help` stays 0, and a usage
/// error on any other command — a sibling volume subcommand, the `volume`
/// group itself, the top level — keeps clap's 2. This is the positive
/// control for the test above: without it, a blanket "usage errors exit 3"
/// would pass that test too.
#[test]
fn only_verify_usage_errors_exit_3_and_help_still_exits_0() {
    let home = TempDir::new().unwrap();
    let out = tapectl(home.path(), &["volume", "verify", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Exit status"));

    for args in [
        &["volume", "info"][..],
        &["volume", "identify", "--bogus"][..],
        &["volume", "--bogus"][..],
        &["volume", "verfy", "L6-X"][..],
        &["--bogus"][..],
    ] {
        let out = tapectl(home.path(), args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
