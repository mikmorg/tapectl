//! The package's tree, `packaging/tree/`: the files a tapectl package
//! installs, as they are installed (docs/design/v2.6-install-plan.md 3.2, 3.5
//! and 4.3; task T2.1). Nothing is rendered into them any more, so they are
//! read here as they lie.
//!
//! Three parts:
//!
//! 1. the tree as a whole: its files and modes, no placeholder, no host's
//!    name, no sudoers line (ADR-0012 item 58), every script linted;
//! 2. the units, the timers and the tmpfiles rule, as data;
//! 3. `build-gnu-tar.sh`, run for real over a stand-in source.
//!
//! The three scheduled wrappers are run by `tests/scheduled_audit.rs`,
//! `scheduled_drive_poll.rs` and `scheduled_backup.rs`. Until 2.6.0 a shell
//! installer rendered these files on each host, and those suites held its
//! render: where each of its tests went is in
//! `docs/design/v2.6-guarantees.md`, part 2. A host's own folders now reach
//! systemd through the drop-in `tapectl setup --system` writes, so the
//! refusals of a bad path are that command's (`src/setup/system/`).
//!
//! Ungated: no device, no catalog, no root, and nothing under `/etc` or `/var`.

#[path = "common/stub.rs"]
mod stub;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const TREE: &str = "packaging/tree";
/// Where the package puts its units (the plan's 3.2): under `/usr/lib`, never
/// `/lib` (Debian Policy 10.1; the plan's T2.1 and R5 section 4). `UNIT_REL`
/// is the same folder inside the tree.
const UNIT_DIR: &str = "packaging/tree/usr/lib/systemd/system";
const UNIT_REL: &str = "usr/lib/systemd/system/";
const WRAPPER_DIR: &str = "packaging/tree/usr/lib/tapectl";
const TAR_BUILD: &str = "packaging/tree/usr/share/doc/tapectl/build-gnu-tar.sh";

const SERVICES: [&str; 3] = ["tapectl-audit", "tapectl-backup", "tapectl-drive-poll"];

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

/// Every file under the tree, as a path from the tree's top, sorted.
fn tree_files() -> Vec<String> {
    fn walk(dir: &Path, top: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, top, out);
            } else {
                out.push(p.strip_prefix(top).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let top = repo().join(TREE);
    let mut out = Vec::new();
    walk(&top, &top, &mut out);
    out.sort();
    out
}

/// The lines of `text` that are neither a comment nor blank, trimmed.
fn code(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// A unit file as data: `(section, line)` for each setting, in order.
fn unit_text(text: &str) -> Vec<(String, String)> {
    let mut section = String::new();
    let mut out = Vec::new();
    for l in code(text) {
        if l.starts_with('[') {
            section = l;
        } else {
            out.push((section.clone(), l));
        }
    }
    out
}

fn unit(name: &str) -> Vec<(String, String)> {
    unit_text(&read(&format!("{UNIT_DIR}/{name}")))
}

/// The settings of `section`, as whole lines.
fn section(unit: &[(String, String)], section: &str) -> Vec<String> {
    unit.iter()
        .filter(|(s, _)| s == section)
        .map(|(_, l)| l.clone())
        .collect()
}

/// The values of `Key=` in `section`, in order.
fn values(unit: &[(String, String)], sec: &str, key: &str) -> Vec<String> {
    section(unit, sec)
        .iter()
        .filter_map(|l| l.strip_prefix(&format!("{key}=")).map(str::to_owned))
        .collect()
}

/// The sections of a unit, each once, in order.
fn sections(unit: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (s, _) in unit {
        if out.last() != Some(s) {
            out.push(s.clone());
        }
    }
    out
}

/// `@NAME@` tokens in `text`: what the old installer substituted.
fn placeholders(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_uppercase() || bytes[j] == b'_') {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'@' {
                out.push(text[i..=j].to_string());
                i = j;
            }
        }
        i += 1;
    }
    out
}

// ------------------------------------------------------------------------
// 1. The tree as a whole
// ------------------------------------------------------------------------

/// The files of the plan's 3.2 that this task makes, each with the mode it is
/// installed with (git keeps the one bit that matters). Nothing of the three
/// pairs, their wrappers or the operator's wrapper can be in the repository
/// and missing from the package: the tree is the list.
#[test]
fn the_tree_holds_the_files_of_the_layout_with_their_modes() {
    let want: &[(&str, bool)] = &[
        ("usr/bin/tapectl-op", true),
        ("usr/lib/systemd/system/tapectl-audit.service", false),
        ("usr/lib/systemd/system/tapectl-audit.timer", false),
        ("usr/lib/systemd/system/tapectl-backup.service", false),
        ("usr/lib/systemd/system/tapectl-backup.timer", false),
        ("usr/lib/systemd/system/tapectl-drive-poll.service", false),
        ("usr/lib/systemd/system/tapectl-drive-poll.timer", false),
        ("usr/lib/tapectl/tapectl-scheduled-audit.sh", true),
        ("usr/lib/tapectl/tapectl-scheduled-backup.sh", true),
        ("usr/lib/tapectl/tapectl-scheduled-drive-poll.sh", true),
        ("usr/lib/tmpfiles.d/tapectl.conf", false),
        ("usr/share/doc/tapectl/build-gnu-tar.sh", true),
    ];
    let have = tree_files();
    // The package installs under /usr alone: a path under /lib, /bin or /sbin
    // is one a merged-/usr host aliases, which a package must not ship, and
    // the folders under /etc and /var are made by the maintainer scripts.
    let outside: Vec<&String> = have.iter().filter(|f| !f.starts_with("usr/")).collect();
    assert!(outside.is_empty(), "outside usr/ in {TREE}: {outside:?}");
    assert_eq!(
        have.iter().filter(|f| f.starts_with(UNIT_REL)).count(),
        6,
        "the three pairs, and no other unit"
    );
    for (path, executable) in want {
        assert!(have.iter().any(|f| f == path), "{path} is not in {TREE}");
        let mode = std::fs::metadata(repo().join(TREE).join(path))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o111 != 0,
            *executable,
            "{path}: mode {:o}",
            mode & 0o7777
        );
    }
}

