//! `scripts/package-mhvtl.sh`, its last part `scripts/upgrade-mhvtl.sh`, and
//! `scripts/check-tapectl-op.sh`: leg 4 of the 2.6.0 plan's section 11, the
//! package on a real machine. They install a package, need root and write
//! tapes, so they run by hand against mhvtl. What the ungated suite can hold:
//! they parse; they fail closed before they touch anything (no opt-in, no drive
//! named, a drive no mhvtl link names: exit 2); their `--dry-run` prints the plan
//! and starts no program that could change the machine; every tapectl line of
//! that plan is one this build's command line takes; and the pieces that work on
//! files (the stand-in's stamp, the way back's lines, the answers) do.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

#[path = "common/stub.rs"]
mod stub;

const PACKAGE: &str = "scripts/package-mhvtl.sh";
const UPGRADE: &str = "scripts/upgrade-mhvtl.sh";
const WRAPPER: &str = "scripts/check-tapectl-op.sh";
const LIB: &str = "scripts/lib/package-host.sh";

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bash(args: &[&str]) -> Command {
    let mut cmd = Command::new("bash");
    cmd.args(args)
        .current_dir(repo())
        .env_remove("TAPECTL_GATE_TAPE")
        .env_remove("TAPECTL_MHVTL");
    cmd
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn refused(script: &str, opt_in: bool, args: &[&str], why: &str) {
    let mut cmd = bash(&[script]);
    cmd.args(args);
    if opt_in {
        cmd.env("TAPECTL_MHVTL", "1");
    }
    let out = cmd.output().unwrap();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{script}: {err}");
    assert!(err.contains(why), "{script}: {err}");
}

#[test]
fn the_scripts_parse() {
    for script in [PACKAGE, UPGRADE, WRAPPER, LIB] {
        let out = bash(&["-n", script]).output().unwrap();
        assert!(out.status.success(), "{script}: {}", text(&out.stderr));
    }
}

#[test]
fn without_the_mhvtl_opt_in_they_refuse() {
    for script in [PACKAGE, UPGRADE] {
        refused(
            script,
            false,
            &["--device", "/dev/null"],
            "TAPECTL_MHVTL=1 not set",
        );
    }
}

#[test]
fn with_no_drive_named_they_refuse() {
    for script in [PACKAGE, UPGRADE] {
        refused(script, true, &[], "--device not given");
    }
}

/// The positive control for the two refusals above: with the opt-in and a
/// device named, each gets as far as the mhvtl check, and refuses a node no
/// `/dev/tape/by-id/*XYZZY*-nst` link names. That check keeps it off a real
/// drive.
#[test]
fn a_drive_that_is_not_mhvtl_is_refused_before_anything_opens_it() {
    for script in [PACKAGE, UPGRADE] {
        refused(
            script,
            true,
            &["--device", "/dev/null"],
            "is not an mhvtl drive",
        );
    }
}

/// Every program of the two scripts that changes a machine, opens a device or
/// starts a build, or asks one of them.
const CHANGES_THE_MACHINE: [&str; 21] = [
    "sudo",
    "sg",
    "apt-get",
    "apt",
    "dpkg",
    "dpkg-query",
    "systemctl",
    "mt",
    "mtx",
    "lsscsi",
    "sg_read_attr",
    "cargo",
    "git",
    "flock",
    "python3",
    "age-keygen",
    "mkdir",
    "rm",
    "cp",
    "tapectl",
    "tapectl-op",
];

/// `script --dry-run`, with each program of [`CHANGES_THE_MACHINE`] a stub that
/// notes its call. Gives what it printed, and the calls.
fn dry_run(script: &str, args: &[&str]) -> (Output, String) {
    let tmp = TempDir::new().unwrap();
    let calls = tmp.path().join("calls");
    for program in CHANGES_THE_MACHINE {
        stub::executable(
            &tmp.path().join(program),
            &format!("#!/bin/sh\necho \"{program} $*\" >>'{}'\n", calls.display()),
        );
    }
    let path = format!(
        "{}:{}",
        tmp.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = bash(&[script, "--dry-run"]);
    let out = cmd.args(args).env("PATH", path).output().unwrap();
    (out, std::fs::read_to_string(&calls).unwrap_or_default())
}

fn plan(script: &str) -> String {
    let (out, calls) = dry_run(script, &[]);
    assert!(out.status.success(), "{script}: {}", text(&out.stderr));
    assert_eq!(calls, "", "{script} --dry-run started a program");
    text(&out.stdout)
}

/// The arguments of each tapectl and tapectl-op line of a plan.
fn tapectl_lines(plan: &str) -> Vec<Vec<String>> {
    plan.lines()
        .filter_map(|line| {
            let line = line.trim_start().strip_prefix("$ ")?;
            line.strip_prefix("/usr/bin/tapectl-op ")
                .or_else(|| line.strip_prefix("/usr/bin/tapectl "))
        })
        .map(|args| {
            assert!(!args.contains('\''), "a quoted word: {args}");
            args.split(' ').map(String::from).collect()
        })
        .collect()
}

#[test]
fn a_dry_run_prints_the_plan_and_touches_nothing() {
    let whole = plan(PACKAGE);
    let mut from = 0;
    // The parts of leg 4, in the plan's order; the upgrade's are printed by the
    // second script, which the first one runs.
    for part in [
        "[build]",
        // Before the package: a lock file of the developer's would stay his.
        "sudo rm -rf /run/tapectl",
        "sudo apt-get install -y",
        "[setup_stops_at_the_escrow_question]",
        "[setup_goes_on_to_the_end]",
        "[setup_again_changes_nothing]",
        "/usr/bin/tapectl rehearse ",
        "/usr/bin/tapectl-op collection run ",
        "/usr/bin/tapectl-op volume write ",
        "tapectl-backup.service",
        "tapectl-audit.service",
        "tapectl-drive-poll.service",
        "scripts/check-tapectl-op.sh",
        "scripts/upgrade-mhvtl.sh",
        "[stand_in]",
        "[finish]",
        "[downgrade_refused_without_roots_word]",
        "[way_back_as_printed]",
        "[the_old_program_is_back]",
        "sudo apt-get purge -y tapectl",
        "sudo rm -rf /etc/tapectl",
    ] {
        let at = whole[from..]
            .find(part)
            .unwrap_or_else(|| panic!("no {part} after byte {from} of:\n{whole}"));
        from += at;
    }
    assert!(plan(UPGRADE).contains("[way_back_as_printed]"));
}

#[test]
fn every_tapectl_line_of_the_plan_is_one_this_build_takes() {
    let lines = tapectl_lines(&plan(PACKAGE));
    assert!(lines.len() >= 9, "{lines:?}");
    for args in &lines {
        let argv: Vec<std::ffi::OsString> = std::iter::once("tapectl")
            .chain(args.iter().map(String::as_str))
            .map(Into::into)
            .collect();
        if let Err(e) = tapectl::cli::try_parse_from(&argv) {
            panic!("tapectl {}: {e}", args.join(" "));
        }
    }
}

/// The refusal the scenario looks for is the program's own words.
#[test]
fn the_refusal_of_a_known_cartridge_is_spelled_as_the_scenario_reads_it() {
    let words = "is a cartridge of this archive";
    for file in [PACKAGE, "src/rehearse.rs"] {
        let text = std::fs::read_to_string(repo().join(file)).unwrap();
        assert!(text.contains(words), "{file}");
    }
}

/// A shell function of a script, and nothing else of it: `body`, run after the
/// function is defined.
fn with_function(script: &str, function: &str, body: &str, args: &[&str]) -> Output {
    let line = format!(
        "set -eu; eval \"$(sed -n '/^{function}() {{/,/^}}/p' {script})\"; \
         declare -F {function} >/dev/null; {body}"
    );
    let mut cmd = bash(&["-c", &line, "_"]);
    cmd.args(args).output().unwrap()
}

/// The stand-in's stamp on this tree's own files: they are edited by their
/// text, so a change to them must not make the upgrade leg stop at its start.
#[test]
fn the_stand_in_is_stamped_with_a_version_a_migration_and_notes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src/db")).unwrap();
    std::fs::create_dir_all(root.join("docs/releases")).unwrap();
    for file in ["Cargo.toml", "Cargo.lock", "src/db/mod.rs"] {
        std::fs::copy(repo().join(file), root.join(file)).unwrap();
    }
    let out = with_function(
        UPGRADE,
        "stamp",
        "stamp \"$@\"",
        &[&root.display().to_string(), "9.8.7", "a-test"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap();
    assert!(read("Cargo.toml").contains("\nversion = \"9.8.7\"\n"));
    assert!(read("Cargo.lock").contains("name = \"tapectl\"\nversion = \"9.8.7\"\n"));
    assert!(read("docs/releases/9.8.7.md").contains("\n## Upgrading\n"));
    let db = read("src/db/mod.rs");
    let (added, seam) = (
        db.find("ms.push(M::up(\"CREATE TABLE upgrade_stand_in"),
        db.find("ms.extend(pending_test_migration());"),
    );
    assert!(added.is_some() && added < seam, "{added:?} {seam:?}");
}

/// The way back is run as `tapectl setup --system` printed it
/// (`src/setup/system/upgrade.rs`, `way_back`), so its lines are read from that
/// text and nothing around them is.
#[test]
fn the_way_backs_lines_are_read_as_they_were_printed() {
    let tmp = TempDir::new().unwrap();
    let printed = tmp.path().join("finish.out");
    let lines = [
        "sha256sum -c tapectl_2.6.0_amd64.deb.sha256",
        "sudo touch /etc/tapectl/allow-downgrade",
        "sudo apt install ./tapectl_2.6.0_amd64.deb",
        "tapectl-op db import /s/tapectl.db.before-schema-2",
        "tapectl-op db fsck",
        "tapectl setup --system --answers /s/answers.toml",
    ];
    let before = "  running tapectl-op db backup /b\n  sudo systemctl stop x\n";
    let after =
        "The import loses what the catalog recorded after that copy\n  sudo systemctl start x\n";
    std::fs::write(
        &printed,
        format!(
            "{before}  To go back to 2.6.0, with tapectl_2.6.0_amd64.deb from its page:\r\n    {}\r\n  {after}",
            lines.join("\r\n      ")
        ),
    )
    .unwrap();
    let out = with_function(
        LIB,
        "way_back_lines",
        "way_back_lines \"$1\"",
        &[&printed.display().to_string()],
    );
    assert_eq!(
        text(&out.stdout).lines().collect::<Vec<_>>(),
        lines,
        "{}",
        text(&out.stderr)
    );
    // The two texts the shell looks for are the program's.
    let upgrade = std::fs::read_to_string(repo().join("src/setup/system/upgrade.rs")).unwrap();
    for spelled in ["\"To go back to {from}, with", "\"  this one only if "] {
        assert!(upgrade.contains(spelled), "upgrade.rs: {spelled}");
    }
}

/// `step_install` over a lock folder of the test's own, with this shell holding
/// the tape lock as the script does by then. Nothing is run: `run` notes its
/// command, and whether the tape lock was held at that moment. Gives the exit
/// status, the notes, and whether the lock is free at the end.
fn install_step(before: &str) -> (Output, String) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("run-tapectl");
    std::fs::create_dir(&dir).unwrap();
    let body = r#"
        eval "$(sed -n '/^no_drive_lock_held() {/,/^}/p' scripts/package-mhvtl.sh)"
        die() { echo "$*" >&2; exit 7; }
        . scripts/lib/tape-lock.sh
        TAPE_LOCK_DIR_DEFAULT="$1" TAPE_LOCK="$1/tape.lock"
        DRY=0 RUN=/nowhere DEB=/nowhere/t.deb VERSION=9.8.7
        lock() { if flock -n "$TAPE_LOCK" true; then echo free; else echo held; fi; }
        run() { echo "$* [$(lock)]"; }
        run_to() { shift; echo "$*"; }
        says() { :; }
        truth() { :; }
        chmod 0700 "$1"
        tape_lock_take 9 "$TAPE_LOCK"
        eval "$2"
        rc=0; step_install || rc=$?
        echo "after [$(lock)]"
        exit "$rc"
    "#;
    let folder = dir.display().to_string();
    let out = with_function(PACKAGE, "step_install", body, &[&folder, before]);
    let notes = text(&out.stdout).replace(&folder, "LOCKS");
    (out, notes)
}

/// The folder goes while the tape lock is held, and the lock is let go before
/// the package comes, even when a child of the build still has the descriptor.
#[test]
fn the_lock_folder_goes_while_the_tape_lock_is_held() {
    // An acceptance's lock file that nobody holds is no reason to stop.
    for before in ["", ": >\"$TAPE_LOCK.nst9\"", "sleep 3 >/dev/null 2>&1 &"] {
        let (out, notes) = install_step(before);
        assert!(out.status.success(), "{before}: {}", text(&out.stderr));
        assert_eq!(
            notes,
            "sudo rm -rf LOCKS [held]\nsudo apt-get install -y /nowhere/t.deb\nafter [free]\n",
            "{before}"
        );
    }
}

/// An acceptance on another mhvtl drive holds that drive's lock alone. One that
/// began during the build keeps its folder, and nothing is installed.
#[test]
fn a_drives_own_lock_taken_during_the_build_stops_the_install() {
    let (out, notes) = install_step("exec 8>\"$TAPE_LOCK.nst9\"; flock -n 8");
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert_eq!(notes, "after [held]\n");
    let err = text(&out.stderr);
    assert!(
        err.contains("tape.lock.nst9: an acceptance is using that drive"),
        "{err}"
    );
}

/// The lock is taken before the changer is asked to load anything, and so before
/// the build, whose end is long after.
#[test]
fn the_tape_lock_is_taken_before_the_changer_moves_and_before_the_build() {
    let script = std::fs::read_to_string(repo().join(PACKAGE)).unwrap();
    let at = |what: &str| script.find(what).unwrap_or_else(|| panic!("no {what}"));
    let take = at("\n    tape_lock_take 9 \"$TAPE_LOCK\"");
    assert!(at("\n    [ \"$TAPE_LOCK\" = \"$TAPE_LOCK_DIR_DEFAULT/tape.lock\" ] || die") < take);
    assert!(take < at("/scripts/mhvtl-device.sh\" --tape"));
    assert!(take < at("check build step_build"));
}

/// The dev VM's answers, moved into a run's folder: no place outside it is left,
/// and the drive is the one named.
#[test]
fn the_runs_answers_name_no_place_outside_its_folder() {
    let tmp = TempDir::new().unwrap();
    let run = tmp.path().display().to_string();
    let out = with_function(
        PACKAGE,
        "write_answers",
        "REPO=$PWD RUN=$1 DEVICE=/dev/tape/by-id/scsi-XYZZY_A9-nst GEN=L6; write_answers",
        &[&run],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let answers = std::fs::read_to_string(Path::new(&run).join("answers.toml")).unwrap();
    let toml: toml::Table = answers.parse().unwrap();
    for (key, place) in [
        ("state", "state"),
        ("logs", "logs"),
        ("staging", "staging"),
        ("backup-dir", "backups"),
        ("kit-out", "kit"),
        ("rehearse-work", "rehearsal"),
    ] {
        assert_eq!(toml[key].as_str(), Some(&*format!("{run}/{place}")));
    }
    assert_eq!(
        toml["device"].as_str(),
        Some("/dev/tape/by-id/scsi-XYZZY_A9-nst")
    );
    assert_eq!(toml["generation"].as_str(), Some("LTO-6"));
    let left: Vec<&str> = answers
        .lines()
        .filter(|l| !l.starts_with('#') && l.contains("/scratch/fr-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// `check-tapectl-op.sh --list` starts nothing, and every command it expects at
/// raised priority is one this build has.
#[test]
fn the_wrappers_check_lists_commands_this_build_has() {
    use clap::CommandFactory;
    let out = bash(&[WRAPPER, "--list"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let listed = text(&out.stdout);
    assert!(listed.contains("\nplain: tapectl-op volume info write\n"));
    let cli = tapectl::cli::Cli::command();
    let mut raised = 0;
    for line in listed.lines() {
        let Some(args) = line.strip_prefix("raised: tapectl-op ") else {
            continue;
        };
        let mut words = args.split(' ');
        let mut path = Vec::new();
        while path.len() < 2 {
            match words.next().expect(line) {
                "--home" | "--config" => {
                    words.next();
                }
                option if option.starts_with('-') => {}
                word => path.push(word),
            }
        }
        let found = cli
            .find_subcommand(path[0])
            .and_then(|c| c.find_subcommand(path[1]));
        assert!(found.is_some(), "{line}");
        raised += 1;
    }
    assert!(raised >= 20, "{raised} raised lines");
}
