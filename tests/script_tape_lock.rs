//! Issue #603 (ADR-0012 item 333): the tape lock left `/tmp`.
//!
//! Every script that takes the tape lock sources `scripts/lib/tape-lock.sh`,
//! which puts the lock at `/run/tapectl/tape.lock` and refuses, before any
//! open, a directory that is missing, a symbolic link, not a directory, not
//! the caller's, or writable by group or others, and a lock that is a link.
//! These tests run the library for real against directories of their own
//! (the `TAPECTL_TAPE_LOCK` seam, and `TAPE_LOCK_DIR_DEFAULT` set after the
//! source), so they never touch `/run` and never hold the lock a gate on the
//! same host needs. Each refusal has its positive control: a 0700 directory
//! the caller owns is accepted.
//!
//! On a tape the scripts are the coordinator's to prove (the mhvtl chain).

#[path = "common/stub.rs"]
mod stub;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The scripts that take the tape lock, or ask whether it is free.
/// (`upgrade-mhvtl.sh` asks as the service user, whose folder it is by then.)
const LOCK_SCRIPTS: [&str; 8] = [
    "package-mhvtl.sh",
    "lbp-acceptance.sh",
    "span-acceptance.sh",
    "short-seal-acceptance.sh",
    "lto-profile.sh",
    "shaping-drive-phase.sh",
    "mhvtl-verify-gate.sh",
    "lifecycle-suite.sh",
];