/// ADR-0012 item 58: the package installs no sudoers line and no limits.d
/// grant. The operators' right to act as the service user is a host's choice,
/// asked by `setup --system` (the plan's 3.4), never a file of the package.
/// Positive control: the same search finds a rule in a sample.
#[test]
fn the_tree_holds_no_sudoers_line_and_no_limits_grant() {
    let grants = |path: &str, text: &str| -> Vec<String> {
        let mut found = Vec::new();
        if path.contains("sudoers") || path.contains("limits.d") || path.starts_with("etc/") {
            found.push(format!("{path}: a file of /etc"));
        }
        for l in text.lines() {
            // A sudoers rule: `WHO HOST=(RUNAS) [NOPASSWD:] COMMAND`.
            let rule =
                l.contains("NOPASSWD") || (l.contains("ALL=(") && !l.trim().starts_with('#'));
            if rule {
                found.push(format!("{path}: {l}"));
            }
        }
        found
    };
    assert_eq!(
        grants(
            "etc/sudoers.d/tapectl-ops",
            "%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl\n"
        )
        .len(),
        2,
        "the search finds a rule and its place"
    );
    assert_eq!(
        grants("usr/x", "%ops ALL=(tapectl) /usr/bin/tapectl\n").len(),
        1
    );
    let files = tree_files();
    assert!(files.len() >= 12, "the walk read the tree: {files:?}");
    for f in &files {
        let text = read(&format!("{TREE}/{f}"));
        assert_eq!(grants(f, &text), Vec::<String>::new());
    }
}

/// Nothing is left to render, and nothing of one host is baked in: no
/// `@NAME@`, no host's or person's name, no folder of home2's. The old
/// install places (`/usr/local/...`) are named by the one file whose subject
/// they are, the tar build. Positive control: each search finds its sample.
#[test]
fn no_placeholder_and_no_host_is_left_in_the_tree() {
    assert_eq!(
        placeholders("User=@SVC_USER@ and @TAPECTL_HOME@, not a@b or @ @"),
        ["@SVC_USER@", "@TAPECTL_HOME@"]
    );
    let hosts = ["home2", "vm-desk1", "mikmorg", "/srv/", "keepsake"];
    for f in tree_files() {
        let text = read(&format!("{TREE}/{f}"));
        assert_eq!(placeholders(&text), Vec::<String>::new(), "{f}");
        for h in hosts {
            assert!(!text.contains(h), "{f} names {h}");
        }
        if f != "usr/share/doc/tapectl/build-gnu-tar.sh" {
            assert!(!text.contains("/usr/local"), "{f} names /usr/local");
        }
        for old in ["install-systemd.sh", "first-run.sh", "/etc/tapectl/home\n"] {
            assert!(!text.contains(old), "{f} names {old:?}");
        }
    }
    assert!(
        read(TAR_BUILD).contains("/usr/local"),
        "the control of the exception"
    );
}

/// Every script of the tree parses under its own shell, and shellcheck has
/// nothing to say where it is installed (as `tests/heir_restore.rs` lints
/// RESTORE.sh).
#[test]
fn lint_every_script_parses_and_shellcheck_is_clean() {
    let mut scripts = Vec::new();
    for f in tree_files() {
        let text = read(&format!("{TREE}/{f}"));
        let Some(first) = text.lines().next().filter(|l| l.starts_with("#!")) else {
            continue;
        };
        let shell = match first {
            "#!/bin/sh" => "sh",
            "#!/usr/bin/env bash" => "bash",
            other => panic!("{f}: an interpreter this test does not know: {other}"),
        };
        let o = Command::new(shell)
            .arg("-n")
            .arg(repo().join(TREE).join(&f))
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{f}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        scripts.push(f);
    }
    assert_eq!(
        scripts.len(),
        5,
        "the five scripts of the tree: {scripts:?}"
    );
    let Some(shellcheck) = on_path("shellcheck") else {
        eprintln!("SKIPPED: `shellcheck` is not installed on this host");
        return;
    };
    for f in scripts {
        let o = Command::new(&shellcheck)
            .arg(repo().join(TREE).join(&f))
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{f}:\n{}",
            String::from_utf8_lossy(&o.stdout)
        );
    }
}

// ------------------------------------------------------------------------
// 2. The units, the timers and the tmpfiles rule
// ------------------------------------------------------------------------

/// Each service runs as the package's service user, from its home, the
/// package's program, through a wrapper the tree holds; the host's values
/// arrive from `/etc/default/tapectl` and a host without the file still runs.
/// No line of a unit carries a value the installer used to write into it.
#[test]
fn each_service_is_the_packages_account_program_and_wrapper() {
    for name in SERVICES {
        let u = unit(&format!("{name}.service"));
        let service = |key: &str| values(&u, "[Service]", key);
        assert_eq!(service("Type"), ["oneshot"], "{name}");
        assert_eq!(service("User"), ["tapectl"], "{name}");
        assert_eq!(
            service("Environment"),
            ["HOME=/var/lib/tapectl", "TAPECTL_BIN=/usr/bin/tapectl"],
            "{name}: the home and the program, and no value of a host"
        );
        assert_eq!(
            service("EnvironmentFile"),
            ["-/etc/default/tapectl"],
            "{name}"
        );
        // It outranks --config (the guarantees ledger's G19), and systemd
        // applies this after Environment= and EnvironmentFile=, a drop-in's too.
        assert_eq!(service("UnsetEnvironment"), ["TAPECTL_HOME"], "{name}");
        let wrapper = format!("{}.sh", name.replace("tapectl-", "tapectl-scheduled-"));
        assert_eq!(
            service("ExecStart"),
            [format!("/usr/lib/tapectl/{wrapper}")],
            "{name}"
        );
        let installed = repo().join(WRAPPER_DIR).join(&wrapper);
        let mode = std::fs::metadata(&installed)
            .unwrap_or_else(|e| panic!("{name} starts {wrapper}, which the tree lacks: {e}"))
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0, "{wrapper} is not executable");
        // The wrapper takes the program from the variable the unit sets.
        assert!(
            read(&format!("{WRAPPER_DIR}/{wrapper}"))
                .contains("\nTAPECTL=${TAPECTL_BIN:-tapectl}\n"),
            "{wrapper}"
        );
    }
}

