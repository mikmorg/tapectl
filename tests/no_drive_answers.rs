//! Review 17 U1: a drive that is off or unplugged is said ONE way.
//!
//! The drive in a home is usually switched off, and its device node is then
//! absent. What the operator was told depended on the config and the
//! command: a "configuration error" whose remedy was to set `device_sg` to
//! a `/dev/sgN` number that moves at every boot (no `device_sg` line, which
//! is what `setup` writes); "this drive reports no medium serial ... name
//! the cartridge" after nine WARN lines and a contact row for a drive that
//! never answered (`device_sg` set); five WARN lines and a bare `os error 2`
//! (every read path).
//!
//! Every command that opens a drive now says the same one line, at its
//! first touch of the drive and before the open: no WARN line, no contact
//! row, and its own exit code (2; 3 for `volume verify`, whose every error
//! is "no verdict"). The first touch is where the empty-drive check is
//! (`media_detect::ensure_medium_loaded` for a write,
//! `contact_runner::ReadCheck` for a read), so a command refused for a
//! reason of its own, from the catalog or the terminal, still says that
//! reason first. With no `device_sg` line the write family and `drive
//! poll` say it sooner, at the strict resolver, where their refusal
//! always was.
//!
//! Ungated: the configured nodes are paths that do not exist, which is the
//! state under test, so no device is opened.

use std::path::Path;

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::{ok, run};

const TAPE: &str = "/nonexistent/tapectl-no-drive-test/nst7";
const SG: &str = "/nonexistent/tapectl-no-drive-test/sg7";

/// A home with one drive whose nodes do not exist, and a catalog that lets
/// each command get as far as the drive: a unit staged, a sealed volume
/// `L6-0009` the catalog says holds it, on a recorded cartridge (a read, a
/// rewrite), an initialized volume `L6-0005` (a write), and a collection
/// with one unit never archived (a run). `sg`: the drive's `device_sg`, or
/// none (what `setup` writes; tapectl derives it when the drive is
/// attached).
fn home_with_a_drive_that_is_off(sg: Option<&str>) -> TempDir {
    let home = TempDir::new().unwrap();
    let h = home.path();
    ok(h, &["init", "--operator", "alice", "--no-escrow"]);
    ok(h, &["key", "generate", "--escrow"]);
    let staging = h.join("staging");
    let unit = h.join("src/u");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&unit).unwrap();
    std::fs::write(unit.join("a.bin"), b"first\n").unwrap();
    ok(
        h,
        &[
            "config",
            "set",
            "staging.directory",
            staging.to_str().unwrap(),
        ],
    );
    let mut add = vec![
        "drive",
        "add",
        "--name",
        "lto6",
        "--device-tape",
        TAPE,
        "--generation",
        "LTO-6",
    ];
    if let Some(sg) = sg {
        add.extend(["--device-sg", sg]);
    }
    ok(h, &add);
    ok(
        h,
        &[
            "unit",
            "init",
            unit.to_str().unwrap(),
            "--tenant",
            "alice",
            "--name",
            "u",
        ],
    );
    ok(h, &["snapshot", "create", "u"]);
    ok(h, &["stage", "create", "u"]);
    let shows = h.join("shows");
    std::fs::create_dir_all(shows.join("pilot")).unwrap();
    std::fs::write(shows.join("pilot/p.bin"), b"pilot\n").unwrap();
    ok(
        h,
        &[
            "collection",
            "add",
            "media",
            shows.to_str().unwrap(),
            "--tenant",
            "alice",
        ],
    );
    ok(h, &["collection", "sync"]);
    let conn = rusqlite::Connection::open(h.join(".tapectl/tapectl.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                              capacity_bytes, status)
         VALUES ('L6-0009', 'uuid-9', 'lto', 'lto6', 'LTO-6', 2500000000000, 'sealed');
         INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         SELECT ss.id, ss.snapshot_id, (SELECT id FROM volumes WHERE label = 'L6-0009'),
                'completed'
           FROM stage_sets ss;
         INSERT INTO write_positions (write_id, stage_slice_id, position, status)
         SELECT (SELECT MAX(id) FROM writes), sl.id, CAST(sl.slice_number + 1 AS TEXT),
                'written'
           FROM stage_slices sl;
         UPDATE write_positions
            SET sha256_on_volume =
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
         UPDATE snapshots SET status = 'current';
         INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity, status)
         VALUES ('C00009L6', 'LTO-6', 'SER9', 2500000000000, 'in_use');
         INSERT INTO cartridge_volumes (cartridge_id, volume_id)
         VALUES ((SELECT id FROM cartridges WHERE barcode = 'C00009L6'),
                 (SELECT id FROM volumes WHERE label = 'L6-0009'));
         INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                              capacity_bytes, status)
         VALUES ('L6-0005', 'uuid-5', 'lto', 'lto6', 'LTO-6', 2500000000000, 'initialized');",
    )
    .unwrap();
    home
}

