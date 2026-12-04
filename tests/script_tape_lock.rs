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

/// The ten scripts that take the tape lock (#603's list).
const LOCK_SCRIPTS: [&str; 10] = [
    "first-run.sh",
    "first-run-reentry-mhvtl.sh",
    "lbp-acceptance.sh",
    "span-acceptance.sh",
    "short-seal-acceptance.sh",
    "lto-profile.sh",
    "shaping-drive-phase.sh",
    "mhvtl-verify-gate.sh",
    "lifecycle-suite.sh",
    "upgrade-mhvtl.sh",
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
            if line.contains("/tmp/tapectl-tape.lock") {
                // The upgrade's word to the operator that the old lock is gone, and
                // the upgrade harness's check of it: never a lock taken there.
                assert!(
                    (name == "first-run.sh" || name == "upgrade-mhvtl.sh")
                        && (line.contains("no longer used")
                            || line.contains("the old /tmp/tapectl-tape.lock")
                            || line.contains("from /tmp/tapectl-tape.lock to")),
                    "{name}:{}: still names /tmp/tapectl-tape.lock: {line}",
                    i + 1
                );
            }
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
    let conf = read("contrib/tmpfiles.d/tapectl.conf");
    let lines: Vec<&str> = conf
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(
        lines,
        ["d /run/tapectl 0700 @OPERATOR@ @OPERATOR_GROUP@ -"],
        "{conf}"
    );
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
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"$*\" >> {}\n[ \"$1\" = -n ] && shift\nexec \"$@\"\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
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

/// first-run.sh's own half: step 13's lock goes through the library, and
/// step 6 and --upgrade's step 6 install the tmpfiles.d file before anything
/// takes the lock (step 12's rehearsal, step 13; --upgrade's step 9).
#[test]
fn first_run_takes_the_lock_through_the_library_and_installs_the_directory_early() {
    let s = read("scripts/first-run.sh");
    assert!(s.contains(
        "tape_lock() { tape_lock_take 9 \"$TAPE_LOCK\" \"a gate, a rehearsal or a fill is using the drive; wait for it\"; }"
    ));
    let step = |n: u32| {
        let start = s.find(&format!("\nhdr {n} ")).unwrap();
        let end = s.find(&format!("\nhdr {} ", n + 1)).unwrap();
        &s[start..end]
    };
    assert!(step(6).contains("\ninstall_tape_lock_dir\n"), "step 6");
    for n in [12, 13] {
        assert!(!step(n).contains("install_tape_lock_dir"), "step {n}");
    }
    assert!(
        step(13).contains("\n  tape_lock\n"),
        "step 13 takes the lock"
    );
    let u6 = &s[s.find("\nuhdr 6 ").unwrap()..s.find("\nuhdr 7 ").unwrap()];
    let inst = u6
        .find("\ninstall_tape_lock_dir\n")
        .expect("upgrade step 6 installs it");
    let child = u6.find("upgrade_child 14").unwrap();
    assert!(inst < child, "{u6}");
    assert!(
        u6.contains("/tmp/tapectl-tape.lock is no longer used"),
        "{u6}"
    );
}

/// `install_tape_lock_dir` run for real, with `sudo` and `systemd-tmpfiles`
/// stubbed and the tmpfiles.d directory and /run/tapectl pointed into the rig.
#[test]
fn install_tape_lock_dir_renders_the_operator_into_the_tmpfiles_file() {
    let s = read("scripts/first-run.sh");
    let f = &s[s.find("\nTMPFILES_DIR=").unwrap() + 1..];
    let f = &f[..f.find("\n}\n").unwrap() + 3];
    let tmp = TempDir::new().unwrap();
    let (bin, _calls) = sudo_stub(&tmp);
    let fake_run = tmp.path().join("run-tapectl");
    let tmpfiles = tmp.path().join("bin/systemd-tmpfiles");
    std::fs::write(
        &tmpfiles,
        format!(
            "#!/bin/sh\necho \"systemd-tmpfiles $*\" >> {c}\nmkdir -p -m 0700 {d}\n",
            c = tmp.path().join("tmpfiles-calls").display(),
            d = fake_run.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tmpfiles, std::fs::Permissions::from_mode(0o755)).unwrap();
    let etc = tmp.path().join("etc-tmpfiles.d");
    let run = |home_dir: &str, seam: bool| {
        let prog = format!(
            "die() {{ echo \"$*\" >&2; exit 7; }}\n. {lib}\nTAPE_LOCK_DIR_DEFAULT={d}\n\
             run() {{ \"$@\"; }}\nconfirm() {{ return 0; }}\nok() {{ echo \"ok: $*\"; }}\nnote() {{ echo \"note: $*\"; }}\n\
             REPO={repo}\nHOME_DIR='{home_dir}'\n{f}install_tape_lock_dir\necho done\n",
            lib = repo().join("scripts/lib/tape-lock.sh").display(),
            d = fake_run.display(),
            repo = repo().display(),
        );
        let mut c = Command::new("bash");
        c.arg("-c").arg(&prog).env("USER", "fr-operator").env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        if seam {
            c.env("TAPECTL_TMPFILES_DIR", &etc);
        } else {
            c.env_remove("TAPECTL_TMPFILES_DIR");
        }
        c.output().unwrap()
    };
    // Under --home without the seam, /etc is the host's: nothing installed.
    let o = run("/scratch/throwaway", false);
    assert!(stdout(&o).contains("nothing installed for --home"), "{o:?}");
    assert!(!fake_run.exists());

    let o = run("", true);
    assert!(stdout(&o).contains("done"), "{o:?}");
    let grp = Command::new("id").arg("-gn").output().unwrap();
    let grp = String::from_utf8_lossy(&grp.stdout).trim().to_string();
    // The account running it, never $USER (the rig sets USER=fr-operator to show it is not read).
    let me = Command::new("id").arg("-un").output().unwrap();
    let me = String::from_utf8_lossy(&me.stdout).trim().to_string();
    let conf = std::fs::read_to_string(etc.join("tapectl.conf")).unwrap();
    let line: Vec<&str> = conf.lines().filter(|l| l.starts_with("d ")).collect();
    assert_eq!(line, [format!("d /run/tapectl 0700 {me} {grp} -").as_str()]);
    assert!(!conf.contains('@'), "a placeholder was left: {conf}");
    let tc = std::fs::read_to_string(tmp.path().join("tmpfiles-calls")).unwrap();
    assert_eq!(
        tc.trim(),
        format!(
            "systemd-tmpfiles --create {}",
            etc.join("tapectl.conf").display()
        )
    );
    assert!(fake_run.is_dir());
    // Again: the same file is not installed twice, and the directory is made again.
    let o = run("", true);
    assert!(stdout(&o).contains("is installed already"), "{o:?}");
}