/// The plan's 3.5 and 7.1. No service can be enabled: only the timers are, so
/// a service has the two sections it needs and no `[Install]`. And each
/// carries the condition that keeps a scheduled run from opening the catalog
/// with a new program before the operator has finished the upgrade.
#[test]
fn no_service_can_be_enabled_and_each_waits_for_a_finished_upgrade() {
    for name in SERVICES {
        let u = unit(&format!("{name}.service"));
        assert_eq!(sections(&u), ["[Unit]", "[Service]"], "{name}");
        assert_eq!(
            values(&u, "[Unit]", "ConditionPathExists"),
            ["!/etc/tapectl/upgrade-pending"],
            "{name}"
        );
        assert!(
            !read(&format!("{UNIT_DIR}/{name}.service")).contains("WantedBy"),
            "{name}: nothing to enable it by"
        );
        // Ordering only, as before: no unit this one pulls in.
        assert_eq!(
            values(&u, "[Unit]", "After"),
            ["network-online.target"],
            "{name}"
        );
        for key in ["Wants", "Requires"] {
            assert_eq!(values(&u, "[Unit]", key), Vec::<String>::new(), "{name}");
        }
    }
    // Positive control: a timer is what can be enabled.
    let t = unit("tapectl-audit.timer");
    assert_eq!(sections(&t), ["[Unit]", "[Timer]", "[Install]"]);
}

/// The settings that fence a service in, as lines.
fn hardening(u: &[(String, String)]) -> Vec<String> {
    section(u, "[Service]")
        .into_iter()
        .filter(|l| {
            [
                "PrivateDevices=",
                "ProtectSystem=",
                "ProtectHome=",
                "NoNewPrivileges=",
                "DevicePolicy=",
                "DeviceAllow=",
            ]
            .iter()
            .any(|k| l.starts_with(k))
        })
        .collect()
}

/// The hardening is as strict as it was. Every service is read-only outside
/// the folders it names and cannot gain a privilege; none sets `ProtectHome=`
/// (the audit walks the units' own trees). `ReadWritePaths=` names the
/// default places, and the ones a host may keep elsewhere carry the leading
/// `-`: such a host's own folders arrive in the drop-in setup writes, which
/// adds to the list, and a default folder that is not there must not stop the
/// unit. Only the backup may write the backup folder.
#[test]
fn the_hardening_is_as_strict_as_it_was() {
    let common = "-/var/lib/tapectl -/var/log/tapectl /etc/tapectl";
    for name in SERVICES {
        let u = unit(&format!("{name}.service"));
        let h = hardening(&u);
        assert!(
            h.contains(&"ProtectSystem=strict".to_string()),
            "{name}: {h:?}"
        );
        assert!(
            h.contains(&"NoNewPrivileges=true".to_string()),
            "{name}: {h:?}"
        );
        assert!(
            !h.iter().any(|l| l.starts_with("ProtectHome")),
            "{name}: {h:?}"
        );
        let want = if name == "tapectl-backup" {
            format!("{common} -/var/backups/tapectl")
        } else {
            common.to_string()
        };
        assert_eq!(values(&u, "[Service]", "ReadWritePaths"), [want], "{name}");
        for key in [
            "ReadOnlyPaths",
            "InaccessiblePaths",
            "BindPaths",
            "ProtectSystem=full",
        ] {
            assert!(
                !section(&u, "[Service]").iter().any(|l| l.starts_with(key)),
                "{name}: {key}"
            );
        }
        let success: &[&str] = match name {
            "tapectl-audit" => &["1 75"],
            _ => &["75"],
        };
        assert_eq!(
            values(&u, "[Service]", "SuccessExitStatus"),
            success,
            "{name}"
        );
    }
}

/// The device boundary, as data (ADR-0012, 2026-10-07 item 29; carried from
/// `tests/scheduled_drive_poll.rs`): the poll's service opens the sg group
/// and nothing else, and never hides it behind PrivateDevices; the audit's
/// and the backup's still have PrivateDevices=true and no device allowance at
/// all. Asserted together, so "made the poll work" can never have meant
/// "relaxed the audit's guard".
#[test]
fn the_poll_may_open_sg_nodes_only_and_the_audit_still_none() {
    let poll: Vec<String> = unit("tapectl-drive-poll.service")
        .into_iter()
        .map(|(_, l)| l)
        .collect();
    let device_lines: Vec<&String> = poll
        .iter()
        .filter(|l| l.starts_with("Device") || l.starts_with("PrivateDevices"))
        .collect();
    assert_eq!(
        device_lines,
        ["DevicePolicy=closed", "DeviceAllow=char-sg rw"],
        "the poll's service: the sg group and nothing else"
    );
    assert!(
        poll.iter()
            .any(|l| l == "ExecStart=/usr/lib/tapectl/tapectl-scheduled-drive-poll.sh"),
        "{poll:?}"
    );
    assert!(poll.iter().any(|l| l == "SuccessExitStatus=75"), "{poll:?}");

    for audit_side in ["tapectl-audit.service", "tapectl-backup.service"] {
        let lines: Vec<String> = unit(audit_side).into_iter().map(|(_, l)| l).collect();
        assert!(
            lines.iter().any(|l| l == "PrivateDevices=true"),
            "{audit_side} keeps PrivateDevices=true: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("DeviceAllow")),
            "{audit_side} allows no device: {lines:?}"
        );
    }

    let timer: Vec<String> = unit("tapectl-drive-poll.timer")
        .into_iter()
        .map(|(_, l)| l)
        .collect();
    assert!(timer.iter().any(|l| l == "Unit=tapectl-drive-poll.service"));
    assert!(
        timer.iter().any(|l| l.starts_with("OnCalendar=*-*-* ")),
        "daily: {timer:?}"
    );
}