fn contacts(home: &Path) -> i64 {
    let conn = rusqlite::Connection::open(home.join(".tapectl/tapectl.db")).unwrap();
    conn.query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
        .unwrap()
}

/// A key file of the home's, for the commands that take `--key`.
fn a_key(home: &Path) -> String {
    let keys = home.join(".tapectl/keys");
    let mut found: Vec<_> = std::fs::read_dir(&keys)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(".age"))
        .collect();
    found.sort();
    found
        .first()
        .unwrap_or_else(|| panic!("no key file under {}", keys.display()))
        .to_string_lossy()
        .into_owned()
}

/// What a command says with a `device_sg` line in the config, where its
/// first touch of the drive comes after its own checks.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Reached {
    /// The one line and nothing else: an empty stdout.
    TheLine,
    /// The one line, after the plan a write shows before it touches the
    /// drive.
    TheLineAfterItsPlan,
    /// Refused first for a reason of its own, which it still says (the text
    /// is a part of it): the drive is not reached, nothing is said of it.
    ItsOwnRefusal(&'static str),
}

/// Every command that opens a drive, as `(arguments, its exit code for an
/// error raised before anything was read or written, what it says with a
/// `device_sg` line)`. With no `device_sg` line each says the one line.
fn commands_that_open_a_drive(home: &Path) -> Vec<(Vec<String>, i32, Reached)> {
    use Reached::*;
    let out = home.join("out").to_string_lossy().into_owned();
    let key = a_key(home);
    let s = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    vec![
        (
            s(&["volume", "init", "L6-0001", "--device", TAPE]),
            2,
            TheLine,
        ),
        (
            s(&["volume", "write", "L6-0001", "--init", "--device", TAPE]),
            2,
            TheLine,
        ),
        // No --device: the one configured drive.
        (s(&["volume", "write", "L6-0001", "--init"]), 2, TheLine),
        (
            s(&["volume", "write", "L6-0005", "--device", TAPE]),
            2,
            TheLineAfterItsPlan,
        ),
        // A sealed volume is no write target: the catalog says so first.
        (
            s(&["volume", "resume", "L6-0009", "--device", TAPE]),
            2,
            ItsOwnRefusal("is sealed and is not a write target"),
        ),
        (
            s(&[
                "collection",
                "run",
                "media",
                "--label",
                "L6-0002",
                "--init",
                "--device",
                TAPE,
            ]),
            2,
            TheLine,
        ),
        (
            s(&["cartridge", "erase", "--device", TAPE, "--yes"]),
            2,
            TheLine,
        ),
        // An erase's dry run identifies the loaded tape: it reads the drive.
        (
            s(&["cartridge", "erase", "--device", TAPE, "--dry-run"]),
            2,
            TheLine,
        ),
        // One drive, two cartridges, and nobody at a terminal to swap them.
        (
            s(&["volume", "compact", "L6-0009", "--device", TAPE]),
            2,
            ItsOwnRefusal("stdin is not a terminal"),
        ),
        (
            s(&[
                "volume",
                "compact-write",
                "--to",
                "L6-0005",
                "--device",
                TAPE,
            ]),
            2,
            TheLineAfterItsPlan,
        ),
        // Its consent given (the source's label), so that it reaches the
        // drive: without it the consent is what it asks for first.
        (
            s(&[
                "--yes",
                "volume",
                "rewrite",
                "L6-0009",
                "--label",
                "L6-0004",
                "--only-copy-on-staging",
                "L6-0009",
                "--device",
                TAPE,
            ]),
            2,
            TheLine,
        ),
        (s(&["drive", "poll", "--device", TAPE]), 2, TheLine),
        (s(&["drive", "poll"]), 2, TheLine),
        (s(&["drive", "cleaned", "--device", TAPE]), 2, TheLine),
        // Every error of a verify is "no verdict" (issue #356).
        (
            s(&["volume", "verify", "L6-0009", "--device", TAPE]),
            3,
            TheLine,
        ),
        (s(&["volume", "identify", "--device", TAPE]), 2, TheLine),
        (
            s(&[
                "volume",
                "read-slices",
                "--from",
                "L6-0009",
                "u",
                "--device",
                TAPE,
            ]),
            2,
            TheLine,
        ),
        (
            s(&["volume", "compact-read", "L6-0009", "--device", TAPE]),
            2,
            TheLine,
        ),
        (
            s(&["restore", "unit", "u", "--to", &out, "--device", TAPE]),
            2,
            TheLine,
        ),
        (
            s(&[
                "restore", "volume", "L6-0009", "--to", &out, "--device", TAPE,
            ]),
            2,
            TheLine,
        ),
        (
            s(&[
                "restore", "file", "u", "a.bin", "--to", &out, "--device", TAPE,
            ]),
            2,
            TheLine,
        ),
        (
            s(&["restore", "raw-volume", "--to", &out, "--device", TAPE]),
            2,
            TheLine,
        ),
        (
            s(&[
                "catalog",
                "rebuild",
                "--from-volume",
                "--key",
                &key,
                "--device",
                TAPE,
            ]),
            2,
            TheLine,
        ),
    ]
}

