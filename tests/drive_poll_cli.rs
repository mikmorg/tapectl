//! Issue #309 (ADR-0012, 2026-10-07 item 29): `tapectl drive poll` takes
//! the drive lock WITHOUT waiting and, when a tapectl command holds the
//! drive, exits 75 having read and written nothing; with the lock free it
//! runs, records its contact, and — with no readable sg node — exits 2
//! rather than a quiet 0.
//!
//! Ungated: the tape node is a path that does not exist and the sg node is
//! `/dev/null`, so no drive is opened; the "other command" is this test
//! holding the lockfile.

use std::fs::File;
use std::path::Path;
use std::process::Output;

use nix::fcntl::{Flock, FlockArg};
use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::run;

const TAPE: &str = "/nonexistent/tapectl-drive-poll-test/nst7";
/// A node that exists and is no SCSI generic node: every page read fails.
/// (An sg node that does not exist is a drive that is off, which the poll
/// says in one line and records nothing for: `tests/no_drive_answers.rs`.)
const SG: &str = "/dev/null";

fn ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn contacts(home: &Path) -> Vec<(String, Option<String>)> {
    let conn = rusqlite::Connection::open(home.join(".tapectl/tapectl.db")).unwrap();
    let mut stmt = conn
        .prepare("SELECT operation, outcome FROM cartridge_contacts ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_held_drive_is_skipped_with_75_and_a_free_one_is_polled() {
    let home = TempDir::new().unwrap();
    ok(&run(home.path(), &["init"]), "init");
    ok(
        &run(
            home.path(),
            &[
                "drive",
                "add",
                "--name",
                "lto0",
                "--device-tape",
                TAPE,
                "--device-sg",
                SG,
                "--generation",
                "LTO-6",
            ],
        ),
        "drive add",
    );

    // Another tapectl command has the drive: hold its lockfile.
    let locks = home.path().join(".tapectl/locks");
    std::fs::create_dir_all(&locks).unwrap();
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join("drive-nst7.lock"))
        .unwrap();
    let holder = Flock::lock(file, FlockArg::LockExclusiveNonblock).unwrap();

    let busy = run(home.path(), &["drive", "poll"]);
    assert_eq!(
        busy.status.code(),
        Some(75),
        "held: {}",
        String::from_utf8_lossy(&busy.stderr)
    );
    assert!(
        String::from_utf8_lossy(&busy.stderr).contains("nothing was read"),
        "{}",
        String::from_utf8_lossy(&busy.stderr)
    );
    assert!(
        contacts(home.path()).is_empty(),
        "a skipped poll records no contact"
    );

    // Positive control: the same poll with the lock free runs and records
    // its contact — here with no readable node, so no page was read: an
    // error, never a quiet 0.
    drop(holder);
    let ran = run(home.path(), &["drive", "poll"]);
    assert_eq!(
        ran.status.code(),
        Some(2),
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ran.stderr).contains("read no log page"),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(
        contacts(home.path()),
        vec![("drive poll".to_string(), Some("failed".to_string()))]
    );
}

/// Issue #431: a drive configured with no `device_sg` whose tape node the
/// kernel binds no sg node to (here, a plain file) is refused BY NAME when
/// something needs the sg node — not read through an empty path, not
/// guessed. The poll reads and records nothing.
///
/// A tape node that does not exist at all is a drive that is off (review 17
/// U1): that is said as "no drive answers", with nothing to set
/// (`tests/no_drive_answers.rs`).
#[test]
fn a_poll_of_a_drive_with_no_derivable_sg_node_refuses_by_name() {
    let home = TempDir::new().unwrap();
    // A node that exists and that no /sys binds an sg node to.
    let node = home.path().join("nst-fake-431");
    std::fs::write(&node, b"").unwrap();
    let node = node.to_str().unwrap();
    ok(&run(home.path(), &["init"]), "init");
    ok(
        &run(
            home.path(),
            &[
                "drive",
                "add",
                "--name",
                "lto0",
                "--device-tape",
                node,
                "--generation",
                "LTO-6",
            ],
        ),
        "drive add without --device-sg",
    );

    let out = run(home.path(), &["drive", "poll"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("lto0"), "names the backend: {stderr}");
    assert!(
        stderr.contains("device_sg is not set") && stderr.contains("cannot be derived"),
        "says why: {stderr}"
    );
    assert!(
        stderr.contains("Set device_sg"),
        "says how to fix it: {stderr}"
    );
    assert!(
        contacts(home.path()).is_empty(),
        "a refused poll records no contact"
    );
}

/// ADR-0012 item 219: `drive add` reads the drive's generation from the
/// attached drive, so `--generation` is needed only when no drive is attached
/// at the node (here, a path that does not exist): left out, the add is
/// refused naming the flag, and the config is not touched; given, the drive is
/// added as before.
#[test]
fn drive_add_without_generation_for_a_detached_drive_names_the_flag() {
    const DETACHED: &str = "/nonexistent/tapectl-drive-poll-test/nst-detached-219";
    let home = TempDir::new().unwrap();
    ok(&run(home.path(), &["init"]), "init");
    let config = home.path().join(".tapectl/config.toml");
    let before = std::fs::read_to_string(&config).unwrap();

    let out = run(
        home.path(),
        &["drive", "add", "--name", "lto0", "--device-tape", DETACHED],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("no drive is attached") && stderr.contains("--generation"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        before,
        "a refused add leaves the config as it was"
    );

    ok(
        &run(
            home.path(),
            &[
                "drive",
                "add",
                "--name",
                "lto0",
                "--device-tape",
                DETACHED,
                "--generation",
                "LTO-6",
            ],
        ),
        "drive add with --generation",
    );
    assert!(std::fs::read_to_string(&config)
        .unwrap()
        .contains("generation = \"LTO-6\""));
}