/// Carried from `tests/scheduled_backup.rs`
/// (`the_rendered_units_take_75_as_success_and_let_the_backup_write`): exit
/// 75 is success for the backup and the audit, and the backup unit may write
/// its folder under ProtectSystem=strict. The folder is now the default one;
/// a host's own is the drop-in's to add.
#[test]
fn the_units_take_75_as_success_and_let_the_backup_write() {
    let backup = unit("tapectl-backup.service");
    assert_eq!(values(&backup, "[Service]", "SuccessExitStatus"), ["75"]);
    let rw = values(&backup, "[Service]", "ReadWritePaths").remove(0);
    assert!(
        rw.split(' ').any(|p| p == "-/var/backups/tapectl"),
        "the backup folder is not writable under ProtectSystem=strict: {rw}"
    );
    // It is the folder the wrapper writes when the host names no other.
    assert!(read(&format!("{WRAPPER_DIR}/tapectl-scheduled-backup.sh"))
        .contains("\nDIR=${TAPECTL_BACKUP_DIR:-/var/backups/tapectl}\n"));
    let audit = unit("tapectl-audit.service");
    assert_eq!(values(&audit, "[Service]", "SuccessExitStatus"), ["1 75"]);
    for other in ["tapectl-audit.service", "tapectl-drive-poll.service"] {
        let rw = values(&unit(other), "[Service]", "ReadWritePaths").remove(0);
        assert!(
            !rw.contains("backups"),
            "{other} cannot write the backups: {rw}"
        );
    }
}

/// The poll is the only unit that runs a tape command, so the only one at
/// the tape priority (issue #432, ADR-0012 item 58); the audit and the backup
/// stay at normal priority. A unit cannot read a setting from the host's
/// file, so the poll's is fixed, at the defaults `tapectl-op` gives a host
/// that names none: the two are read from the wrapper here, not written
/// twice.
#[test]
fn only_the_poll_runs_at_the_tape_priority_and_at_the_wrappers_defaults() {
    let op = code(&read("packaging/tree/usr/bin/tapectl-op"));
    assert!(op.contains(&"TAPE_NICE=-10".to_string()), "{op:?}");
    assert!(op.contains(&"TAPE_IONICE='-c2 -n0'".to_string()), "{op:?}");
    let priority = |name: &str| -> Vec<String> {
        section(&unit(name), "[Service]")
            .into_iter()
            .filter(|l| {
                l.starts_with("Nice=")
                    || l.starts_with("IOScheduling")
                    || l.starts_with("CPUScheduling")
            })
            .collect()
    };
    assert_eq!(
        priority("tapectl-drive-poll.service"),
        // ionice's class 2 is best-effort; its -n0 the level.
        [
            "Nice=-10",
            "IOSchedulingClass=best-effort",
            "IOSchedulingPriority=0"
        ]
    );
    for other in ["tapectl-audit.service", "tapectl-backup.service"] {
        assert_eq!(priority(other), Vec::<String>::new(), "{other}");
    }
}

/// The timers keep their schedules, catch up after a boot, and start their
/// own service; they are what `setup --system` enables.
#[test]
fn the_timers_keep_their_schedules() {
    let want = [
        ("tapectl-audit", "Mon *-*-* 09:00:00", "30m"),
        ("tapectl-backup", "*-*-* 03:00:00", "15m"),
        ("tapectl-drive-poll", "*-*-* 06:30:00", "30m"),
    ];
    for (name, calendar, delay) in want {
        let t = unit(&format!("{name}.timer"));
        assert_eq!(sections(&t), ["[Unit]", "[Timer]", "[Install]"], "{name}");
        assert_eq!(
            section(&t, "[Timer]"),
            [
                format!("OnCalendar={calendar}"),
                "Persistent=true".to_string(),
                format!("RandomizedDelaySec={delay}"),
                format!("Unit={name}.service"),
            ],
            "{name}"
        );
        assert_eq!(
            section(&t, "[Install]"),
            ["WantedBy=timers.target"],
            "{name}"
        );
    }
}

/// `Documentation=` names a file under `/usr/share/doc/tapectl/`: one the tree
/// holds there, or one of `docs/`, which the package build may copy there (the
/// plan's 3.2 and T2.3). That the built package holds it is
/// `tests/packaging_tree.rs`'s to say. The old units named two files that
/// nothing installed.
#[test]
fn documentation_points_at_files_of_the_doc_folder() {
    let mut seen = 0;
    for f in tree_files() {
        if !f.starts_with(UNIT_REL) {
            continue;
        }
        let u = unit_text(&read(&format!("{TREE}/{f}")));
        let docs = values(&u, "[Unit]", "Documentation");
        assert_eq!(docs.len(), 1, "{f}");
        let name = docs[0]
            .strip_prefix("file:/usr/share/doc/tapectl/")
            .unwrap_or_else(|| {
                panic!("{f}: {} is not a file of the package's doc folder", docs[0])
            });
        assert!(!name.contains('/'), "{f}: {name}");
        assert!(
            repo().join("docs").join(name).is_file()
                || repo()
                    .join(TREE)
                    .join("usr/share/doc/tapectl")
                    .join(name)
                    .is_file(),
            "{f}: there is no {name} to install"
        );
        seen += 1;
    }
    assert_eq!(seen, 6);
}