/// `bash -c PROG` with the library sourced first, `die` exiting 7 with its
/// message on stderr, and `TAPECTL_TAPE_LOCK` set to `lock`.
fn lib_run(lock: &Path, prog: &str, path_prefix: Option<&Path>) -> Output {
    let full = format!(
        "die() {{ echo \"$*\" >&2; exit 7; }}\n. {}\n{prog}\n",
        repo().join("scripts/lib/tape-lock.sh").display()
    );
    let mut c = Command::new("bash");
    c.arg("-c").arg(&full).env("TAPECTL_TAPE_LOCK", lock);
    if let Some(p) = path_prefix {
        c.env(
            "PATH",
            format!(
                "{}:{}",
                p.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
    }
    c.output().expect("spawn bash")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// A 0700 directory the caller owns, inside a TempDir.
fn own_dir(tmp: &TempDir, name: &str) -> PathBuf {
    let d = tmp.path().join(name);
    std::fs::create_dir(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

const TAKE: &str = "tape_lock_take 9 \"$TAPE_LOCK\"\necho locked";

fn assert_refused(o: &Output, words: &str) {
    assert_eq!(o.status.code(), Some(7), "{o:?}");
    assert!(stderr(o).contains(words), "want '{words}': {o:?}");
    assert!(!stdout(o).contains("locked"), "{o:?}");
}

#[test]
fn every_tape_script_sources_the_library_and_names_no_tmp_lock() {
    for name in LOCK_SCRIPTS {
        let s = read(&format!("scripts/{name}"));
        assert!(
            s.contains(". \"$(dirname \"${BASH_SOURCE[0]}\")/lib/tape-lock.sh\""),
            "{name} does not source lib/tape-lock.sh"
        );
        for (i, line) in s.lines().enumerate() {
            assert!(
                !line.contains("/tmp/tapectl-tape.lock"),
                "{name}:{}: still names /tmp/tapectl-tape.lock: {line}",
                i + 1
            );
        }
        // Nothing opens a lock by hand any more: every flock goes through the library.
        assert!(
            !s.contains("exec 9>/tmp") && !s.contains("9>/tmp/"),
            "{name} opens a lock in /tmp"
        );
    }
    // Positive control: the list is every script that calls the library, so the
    // loop above searched the scripts that take the lock, and missed none.
    let mut callers = Vec::new();
    for e in std::fs::read_dir(repo().join("scripts")).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".sh") {
            let s = std::fs::read_to_string(&p).unwrap();
            if s.contains("tape_lock_take ") || s.contains("tape_lock_free ") {
                callers.push(name);
            }
        }
    }
    callers.sort();
    let mut want: Vec<String> = LOCK_SCRIPTS.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(callers, want);
}

#[test]
fn the_default_lock_is_in_run_tapectl_and_the_tmpfiles_line_makes_that_directory() {
    let lib = read("scripts/lib/tape-lock.sh");
    assert!(
        lib.contains("\nTAPE_LOCK_DIR_DEFAULT=/run/tapectl\n"),
        "{lib}"
    );
    assert!(
        lib.contains("TAPE_LOCK=\"${TAPECTL_TAPE_LOCK:-$TAPE_LOCK_DIR_DEFAULT/tape.lock}\""),
        "{lib}"
    );
    let conf = read("packaging/tree/usr/lib/tmpfiles.d/tapectl.conf");
    let lines: Vec<&str> = conf
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(lines, ["d /run/tapectl 0700 tapectl tapectl -"], "{conf}");
    // Without the seam, the library's lock is /run/tapectl/tape.lock.
    let o = Command::new("bash")
        .arg("-c")
        .arg(format!(
            ". {}\necho \"$TAPE_LOCK\"",
            repo().join("scripts/lib/tape-lock.sh").display()
        ))
        .env_remove("TAPECTL_TAPE_LOCK")
        .output()
        .unwrap();
    assert_eq!(stdout(&o).trim(), "/run/tapectl/tape.lock", "{o:?}");
}

/// The positive control every refusal below is measured against.
#[test]
fn a_0700_directory_the_caller_owns_is_accepted_and_the_lock_is_held() {
    let tmp = TempDir::new().unwrap();
    let d = own_dir(&tmp, "run-tapectl");
    let lock = d.join("tape.lock");
    let o = lib_run(&lock, TAKE, None);
    assert!(o.status.success(), "{o:?}");
    assert!(stdout(&o).contains("locked"), "{o:?}");
    assert!(lock.is_file());
    // 0750 and 0755 are not writable by others either: accepted.
    for mode in [0o750, 0o755] {
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
        let o = lib_run(&lock, TAKE, None);
        assert!(stdout(&o).contains("locked"), "mode {mode:o}: {o:?}");
    }
}

#[test]
fn a_missing_directory_is_refused() {
    let tmp = TempDir::new().unwrap();
    let lock = tmp.path().join("absent/tape.lock");
    assert_refused(&lib_run(&lock, TAKE, None), "does not exist");
    assert!(!tmp.path().join("absent").exists());
}

#[test]
fn a_symlinked_directory_is_refused_and_not_followed() {
    let tmp = TempDir::new().unwrap();
    let real = own_dir(&tmp, "real");
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_refused(
        &lib_run(&link.join("tape.lock"), TAKE, None),
        "is a symbolic link",
    );
    assert!(
        !real.join("tape.lock").exists(),
        "the lock was made through the link"
    );
    // Positive control: the same directory by its own name is accepted.
    let o = lib_run(&real.join("tape.lock"), TAKE, None);
    assert!(stdout(&o).contains("locked"), "{o:?}");
}

#[test]
fn a_file_in_place_of_the_directory_is_refused() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("notadir");
    std::fs::write(&f, "x").unwrap();
    assert_refused(
        &lib_run(&f.join("tape.lock"), TAKE, None),
        "is not a directory",
    );
}

#[test]
fn a_directory_group_or_others_can_write_is_refused() {
    let tmp = TempDir::new().unwrap();
    let d = own_dir(&tmp, "wide");
    let lock = d.join("tape.lock");
    for mode in [0o770, 0o720, 0o702, 0o777, 0o1777] {
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
        let o = lib_run(&lock, TAKE, None);
        assert_refused(&o, "group or others can write it");
        assert!(
            !lock.exists(),
            "mode {mode:o}: the lock was opened before the refusal"
        );
    }
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(stdout(&lib_run(&lock, TAKE, None)).contains("locked"));
}

#[test]
fn a_directory_another_account_owns_is_refused() {
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        eprintln!("SKIP a_directory_another_account_owns_is_refused: run as root, which owns /usr");
        return;
    }
    // /usr is root's, and not writable by this account: the refusal is the
    // owner's, before any open.
    let o = lib_run(Path::new("/usr/tapectl-test-tape.lock"), TAKE, None);
    assert_refused(&o, "belongs to");
    assert!(stderr(&o).contains("only the operator"), "{o:?}");
}

/// #543's rule, kept: the lock itself is never followed when it is a link.
#[test]
fn the_tape_lock_does_not_follow_a_symlink() {
    let tmp = TempDir::new().unwrap();
    let d = own_dir(&tmp, "run-tapectl");
    let victim = tmp.path().join("victim");
    std::fs::write(&victim, "precious").unwrap();
    let lock = d.join("tape.lock");
    std::os::unix::fs::symlink(&victim, &lock).unwrap();
    assert_refused(&lib_run(&lock, TAKE, None), "is a symbolic link");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
    // Positive control: a plain file is taken.
    std::fs::remove_file(&lock).unwrap();
    assert!(stdout(&lib_run(&lock, TAKE, None)).contains("locked"));
}

#[test]
fn a_held_lock_is_refused_and_tape_lock_free_says_so() {
    let tmp = TempDir::new().unwrap();
    let d = own_dir(&tmp, "run-tapectl");
    let lock = d.join("tape.lock");
    // Another open file description holds it (flock is per description).
    let held = "exec 8>\"$TAPE_LOCK\"; flock -n 8 || exit 9\n";
    let o = lib_run(&lock, &format!("{held}{TAKE}"), None);
    assert_refused(&o, "another process holds the tape lock");
    let o = lib_run(
        &lock,
        &format!("{held}if tape_lock_free \"$TAPE_LOCK\"; then echo free; else echo held; fi"),
        None,
    );
    assert_eq!(stdout(&o).trim(), "held", "{o:?}");
    let o = lib_run(
        &lock,
        "if tape_lock_free \"$TAPE_LOCK\"; then echo free; else echo held; fi",
        None,
    );
    assert_eq!(stdout(&o).trim(), "free", "{o:?}");
}

/// A stub `sudo` that records its arguments and runs the command without -n.
fn sudo_stub(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let calls = tmp.path().join("sudo-calls");
    let p = bin.join("sudo");
    stub::executable(
        &p,
        &format!(
            "#!/bin/sh\necho \"$*\" >> {}\n[ \"$1\" = -n ] && shift\nexec \"$@\"\n",
            calls.display()
        ),
    );
    (bin, calls)
}

/// The harnesses' half: the default directory, missing, is made the
/// operator's at 0700 with `sudo -n install -d`; a directory the seam names is
/// never made.
#[test]
fn tape_lock_mkdir_makes_only_the_default_directory() {
    let tmp = TempDir::new().unwrap();
    let (bin, calls) = sudo_stub(&tmp);
    let fake_run = tmp.path().join("run-tapectl");
    // The default, pointed into this rig after the source.
    let prog = format!(
        "TAPE_LOCK_DIR_DEFAULT={d}\nTAPE_LOCK={d}/tape.lock\ntape_lock_mkdir \"$TAPE_LOCK\"\n{TAKE}",
        d = fake_run.display()
    );
    let o = lib_run(&tmp.path().join("unused/tape.lock"), &prog, Some(&bin));
    assert!(stdout(&o).contains("locked"), "{o:?}");
    let mode = std::fs::metadata(&fake_run).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o700);
    let c = std::fs::read_to_string(&calls).unwrap();
    assert!(
        c.starts_with("-n install -d -m 0700 -o ")
            && c.trim_end().ends_with(&format!("{}", fake_run.display())),
        "{c}"
    );
    // Present now: made once, not again.
    let o = lib_run(&tmp.path().join("unused/tape.lock"), &prog, Some(&bin));
    assert!(stdout(&o).contains("locked"), "{o:?}");
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);

    // A seam's directory is never made, and sudo is never asked.
    let tmp2 = TempDir::new().unwrap();
    let (bin2, calls2) = sudo_stub(&tmp2);
    let o = lib_run(
        &tmp2.path().join("seam/tape.lock"),
        "tape_lock_mkdir \"$TAPE_LOCK\"\necho made",
        Some(&bin2),
    );
    assert_refused(&o, "does not exist");
    assert!(!calls2.exists(), "sudo was asked for a seam's directory");
}