/// The sentence, spelled out here and not taken from the library: this is
/// the pin on its words.
fn no_drive_answers(device: &str, why: &str) -> String {
    format!(
        "no drive answers at {device} ({why}): the drive is off, unplugged, or not at this \
         path. Switch it on and check its cable, then run this again; \
         `tapectl drive status --device {device}` shows what answers there."
    )
}

const NOT_THERE: &str = "No such file or directory (os error 2)";

/// The one message, as every command but `drive poll` says it: the tape
/// node is the node the command would open.
fn the_message() -> String {
    format!("error: {}\n", no_drive_answers(TAPE, NOT_THERE))
}

fn every_command_says_the_one_line(sg: Option<&str>) {
    let home = home_with_a_drive_that_is_off(sg);
    let h = home.path();
    let said = the_message();
    assert!(
        said.starts_with(&format!("error: no drive answers at {TAPE} (")),
        "positive control: the message under test: {said}"
    );
    assert_eq!(contacts(h), 0, "the fixture starts with no contact");
    let commands = commands_that_open_a_drive(h);
    assert!(commands.len() >= 23, "the matrix is whole");
    let (mut wrong, mut the_line) = (Vec::new(), 0);
    for (args, code, with_an_sg) in &commands {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(h, &args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        // With no `device_sg` line every command says the line, and says it
        // before anything else: the write family at the resolver, a read at
        // its first touch with nothing printed before it.
        let reached = match sg {
            None if *with_an_sg == Reached::TheLineAfterItsPlan => Reached::TheLine,
            None if matches!(with_an_sg, Reached::ItsOwnRefusal(_)) => Reached::TheLine,
            _ => *with_an_sg,
        };
        // `drive poll` reads through the SCSI generic node alone, so with a
        // `device_sg` configured that is the node it names; the sentence is
        // the same one.
        let expected = match sg {
            Some(sg) if args[..2] == ["drive", "poll"] => format!(
                "error: {}\n",
                no_drive_answers(TAPE, &format!("its SCSI generic node {sg}: {NOT_THERE}"))
            ),
            _ => said.clone(),
        };
        let as_it_should = out.status.code() == Some(*code)
            && match reached {
                Reached::TheLine => stderr == expected && stdout.is_empty(),
                Reached::TheLineAfterItsPlan => {
                    stderr.starts_with("about to write to volume \"L6-0005\":")
                        && stderr.contains("\ntotal: 1 slices, ")
                        && stderr.ends_with(&format!("\n{expected}"))
                        && stdout.is_empty()
                }
                Reached::ItsOwnRefusal(reason) => {
                    stderr.contains(reason) && !stderr.contains("no drive answers")
                }
            };
        if !matches!(reached, Reached::ItsOwnRefusal(_)) {
            the_line += 1;
        }
        if !as_it_should {
            wrong.push(format!(
                "tapectl {}\n  want {reached:?}\n  exit {:?} (want {code})\n  stdout: {stdout}\n  \
                 stderr: {stderr}",
                args.join(" "),
                out.status.code(),
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} commands did not say what they should:\n{}",
        wrong.len(),
        commands.len(),
        wrong.join("\n")
    );
    // Positive control: the matrix is about the line, not its exceptions.
    let want = if sg.is_some() { 21 } else { 23 };
    assert!(
        the_line >= want,
        "{the_line} commands said the line; at least {want} reach the drive"
    );
    assert_eq!(
        contacts(h),
        0,
        "a drive that never answered is no contact: nothing was recorded"
    );
}

/// What `setup` and `first-run.sh` write: no `device_sg` line.
#[test]
fn with_no_device_sg_every_command_says_no_drive_answers_and_nothing_else() {
    every_command_says_the_one_line(None);
}

/// A config that names its sg node: the line comes at the command's first
/// touch of the drive, so a command with a refusal of its own says that.
#[test]
fn with_a_device_sg_every_command_that_reaches_the_drive_says_no_drive_answers() {
    every_command_says_the_one_line(Some(SG));
}

/// The message names remedies that are true for a drive that is off, and
/// neither of the two that made things worse: editing `device_sg` to a
/// `/dev/sgN` number, and naming the cartridge by hand.
#[test]
fn the_message_names_only_what_helps_a_drive_that_is_off() {
    let said = the_message();
    for needle in [
        "the drive is off, unplugged, or not at this path",
        "Switch it on",
        &format!("`tapectl drive status --device {TAPE}`"),
    ] {
        assert!(said.contains(needle), "{needle:?} in: {said}");
    }
    for wrong in [
        "device_sg",
        "/dev/sgN",
        "--cartridge",
        "configuration error",
        // The check knows this of the drive, not of the command: a run may
        // have snapshotted and staged by now.
        "nothing was recorded",
    ] {
        assert!(!said.contains(wrong), "{wrong:?} in: {said}");
    }
    assert_eq!(said.lines().count(), 1, "one line: {said}");
}

/// What must NOT be refused with the drive off: a preview that opens no
/// drive, and the command the message points at. Each is run where the old
/// behaviour let it through (a `device_sg` configured), and none says "no
/// drive answers" as an error of its own.
#[test]
fn a_command_that_opens_no_drive_is_not_refused_for_a_drive_that_is_off() {
    let home = home_with_a_drive_that_is_off(Some(SG));
    let h = home.path();
    let out_dir = h.join("out").to_string_lossy().into_owned();
    for args in [
        vec!["restore", "unit", "u", "--to", &out_dir, "--dry-run"],
        vec![
            "restore",
            "volume",
            "L6-0009",
            "--to",
            &out_dir,
            "--dry-run",
        ],
        vec![
            "volume",
            "rewrite",
            "L6-0009",
            "--label",
            "L6-0004",
            "--dry-run",
        ],
        vec![
            "collection",
            "run",
            "--label",
            "L6-0002",
            "--init",
            "--dry-run",
        ],
        vec!["volume", "plan"],
        vec!["status"],
        vec!["config", "check"],
    ] {
        let out = run(h, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("no drive answers"),
            "`tapectl {}` opens no drive and was refused for one that is off:\n{stderr}",
            args.join(" ")
        );
    }

    // The command the message names runs with the drive off, says the same
    // fact as a line of its report, and exits as it did.
    let status = run(h, &["drive", "status", "--device", TAPE]);
    assert_eq!(status.status.code(), Some(2), "{}", cli::shown(&status));
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("no drive answers"),
        "{}",
        cli::shown(&status)
    );

    // `drive eject` reports rather than fails (its JSON document is its
    // own), and its reason is the same sentence.
    let eject = run(h, &["drive", "eject", "--device", TAPE]);
    assert_eq!(eject.status.code(), Some(2), "{}", cli::shown(&eject));
    let sentence = no_drive_answers(TAPE, NOT_THERE);
    assert!(
        String::from_utf8_lossy(&eject.stderr).contains(&sentence),
        "{}",
        cli::shown(&eject)
    );
    assert_eq!(contacts(h), 0);
}

/// Positive control for the check itself: a node that EXISTS is not "no
/// drive answers", whatever else is then wrong with it. (A regular file is
/// no tape drive; the command fails on its own later ground.)
#[test]
fn a_node_that_exists_is_never_said_to_be_a_drive_that_is_off() {
    let home = home_with_a_drive_that_is_off(Some(SG));
    let h = home.path();
    let node = h.join("not-a-drive");
    std::fs::write(&node, b"").unwrap();
    let node = node.to_str().unwrap();
    for args in [
        vec!["volume", "identify", "--device", node],
        vec![
            "restore",
            "raw-volume",
            "--to",
            "/nonexistent/out",
            "--device",
            node,
        ],
    ] {
        let out = run(h, &args);
        assert!(!out.status.success(), "{}", cli::shown(&out));
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("no drive answers"),
            "`tapectl {}`:\n{}",
            args.join(" "),
            cli::shown(&out)
        );
    }
}

/// A `collection run` into a volume already initialized snapshots and
/// stages before it touches the drive, so with the drive off the sentence
/// may not say that nothing was recorded.
#[test]
fn a_run_that_staged_before_it_met_the_drive_is_not_told_nothing_was_recorded() {
    let home = home_with_a_drive_that_is_off(Some(SG));
    let h = home.path();
    let snapshots = || {
        let conn = rusqlite::Connection::open(h.join(".tapectl/tapectl.db")).unwrap();
        cli::count(&conn, "SELECT COUNT(*) FROM snapshots")
    };
    let before = snapshots();
    let out = run(
        h,
        &[
            "collection",
            "run",
            "media",
            "--label",
            "L6-0005",
            "--device",
            TAPE,
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{}", cli::shown(&out));
    assert!(stderr.ends_with(&the_message()), "{stderr}");
    assert_eq!(snapshots(), before + 1, "the run had recorded a snapshot");
    assert!(!stderr.contains("nothing was recorded"), "{stderr}");
}

/// `drive status` is the command the sentence sends the operator to. With no
/// `device_sg` line (what `setup` writes) it said "no backend is configured
/// for this node" of the drive configured at that very path. It names the
/// drive, and says what the sg node waits for.
#[test]
fn drive_status_names_the_configured_drive_that_is_off() {
    let home = home_with_a_drive_that_is_off(None);
    let h = home.path();
    for args in [
        vec!["drive", "status", "--device", TAPE],
        vec!["drive", "status"],
    ] {
        let out = run(h, &args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(out.status.code(), Some(2), "{}", cli::shown(&out));
        assert!(!stdout.contains("no backend is configured"), "{stdout}");
        assert!(
            stdout.contains(
                "drive \"lto6\" is configured at this path, and its SCSI generic node is \
                 derived from the tape node once the drive is on"
            ),
            "{stdout}"
        );
    }
    let out = run(h, &["--json", "drive", "status", "--device", TAPE]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["backend"], "lto6", "{v}");
    assert_eq!(v["drive"]["declared_generation"], "LTO-6", "{v}");

    // Control: a path no drive is configured at says so, as before.
    let other = "/nonexistent/tapectl-no-drive-test/nst8";
    let out = run(h, &["drive", "status", "--device", other]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("no backend is configured for this node"),
        "{stdout}"
    );
}