/// Every setting is one this test knows, in the section systemd reads it in:
/// a misspelt key is ignored by systemd with a line in the journal, and the
/// unit then runs without it. All of these are in systemd 241 (Debian 10).
#[test]
fn every_key_is_one_systemd_reads_in_that_section() {
    let known: &[(&str, &[&str])] = &[
        (
            "[Unit]",
            &[
                "Description",
                "Documentation",
                "After",
                "ConditionPathExists",
            ],
        ),
        (
            "[Service]",
            &[
                "Type",
                "User",
                "Environment",
                "EnvironmentFile",
                "UnsetEnvironment",
                "ExecStart",
                "SuccessExitStatus",
                "Nice",
                "IOSchedulingClass",
                "IOSchedulingPriority",
                "PrivateDevices",
                "DevicePolicy",
                "DeviceAllow",
                "ProtectSystem",
                "ReadWritePaths",
                "NoNewPrivileges",
            ],
        ),
        (
            "[Timer]",
            &["OnCalendar", "Persistent", "RandomizedDelaySec", "Unit"],
        ),
        ("[Install]", &["WantedBy"]),
    ];
    let mut n = 0;
    for f in tree_files() {
        if !f.starts_with(UNIT_REL) {
            continue;
        }
        for (sec, line) in unit_text(&read(&format!("{TREE}/{f}"))) {
            let (key, value) = line
                .split_once('=')
                .unwrap_or_else(|| panic!("{f}: not a setting: {line}"));
            let keys = known
                .iter()
                .find(|(s, _)| *s == sec)
                .unwrap_or_else(|| panic!("{f}: section {sec}"))
                .1;
            assert!(keys.contains(&key), "{f}: {key} in {sec}");
            assert!(!value.is_empty(), "{f}: {key} is empty");
            n += 1;
        }
    }
    assert!(n > 60, "the walk read the units: {n} settings");
}

/// `/run/tapectl`, the directory of the tape lock (#603, ADR-0012 item 333),
/// is the service user's alone: its one caller left is the rehearsal, which
/// runs as the service user (the plan's 3.4). One rule, nothing to render.
#[test]
fn the_tmpfiles_rule_makes_run_tapectl_the_service_users() {
    let conf = read("packaging/tree/usr/lib/tmpfiles.d/tapectl.conf");
    assert_eq!(
        code(&conf),
        ["d /run/tapectl 0700 tapectl tapectl -"],
        "{conf}"
    );
}

/// The tapectl calls of a wrapper, as lines of its code.
fn tapectl_calls(wrapper: &str) -> Vec<String> {
    code(&read(&format!("{WRAPPER_DIR}/{wrapper}")))
        .into_iter()
        .filter(|l| l.contains("\"$TAPECTL\""))
        .collect()
}

/// The plan's 3.3: "the wrapper and the units never rely on the rung. They
/// pass --config /etc/tapectl/config.toml". Every tapectl call a unit makes
/// is in its wrapper, and each is given the flag, before the command's own
/// words. The count is the positive control: the search reads every call.
/// That the flag ARRIVES, and that nothing starts a `tapectl` any other way,
/// is asserted of each run in `tests/scheduled_*.rs`: the stub is first on
/// `PATH` there, so a call that went round `$TAPECTL` would be recorded too,
/// without the flag.
#[test]
fn every_tapectl_call_of_a_unit_is_given_the_system_config() {
    for (name, calls) in [("audit", 2), ("backup", 3), ("drive-poll", 1)] {
        let wrapper = format!("tapectl-scheduled-{name}.sh");
        let lines = code(&read(&format!("{WRAPPER_DIR}/{wrapper}")));
        assert_eq!(
            lines
                .iter()
                .filter(|l| *l == "CONFIG=/etc/tapectl/config.toml")
                .count(),
            1,
            "{wrapper}: the config is named once, and not by the environment"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("CONFIG=") && l != "CONFIG=/etc/tapectl/config.toml"),
            "{wrapper}"
        );
        let found = tapectl_calls(&wrapper);
        assert_eq!(found.len(), calls, "{wrapper}: {found:?}");
        for l in found {
            assert!(
                l.contains("\"$TAPECTL\" --config \"$CONFIG\" "),
                "{wrapper}: {l}"
            );
        }
    }
}

// ------------------------------------------------------------------------
// 3. build-gnu-tar.sh
// ------------------------------------------------------------------------

/// A stub `name` in `dir`: a `/bin/sh` script of `body`.
fn sh_stub(dir: &Path, name: &str, body: &str) {
    stub::executable(&dir.join(name), &format!("#!/bin/sh\n{body}\n"));
}

/// The tar build (the plan's 4.3), which was part 7 of home2's prep script. The real script runs: its download is a
/// stub `curl` that hands over a stand-in source, whose `configure` and
/// `make` "build" a copy of this host's own tar, and its `sudo` is a stub
/// that runs the command as the test's user, into a prefix of the test's.
/// The pin, the prefix and the tool check are replaced after the script is
/// sourced; everything else is the script's own code and the real `tar`,
/// `make`, `sha256sum`, `ldd` and `setfacl`.
mod tar_build {
    use super::*;

    const PIN: &str = "4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16";

    struct Rig {
        dir: TempDir,
    }

    struct Run {
        code: i32,
        output: String,
        /// The `curl` and `sudo` calls, in order.
        calls: Vec<String>,
    }

    /// Whether the pin is replaced by the stand-in source's own sha256.
    #[derive(Clone, Copy, PartialEq)]
    enum Source {
        /// The stand-in is "the pinned release".
        Pinned,
        /// The real pin stands: the stand-in is not what was asked for.
        NotThePin,
    }

    /// The script refuses root, so its runs are for another account. A suite
    /// run as root (a container) says so and holds the refusal alone.
    fn as_root() -> bool {
        let o = Command::new("id").arg("-u").output().unwrap();
        let root = String::from_utf8_lossy(&o.stdout).trim() == "0";
        if root {
            eprintln!("SKIPPED: running as root, which build-gnu-tar.sh refuses");
        }
        root
    }

    /// This host's tar, when it can stand in for a good build: GNU tar 1.35
    /// that links libacl. `None`, with a line saying so, elsewhere and as
    /// root.
    fn good_tar() -> Option<PathBuf> {
        if as_root() {
            return None;
        }
        let tar = on_path("tar")?;
        let version = Command::new(&tar).arg("--version").output().ok()?;
        let first = String::from_utf8_lossy(&version.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        let ldd = Command::new("ldd").arg(&tar).output().ok()?;
        if first != "tar (GNU tar) 1.35" || !String::from_utf8_lossy(&ldd.stdout).contains("libacl")
        {
            eprintln!(
                "SKIPPED: this host's tar ({first}) cannot stand in for a 1.35 built with libacl"
            );
            return None;
        }
        if on_path("make").is_none() || on_path("setfacl").is_none() {
            eprintln!("SKIPPED: `make` or `setfacl` is not installed on this host");
            return None;
        }
        Some(tar)
    }

    impl Rig {
        /// A rig whose stand-in source builds a copy of `built`.
        fn new(built: &Path) -> Rig {
            let dir = TempDir::new().unwrap();
            let bin = dir.path().join("bin");
            let src = dir.path().join("src").join("tar-1.35");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(&src).unwrap();
            // configure: note the switches, and write the Makefile.
            stub::executable(
                &src.join("configure"),
                &format!(
                    "#!/bin/sh\nprefix=/usr/local\nfor a; do case \"$a\" in --prefix=*) prefix=${{a#--prefix=}} ;; esac; done\necho \"$*\" > configure.args\nprintf 'all:\\n\\tmkdir -p src && cp {} src/tar\\ninstall:\\n\\tmkdir -p %s/bin && cp src/tar %s/bin/tar\\n' \"$prefix\" \"$prefix\" > Makefile\n",
                    built.display()
                ),
            );
            let made = Command::new("tar")
                .arg("-C")
                .arg(dir.path().join("src"))
                .arg("-cJf")
                .arg(dir.path().join("stand-in.tar.xz"))
                .arg("tar-1.35")
                .status()
                .unwrap();
            assert!(made.success(), "the stand-in source");
            let calls = dir.path().join("calls");
            sh_stub(
                &bin,
                "curl",
                &format!(
                    "echo \"curl $*\" >> '{calls}'\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) out=$2; shift 2 ;; *) shift ;; esac; done\ncp '{src}' \"$out\"",
                    calls = calls.display(),
                    src = dir.path().join("stand-in.tar.xz").display()
                ),
            );
            sh_stub(
                &bin,
                "sudo",
                &format!("echo \"sudo $*\" >> '{}'\nexec \"$@\"", calls.display()),
            );
            Rig { dir }
        }

        fn prefix(&self) -> PathBuf {
            self.dir.path().join("prefix")
        }

        fn tree(&self) -> PathBuf {
            self.dir
                .path()
                .join("cache")
                .join("tapectl")
                .join("tar-1.35")
        }

        /// The bash program: the script sourced, the rig's values put in
        /// place of the host's, then `body`.
        fn program(&self, source: Source, body: &str) -> String {
            let pin = match source {
                Source::NotThePin => String::new(),
                Source::Pinned => {
                    let o = Command::new("sha256sum")
                        .arg(self.dir.path().join("stand-in.tar.xz"))
                        .output()
                        .unwrap();
                    let sum = String::from_utf8_lossy(&o.stdout);
                    format!("TAR_SHA256={}\n", sum.split(' ').next().unwrap())
                }
            };
            format!(
                ". '{script}'\n{pin}PREFIX='{prefix}'\nDEST=\"$PREFIX/bin/tar\"\ncheck_tools() {{ :; }}\n{body}\n",
                script = repo().join(TAR_BUILD).display(),
                prefix = self.prefix().display()
            )
        }

        fn command(&self, program: &str) -> Command {
            let mut c = Command::new(program);
            c.current_dir(self.dir.path())
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        self.dir.path().join("bin").display(),
                        std::env::var("PATH").unwrap()
                    ),
                )
                .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
                .env("HOME", self.dir.path());
            c
        }

        fn finish(&self, mut c: Command) -> Run {
            let o = c.output().expect("the command starts");
            Run {
                code: o.status.code().unwrap_or(-1),
                output: format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                calls: std::fs::read_to_string(self.dir.path().join("calls"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_owned)
                    .collect(),
            }
        }

        /// `main ARGS` with no terminal.
        fn main(&self, source: Source, args: &str) -> Run {
            let mut c = self.command("setsid");
            c.args(["-w", "bash", "-c"])
                .arg(self.program(source, &format!("main {args}")));
            self.finish(c)
        }

        /// `main` on a terminal of its own, with `answer` typed at the
        /// install question; `None` on a host without python3.
        fn main_on_a_terminal(&self, answer: &str) -> Option<Run> {
            if on_path("python3").is_none() {
                eprintln!("SKIPPED: `python3` is not installed on this host (the question)");
                return None;
            }
            let mut c = self.command("python3");
            c.arg(repo().join("tests/common/script_tty.py"))
                .arg(format!(r#"[["\\[y/N\\] $", ["{answer}"]]]"#))
                .args(["bash", "-c"])
                .arg(self.program(Source::Pinned, "main"));
            Some(self.finish(c))
        }

        fn install_call(&self) -> String {
            format!("sudo make -C {} install", self.tree().display())
        }
    }

    /// The source is the release home2's own tar was built from: the version,
    /// sha256 and place verified against the GNU keyring on 2026-11-17.
    #[test]
    fn the_pin_is_the_release_the_host_prep_built_from() {
        let script = code(&read(TAR_BUILD));
        for line in [
            "TAR_VER=1.35".to_string(),
            format!("TAR_SHA256={PIN}"),
            "TAR_URL=\"https://ftp.gnu.org/gnu/tar/tar-$TAR_VER.tar.xz\"".to_string(),
            "PREFIX=/usr/local".to_string(),
            "DEST=\"$PREFIX/bin/tar\"".to_string(),
        ] {
            assert_eq!(script.iter().filter(|l| **l == line).count(), 1, "{line}");
        }
        assert!(
            script.iter().any(|l| {
                l.contains(
                "./configure --prefix=\"$PREFIX\" --with-posix-acls --with-xattrs --with-selinux=no"
            )
            }),
            "{script:?}"
        );
    }

    /// It refuses to run as root, before it makes a folder or fetches a byte;
    /// `--help` is the header and changes nothing; an option it does not know
    /// is a usage error. (`id` is a stub that says 0.)
    #[test]
    fn it_refuses_root_before_anything() {
        let rig = Rig::new(Path::new("/bin/false"));
        sh_stub(&rig.dir.path().join("bin"), "id", "echo 0");
        let mut c = rig.command("bash");
        c.arg(repo().join(TAR_BUILD)).arg("--yes");
        let r = rig.finish(c);
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(r.output.contains("not as root"), "{}", r.output);
        assert_eq!(r.calls, Vec::<String>::new());
        assert!(!rig.dir.path().join("cache").exists(), "nothing was made");

        let mut c = rig.command("bash");
        c.arg(repo().join(TAR_BUILD)).arg("--help");
        let r = rig.finish(c);
        assert_eq!(r.code, 0, "{}", r.output);
        assert!(
            r.output.contains("/usr/local/bin/tar") && r.output.contains("Usage: bash"),
            "{}",
            r.output
        );
        let mut c = rig.command("bash");
        c.arg(repo().join(TAR_BUILD)).arg("--force");
        let r = rig.finish(c);
        assert_eq!(r.code, 2, "{}", r.output);
        assert!(r.output.contains("unknown option: --force"), "{}", r.output);
        assert_eq!(r.calls, Vec::<String>::new());
    }

    /// What was downloaded is held to the pin: a file that is not the pinned
    /// release is removed, and never unpacked, built or installed. Here the
    /// REAL pin stands and the stand-in source is what arrives.
    #[test]
    fn a_download_that_is_not_the_pinned_release_is_never_unpacked() {
        if as_root() {
            return;
        }
        let rig = Rig::new(Path::new("/bin/false"));
        let r = rig.main(Source::NotThePin, "--yes");
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(
            r.output.contains("checksum mismatch") && r.output.contains(PIN),
            "{}",
            r.output
        );
        assert_eq!(
            r.calls.len(),
            1,
            "the download and nothing after: {:?}",
            r.calls
        );
        assert!(
            r.calls[0].starts_with("curl ")
                && r.calls[0].ends_with("https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz"),
            "{:?}",
            r.calls
        );
        let work = rig.dir.path().join("cache").join("tapectl");
        let left: Vec<String> = std::fs::read_dir(&work)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            Vec::<String>::new(),
            "the file was removed, nothing unpacked"
        );
        assert!(!rig.prefix().exists());
    }

    /// The whole run with `--yes`: the download, the checksum, the build, the
    /// three proofs of the BUILT tar, the one `sudo` (the install), the same
    /// proofs of the installed tar, and the system's tar found as it was.
    #[test]
    fn the_whole_run_installs_after_the_proofs_with_one_sudo() {
        let Some(tar) = good_tar() else {
            return;
        };
        let rig = Rig::new(&tar);
        let r = rig.main(Source::Pinned, "--yes");
        assert_eq!(r.code, 0, "{}", r.output);
        assert_eq!(r.calls.len(), 2, "{:?}", r.calls);
        assert!(r.calls[0].starts_with("curl "), "{:?}", r.calls);
        assert_eq!(r.calls[1], rig.install_call());
        let dest = rig.prefix().join("bin").join("tar");
        assert!(dest.is_file(), "{}", r.output);
        assert_eq!(
            std::fs::read_to_string(rig.tree().join("configure.args"))
                .unwrap()
                .trim(),
            format!(
                "--prefix={} --with-posix-acls --with-xattrs --with-selinux=no",
                rig.prefix().display()
            )
        );
        let proved = r
            .output
            .find("the built tar is 1.35, links libacl, and writes ACL entries by number")
            .unwrap_or_else(|| panic!("the built tar is proved: {}", r.output));
        let installed = r.output.find("$ sudo make").expect("the install is shown");
        assert!(
            proved < installed,
            "proved before it is installed: {}",
            r.output
        );
        assert!(
            r.output.contains("the system's tar is untouched")
                && r.output
                    .contains(&format!("binary = \"{}\"", dest.display())),
            "{}",
            r.output
        );

        // A second run finds it there and passing: nothing is fetched, built
        // or installed again.
        let again = rig.main(Source::Pinned, "");
        assert_eq!(again.code, 0, "{}", again.output);
        assert!(again.output.contains("nothing to do"), "{}", again.output);
        assert_eq!(again.calls, r.calls, "no new call");
    }

    /// It asks before the install. With no terminal and no `--yes` nothing is
    /// installed (no terminal is never a yes); on a terminal, `n` installs
    /// nothing and `y` installs. In each case that installs nothing, `sudo`
    /// is never reached.
    #[test]
    fn it_asks_before_the_install_and_no_answer_is_no() {
        let Some(tar) = good_tar() else {
            return;
        };
        let rig = Rig::new(&tar);
        let r = rig.main(Source::Pinned, "");
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(r.output.contains("no terminal to ask on"), "{}", r.output);
        assert_eq!(r.calls.len(), 1, "the download only: {:?}", r.calls);
        assert!(!rig.prefix().exists(), "nothing was installed");

        let rig = Rig::new(&tar);
        let Some(r) = rig.main_on_a_terminal("n") else {
            return;
        };
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(
            r.output.contains("[y/N]") && r.output.contains("not installed"),
            "{}",
            r.output
        );
        assert_eq!(r.calls.len(), 1, "{:?}", r.calls);
        assert!(!rig.prefix().exists());

        let rig = Rig::new(&tar);
        let r = rig.main_on_a_terminal("y").unwrap();
        assert_eq!(r.code, 0, "{}", r.output);
        assert_eq!(r.calls.last().unwrap(), &rig.install_call());
        assert!(rig.prefix().join("bin").join("tar").is_file());
    }

    /// A build that says 1.35 and does not link libacl (what configure makes
    /// without libacl's headers) is never installed: it fails its proof
    /// before the question.
    #[test]
    fn a_tar_built_without_acl_support_is_never_installed() {
        let Some(_tar) = good_tar() else {
            return;
        };
        let fake = TempDir::new().unwrap();
        sh_stub(fake.path(), "tar", "echo 'tar (GNU tar) 1.35'");
        let rig = Rig::new(&fake.path().join("tar"));
        let r = rig.main(Source::Pinned, "--yes");
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(
            r.output.contains("the built tar does not link libacl"),
            "{}",
            r.output
        );
        assert_eq!(r.calls.len(), 1, "no sudo: {:?}", r.calls);
        assert!(!rig.prefix().exists());

        // And one that is not 1.35 at all is named as that.
        let fake = TempDir::new().unwrap();
        sh_stub(fake.path(), "tar", "echo 'tar (GNU tar) 1.30'");
        let rig = Rig::new(&fake.path().join("tar"));
        let r = rig.main(Source::Pinned, "--yes");
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(
            r.output.contains("the built tar is not GNU tar 1.35"),
            "{}",
            r.output
        );
        assert_eq!(r.calls.len(), 1, "{:?}", r.calls);
    }

    /// The ACL proof reads a real entry out of a real stream: this host's
    /// tar passes; the same tar made to leave `--acls` out writes no entry
    /// (status 1); a folder that cannot be written is "no proof" (status 2),
    /// which is not a pass.
    #[test]
    fn the_acl_proof_tells_an_entry_from_none() {
        let Some(tar) = good_tar() else {
            return;
        };
        let rig = Rig::new(&tar);
        let work = rig.dir.path().join("proof");
        std::fs::create_dir(&work).unwrap();
        let no_acls = rig.dir.path().join("bin").join("tar-without-acls");
        stub::executable(
            &no_acls,
            &format!(
                "#!/bin/bash\nargs=()\nfor a; do [ \"$a\" = --acls ] || args+=(\"$a\"); done\nexec '{}' \"${{args[@]}}\"\n",
                tar.display()
            ),
        );
        let status = |tar: &Path, dir: &Path| -> i32 {
            let mut c = rig.command("bash");
            c.arg("-c").arg(rig.program(
                Source::Pinned,
                &format!(
                    "rc=0; acl_proof '{}' '{}' || rc=$?; exit \"$rc\"",
                    tar.display(),
                    dir.display()
                ),
            ));
            rig.finish(c).code
        };
        assert_eq!(status(&tar, &work), 0, "this host's tar writes the entry");
        assert_eq!(status(&no_acls, &work), 1, "no --acls, no entry");
        assert_eq!(
            status(&tar, &rig.dir.path().join("not-there")),
            2,
            "no proof"
        );
        let left: Vec<_> = std::fs::read_dir(&work).unwrap().collect();
        assert!(left.is_empty(), "the proof's files are removed");
    }

    /// The build tools are named together before anything is fetched, with
    /// the packages that carry them; the script installs none itself.
    #[test]
    fn missing_build_tools_are_named_together() {
        let rig = Rig::new(Path::new("/bin/false"));
        let mut c = rig.command("bash");
        c.arg("-c").arg(format!(
            ". '{}'\nPATH=/nonexistent\ncheck_tools\n",
            repo().join(TAR_BUILD).display()
        ));
        let r = rig.finish(c);
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(
            r.output
                .contains("missing: cc,make,curl,xz,sha256sum,setfacl,ldd,sudo")
                && r.output.contains("libacl1-dev"),
            "{}",
            r.output
        );
        assert_eq!(r.calls, Vec::<String>::new());
        let script = code(&read(TAR_BUILD));
        assert!(
            !script
                .iter()
                .any(|l| l.contains("apt-get install") && !l.contains("die ")),
            "it names the packages and installs none"
        );
        // The one `sudo` of the script is the install, behind the question,
        // and the install stands between the two proofs.
        let sudo: Vec<&String> = script
            .iter()
            .filter(|l| l.split_whitespace().any(|w| w == "sudo") && !l.contains("die \""))
            .collect();
        assert_eq!(sudo, ["run sudo make -C \"$tree\" install"]);
        let at = |needle: &str| -> usize {
            script
                .iter()
                .position(|l| l.starts_with(needle))
                .unwrap_or_else(|| panic!("no line starts with {needle:?}"))
        };
        assert!(at("confirm \"Install it into") < at("run sudo make"));
        assert!(at("prove \"$tree/src/tar\" \"the built tar\"") < at("install_built \"$tree\""));
        assert!(at("before=\"$(system_tar_sums)\"") < at("install_built \"$tree\""));
        assert!(at("install_built \"$tree\"") < at("prove \"$DEST\" \"$DEST\""));
        assert!(at("prove \"$DEST\" \"$DEST\"") < at("[ \"$(system_tar_sums)\" = \"$before\" ]"));
    }
}
