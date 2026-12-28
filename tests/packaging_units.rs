//! The package's tree, `packaging/tree/`: the files a tapectl package
//! installs, as they are installed (docs/design/v2.6-install-plan.md 3.2, 3.5
//! and 4.3; task T2.1). Nothing is rendered into them any more, so they are
//! read here as they lie.
//!
//! Four parts:
//!
//! 1. the tree as a whole: its files and modes, no placeholder, no host's
//!    name, no sudoers line (ADR-0012 item 58), every script linted;
//! 2. the units, the timers and the tmpfiles rule, as data;
//! 3. the three scheduled wrappers, run for real over a stub `tapectl` and a
//!    stub `curl`;
//! 4. `build-gnu-tar.sh`, run for real over a stand-in source.
//!
//! **What was carried from the tests of the rendered units**
//! (`tests/scheduled_audit.rs`, `scheduled_drive_poll.rs`,
//! `scheduled_backup.rs`, which go on holding `contrib/systemd/` until the old
//! installer is retired). Every test of a wrapper is here under its own name,
//! in the module of its wrapper, and so are the two of the unit files
//! (`the_poll_may_open_sg_nodes_only_and_the_audit_still_none`,
//! `the_units_take_75_as_success_and_let_the_backup_write`). The rest held
//! `scripts/install-systemd.sh`, which the package has no part of:
//!
//! - `a_backup_dir_with_an_ampersand_is_refused`,
//!   `a_tapectl_home_with_a_single_quote_is_refused`,
//!   `a_path_systemd_would_reread_is_refused_by_name`,
//!   `a_relative_or_inside_the_home_backup_dir_is_refused`,
//!   `clean_paths_still_render`: refusals of a value on its way INTO a unit.
//!   No value enters a packaged unit. A host's folders reach systemd through
//!   the drop-in `tapectl setup --system` writes, so these are that command's
//!   to hold (the plan's 5.1: "every value that reaches a unit, a drop-in,
//!   /etc/default/tapectl or a sudo command line").
//! - `the_tape_priority_shapes_are_refused_by_reason`: carried to
//!   `tests/packaging_wrapper.rs`, where `tapectl-op` now reads the two
//!   values itself. The poll's unit takes none: its priority is fixed (below).
//! - `a_rerun_without_backup_dir_refuses_to_move_the_installed_one`,
//!   `a_backup_dir_under_a_missing_parent_is_refused`,
//!   `an_existing_backup_dir_not_the_service_users_0700_is_refused`,
//!   `a_named_backup_dir_moves_the_installed_one_and_says_so`,
//!   `the_same_disk_under_two_filesystems_is_warned`,
//!   `a_reinstall_names_the_environment_lines_it_drops`,
//!   `a_dot_tapectl_beside_the_tapectl_home_is_refused`: what the installer
//!   did around the units (the backup folder, a re-run, a second home). The
//!   package's units are never written twice, so there is no re-run here;
//!   the folder and the second home are `setup --system`'s and the program's.
//! - `the_installer_installs_the_poll`: its subject was a list in the
//!   installer. Here the tree itself is the list
//!   (`the_tree_holds_the_files_of_the_layout_with_their_modes`).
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
/// The units and wrappers the old installer renders, while they exist.
const OLD: &str = "contrib/systemd";

const SERVICES: [&str; 3] = ["tapectl-audit", "tapectl-backup", "tapectl-drive-poll"];

/// What every tapectl call of a packaged wrapper starts with.
const CONFIG_FLAG: &str = "--config /etc/tapectl/config.toml";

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
    if repo().join(OLD).join("tapectl-op.in").exists() {
        assert_eq!(
            placeholders(&read(&format!("{OLD}/tapectl-op.in"))).len(),
            5,
            "the old wrapper's five values"
        );
    }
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
/// unit. Only the backup may write the backup folder. While the old units
/// exist, each service's fence is the old one's line for line.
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
        let old = repo().join(OLD).join(format!("{name}.service"));
        if old.exists() {
            let old = unit_text(&std::fs::read_to_string(old).unwrap());
            assert_eq!(h, hardening(&old), "{name}: the old unit's fence");
            assert_eq!(
                values(&u, "[Service]", "SuccessExitStatus"),
                values(&old, "[Service]", "SuccessExitStatus"),
                "{name}"
            );
        }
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
/// own service; they are what `setup --system` enables. While the old timers
/// exist these are theirs, byte for byte.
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
        let old = repo().join(OLD).join(format!("{name}.timer"));
        if old.exists() {
            assert_eq!(
                read(&format!("{UNIT_DIR}/{name}.timer")),
                std::fs::read_to_string(old).unwrap(),
                "{name}.timer"
            );
        }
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
/// is asserted of each run in part 3: the stub is first on `PATH` there, so a
/// call that went round `$TAPECTL` would be recorded too, without the flag.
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

/// "Changed only as far as the new units need": while the old wrappers
/// exist, the code of each packaged one is the old one's, line for line, with
/// the config named once and given to each call. So every healthcheck
/// variable and every exit-status rule is where it was (ADR-0012 items 250
/// and 371 Q6); part 3 holds them by running them.
#[test]
fn the_wrappers_code_is_the_old_wrappers_but_for_the_config_flag() {
    for name in ["audit", "backup", "drive-poll"] {
        let wrapper = format!("tapectl-scheduled-{name}.sh");
        let old = repo().join(OLD).join(&wrapper);
        if !old.exists() {
            eprintln!("{OLD}/{wrapper} is retired: nothing to compare with");
            continue;
        }
        let old = code(&std::fs::read_to_string(old).unwrap());
        let new: Vec<String> = code(&read(&format!("{WRAPPER_DIR}/{wrapper}")))
            .into_iter()
            .filter(|l| l != "CONFIG=/etc/tapectl/config.toml")
            .map(|l| l.replace("\"$TAPECTL\" --config \"$CONFIG\" ", "\"$TAPECTL\" "))
            .collect();
        assert_eq!(new, old, "{wrapper}");
        assert!(old.len() > 20, "{wrapper}: the old wrapper was read");
    }
}

// ------------------------------------------------------------------------
// 3. The scheduled wrappers, run
// ------------------------------------------------------------------------

/// A stub `name` in `dir`: a `/bin/sh` script of `body`.
fn sh_stub(dir: &Path, name: &str, body: &str) {
    stub::executable(&dir.join(name), &format!("#!/bin/sh\n{body}\n"));
}

/// The first lines of a stub `tapectl`: its words are written to `calls`, and
/// the config flag is stepped over, so the rest of the stub reads the command
/// as the old stubs did.
fn recording(calls: &Path) -> String {
    format!(
        "echo \"$*\" >> '{}'\n[ \"$1\" = --config ] && shift 2",
        calls.display()
    )
}

/// Every call the stub `tapectl` recorded was given the system config, first;
/// returns the calls without it.
fn calls_with_the_config(calls: &Path) -> Vec<String> {
    std::fs::read_to_string(calls)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            l.strip_prefix(CONFIG_FLAG)
                .unwrap_or_else(|| panic!("a tapectl call without the system config: {l}"))
                .trim_start()
                .to_owned()
        })
        .collect()
}

/// `tests/scheduled_audit.rs`, over the packaged wrapper (issue #408; the
/// warnings check, ADR-0012 item 371 Q6).
mod audit_wrapper {
    use super::*;

    /// What one run of the wrapper did.
    struct Run {
        code: i32,
        output: String,
        /// The healthcheck paths pinged, in order ("" is the success ping).
        pings: Vec<String>,
        /// The same of the second check, `TAPECTL_WARNINGS_HEALTHCHECK_URL`.
        warnings: Vec<String>,
        /// tapectl's commands, each given the system config.
        calls: Vec<String>,
    }

    /// Run the wrapper over a `tapectl` whose `audit` exits `audit_rc`.
    fn run(audit_rc: i32) -> Run {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls = dir.path().join("calls");
        sh_stub(
            &bin,
            "tapectl",
            &format!(
                "{}\n[ \"$1\" = audit ] && exit {audit_rc}\nexit 0",
                recording(&calls)
            ),
        );
        let pings = dir.path().join("pings");
        // The last argument is the URL; record what follows the base.
        sh_stub(
            &bin,
            "curl",
            &format!(
                "for a; do url=$a; done\necho \"${{url#http://hc.invalid/}}\" >> {}",
                pings.display()
            ),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = Command::new("bash")
            .arg(format!("{WRAPPER_DIR}/tapectl-scheduled-audit.sh"))
            .current_dir(repo())
            .env("PATH", path)
            .env("TAPECTL_BIN", bin.join("tapectl"))
            .env("TAPECTL_HEALTHCHECK_URL", "http://hc.invalid/x")
            .env("TAPECTL_WARNINGS_HEALTHCHECK_URL", "http://hc.invalid/w")
            .output()
            .expect("bash must be available");
        let pinged = std::fs::read_to_string(&pings).unwrap_or_default();
        let of = |check: &str| -> Vec<String> {
            pinged
                .lines()
                .filter_map(|l| l.strip_prefix(check))
                .map(str::to_owned)
                .collect()
        };
        Run {
            code: out.status.code().expect("exited"),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            pings: of("x"),
            warnings: of("w"),
            calls: calls_with_the_config(&calls),
        }
    }

    /// The owner's ruling of 2026-12-25: a second check is red while the
    /// audit is not clean, warnings included, and green again once it is; a
    /// run with no verdict leaves it as it was. The first check is as it was.
    #[test]
    fn the_warnings_check_is_red_until_the_audit_is_clean() {
        for (rc, want) in [
            (0, &[""][..]),
            (1, &["/fail"]),
            (2, &["/fail"]),
            (70, &[]),
            (75, &[]),
            (101, &[]),
        ] {
            let r = run(rc);
            assert_eq!(r.warnings, want, "exit {rc}: {}", r.output);
            assert_eq!(r.code, rc);
        }
    }

    /// The audit's own contract, unchanged: 0 clean, 1 warnings (both a
    /// success ping), 2 violations (a fail ping), 75 catalog busy (no verdict
    /// ping). The wrapper exits with the audit's code. Both of its tapectl
    /// calls carry the system config.
    #[test]
    fn the_audits_named_codes_keep_their_meaning() {
        let clean = run(0);
        assert_eq!(clean.code, 0);
        assert!(clean.output.contains("audit: clean"), "{}", clean.output);
        assert_eq!(clean.pings, ["/start", ""]);
        assert_eq!(clean.calls, ["audit", "report verify-status"]);

        let warn = run(1);
        assert_eq!(warn.code, 1);
        assert!(warn.output.contains("warnings only"), "{}", warn.output);
        assert_eq!(warn.pings, ["/start", ""]);

        let violations = run(2);
        assert_eq!(violations.code, 2);
        assert!(
            violations.output.contains("audit: VIOLATIONS"),
            "{}",
            violations.output
        );
        assert_eq!(violations.pings, ["/start", "/fail"]);
        assert_eq!(violations.calls, ["audit", "report verify-status"]);

        let busy = run(75);
        assert_eq!(busy.code, 75);
        assert!(busy.output.contains("catalog busy"), "{}", busy.output);
        assert_eq!(busy.pings, ["/start"]);
    }

    /// ADR-0012, 2026-10-07 item 19: `tapectl audit` exits 70 (`EX_SOFTWARE`)
    /// when it stops on an error — the code it used to share with
    /// violations. The wrapper names it as the audit's own error: no verdict,
    /// a fail ping, the code passed through, and never "VIOLATIONS".
    #[test]
    fn exit_70_is_the_audit_s_own_error_not_violations() {
        let r = run(70);
        assert_eq!(r.code, 70);
        assert!(
            r.output
                .contains("audit: no verdict (exit 70) — the audit stopped on an error"),
            "{}",
            r.output
        );
        assert!(!r.output.contains("VIOLATIONS"), "{}", r.output);
        assert_eq!(r.pings, ["/start", "/fail"]);
    }

    /// Any other code is a run that reached no verdict: never reported as
    /// violations, still a failure (a fail ping, the code passed through) so
    /// a broken audit does not go quiet.
    #[test]
    fn any_other_code_is_no_verdict_never_violations() {
        for rc in [3, 70, 101, 127] {
            let r = run(rc);
            assert_eq!(r.code, rc);
            assert!(
                !r.output.contains("VIOLATIONS"),
                "exit {rc} reported as violations: {}",
                r.output
            );
            assert!(
                r.output.contains(&format!("audit: no verdict (exit {rc})")),
                "exit {rc}: {}",
                r.output
            );
            assert_eq!(r.pings, ["/start", "/fail"], "exit {rc}");
        }
    }
}

/// `tests/scheduled_drive_poll.rs`'s wrapper half, over the packaged wrapper
/// (issue #309; ADR-0012, 2026-10-07 item 29).
mod drive_poll_wrapper {
    use super::*;

    struct Run {
        code: i32,
        output: String,
        /// `<path suffix>|<body>` per ping, in order ("" is the success ping).
        pings: Vec<String>,
        calls: Vec<String>,
    }

    /// Run the wrapper over a `tapectl` whose `drive poll` prints a line and
    /// exits `rc`.
    fn run(rc: i32) -> Run {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls = dir.path().join("calls");
        sh_stub(
            &bin,
            "tapectl",
            &format!(
                "{}\n[ \"$1 $2\" = \"drive poll\" ] || exit 64\necho \"poll said {rc}\"\nexit {rc}",
                recording(&calls)
            ),
        );
        let pings = dir.path().join("pings");
        sh_stub(
            &bin,
            "curl",
            &format!(
                "for a; do url=$a; done\nbody=$(cat)\necho \"${{url#http://hc.invalid/x}}|$body\" >> {}",
                pings.display()
            ),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = Command::new("bash")
            .arg(format!("{WRAPPER_DIR}/tapectl-scheduled-drive-poll.sh"))
            .current_dir(repo())
            .env("PATH", path)
            .env("TAPECTL_BIN", bin.join("tapectl"))
            .env("TAPECTL_DRIVE_HEALTHCHECK_URL", "http://hc.invalid/x")
            .output()
            .expect("bash must be available");
        let pings = std::fs::read_to_string(&pings)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        Run {
            code: out.status.code().expect("exited"),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            pings,
            calls: calls_with_the_config(&calls),
        }
    }

    /// Negative AND positive control, by name: a clean reading pings success,
    /// a reported problem pings `/fail` — so the wrapper can pass neither by
    /// always alerting nor by never alerting. The poll's output is the body.
    #[test]
    fn a_reported_problem_fails_and_a_clean_reading_does_not() {
        let clean = run(0);
        assert_eq!(clean.code, 0);
        assert!(
            clean.output.contains("reported nothing"),
            "{}",
            clean.output
        );
        assert_eq!(clean.pings, ["/start|", "|poll said 0"]);
        assert_eq!(clean.calls, ["drive poll"]);

        let raised = run(1);
        assert_eq!(raised.code, 1);
        assert!(
            raised.output.contains("THE DRIVE REPORTED A PROBLEM"),
            "{}",
            raised.output
        );
        assert_eq!(raised.pings, ["/start|", "/fail|poll said 1"]);
        assert_eq!(raised.calls, ["drive poll"]);
    }

    /// 75: a command holds the drive, nothing was read — logged, no verdict
    /// ping either way.
    #[test]
    fn a_held_drive_is_skipped_without_a_ping() {
        let busy = run(75);
        assert_eq!(busy.code, 75);
        assert!(busy.output.contains("skipped"), "{}", busy.output);
        assert_eq!(busy.pings, ["/start|"]);
    }

    /// Every other code is no reading: a failure, so a poll that cannot look
    /// does not go quiet.
    #[test]
    fn any_other_code_is_no_reading_and_fails() {
        for rc in [2, 70, 101] {
            let r = run(rc);
            assert_eq!(r.code, rc);
            assert!(
                r.output.contains(&format!("no reading (exit {rc})")),
                "exit {rc}: {}",
                r.output
            );
            assert_eq!(r.pings.len(), 2, "exit {rc}: {:?}", r.pings);
            assert!(r.pings[1].starts_with("/fail|"), "exit {rc}: {:?}", r.pings);
        }
    }
}

/// `tests/scheduled_backup.rs`'s wrapper half, over the packaged wrapper
/// (issue #470; review 15 #35).
mod backup_wrapper {
    use super::*;

    struct Run {
        code: i32,
        output: String,
        /// The `tapectl-*.db` files left in the backup directory, sorted.
        left: Vec<String>,
        calls: Vec<String>,
    }

    /// The wrapper with the two values the unit's `EnvironmentFile=` gives it
    /// (`keep` as text, or not set at all), over a `tapectl` whose `db backup
    /// X` writes a SQLite header to X and exits `backup_rc` (no file when it
    /// is not 0) and whose `db fsck` exits `fsck_rc`. The backup directory is
    /// `mnt/backups` under a fresh directory, made with `existing` in it only
    /// when `make_dir`.
    fn run_with(
        backup_rc: i32,
        fsck_rc: i32,
        keep: Option<&str>,
        existing: &[&str],
        make_dir: bool,
        extra: &[(&str, &str)],
    ) -> (Run, TempDir) {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        let backups = dir.path().join("mnt").join("backups");
        std::fs::create_dir(&bin).unwrap();
        let calls = dir.path().join("calls");
        sh_stub(
            &bin,
            "tapectl",
            &format!(
                r#"{}
if [ "$1 $2" = "db backup" ]; then
  [ {backup_rc} = 0 ] || exit {backup_rc}
  printf 'SQLite format 3\000 stub' > "$3"; exit 0
fi
if [ "$1 $2" = "db fsck" ]; then exit {fsck_rc}; fi
exit 0"#,
                recording(&calls)
            ),
        );
        if make_dir {
            std::fs::create_dir_all(&backups).unwrap();
            for name in existing {
                std::fs::write(backups.join(name), b"SQLite format 3\0older").unwrap();
            }
        }
        let mut c = Command::new("bash");
        c.arg(format!("{WRAPPER_DIR}/tapectl-scheduled-backup.sh"))
            .current_dir(repo())
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("TAPECTL_BIN", bin.join("tapectl"))
            .env("TAPECTL_BACKUP_DIR", &backups)
            .env_remove("TAPECTL_BACKUP_KEEP")
            .env_remove("TAPECTL_BACKUP_INCLUDE_KEYS")
            .env_remove("TAPECTL_HEALTHCHECK_URL");
        if let Some(keep) = keep {
            c.env("TAPECTL_BACKUP_KEEP", keep);
        }
        for (k, v) in extra {
            c.env(k, v);
        }
        let out = c.output().expect("bash must be available");
        let mut left: Vec<String> = std::fs::read_dir(&backups)
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("tapectl-") && n.ends_with(".db"))
                    .collect()
            })
            .unwrap_or_default();
        left.sort();
        // The copy's own path is the run's; the calls are read without it.
        let calls = calls_with_the_config(&calls)
            .into_iter()
            .map(|c| c.replace(&format!("{}/", backups.display()), ""))
            .collect();
        (
            Run {
                code: out.status.code().unwrap_or(-1),
                output: format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
                left,
                calls,
            },
            dir,
        )
    }

    fn run(backup_rc: i32, keep: u32, existing: &[&str]) -> Run {
        run_with(backup_rc, 0, Some(&keep.to_string()), existing, true, &[]).0
    }

    fn run_fsck(fsck_rc: i32, keep: u32, existing: &[&str], make_dir: bool) -> (Run, TempDir) {
        run_with(0, fsck_rc, Some(&keep.to_string()), existing, make_dir, &[])
    }

    /// The name of the copy this run wrote, from its own report line.
    fn written(r: &Run) -> String {
        let line = r
            .output
            .lines()
            .find(|l| l.starts_with("backup: /"))
            .unwrap_or_else(|| panic!("no 'backup: <path>' line:\n{}", r.output));
        let path = line["backup: ".len()..].split(' ').next().unwrap();
        Path::new(path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    /// #470: with every existing copy named in the future (a clock that went
    /// backwards since they were written), the new copy sorts last. It must
    /// be kept, and count toward KEEP.
    #[test]
    fn a_backwards_clock_never_prunes_the_copy_just_written() {
        let future: Vec<String> = (1..=5)
            .map(|d| format!("tapectl-299901{d:02}T000000Z.db"))
            .collect();
        let refs: Vec<&str> = future.iter().map(String::as_str).collect();
        let r = run(0, 3, &refs);
        assert_eq!(r.code, 0, "{}", r.output);
        let new = written(&r);
        assert!(
            r.left.contains(&new),
            "the copy just written was pruned: {:?}\n{}",
            r.left,
            r.output
        );
        assert_eq!(r.left.len(), 3, "KEEP=3 counts the new copy: {:?}", r.left);
        assert!(
            r.output.contains("named later than this run's copy"),
            "the future-named copies are not reported:\n{}",
            r.output
        );
    }

    /// The ordinary case is unchanged: the newest KEEP survive, the new one
    /// first. Both tapectl calls carry the system config.
    #[test]
    fn retention_keeps_the_newest_including_the_new_copy() {
        let past = [
            "tapectl-20200101T000000Z.db",
            "tapectl-20200102T000000Z.db",
            "tapectl-20200103T000000Z.db",
        ];
        let r = run(0, 2, &past);
        assert_eq!(r.code, 0, "{}", r.output);
        let new = written(&r);
        assert_eq!(
            r.left,
            vec!["tapectl-20200103T000000Z.db".to_string(), new.clone()],
            "{}",
            r.output
        );
        assert!(!r.output.contains("named later"), "{}", r.output);
        assert_eq!(r.calls, [format!("db backup {new}"), "db fsck".to_string()]);
    }

    /// Review 15 #35 (B9-5): when the live catalog fails `db fsck`, the copy
    /// is written and the run fails, but nothing is pruned: the older copies
    /// may be the only ones from before the damage. Positive control: a busy
    /// fsck (75) prunes as ever.
    #[test]
    fn a_failed_fsck_prunes_nothing() {
        let past = [
            "tapectl-20200101T000000Z.db",
            "tapectl-20200102T000000Z.db",
            "tapectl-20200103T000000Z.db",
        ];
        let (r, _dir) = run_fsck(1, 2, &past, true);
        assert_eq!(r.code, 1, "{}", r.output);
        assert_eq!(r.left.len(), 4, "every older copy kept: {:?}", r.left);
        assert!(
            r.output
                .contains("retention: skipped — the live catalog failed db fsck (exit 1)"),
            "{}",
            r.output
        );
        let (busy, _dir) = run_fsck(75, 2, &past, true);
        assert_eq!(busy.code, 0, "{}", busy.output);
        assert_eq!(busy.left.len(), 2, "{:?}\n{}", busy.left, busy.output);
    }

    /// Review 15 #35 (B9-2): a backup directory that is not there is refused,
    /// as `db backup` refuses it, and nothing is made: an unmounted backup
    /// disk must not grow the directory on the filesystem below. tapectl is
    /// not even started.
    #[test]
    fn a_missing_backup_dir_is_refused_not_made() {
        let (r, dir) = run_fsck(0, 2, &[], false);
        assert_eq!(r.code, 1, "{}", r.output);
        assert!(
            r.output
                .contains("does not exist. Is its filesystem mounted?"),
            "{}",
            r.output
        );
        assert!(!dir.path().join("mnt").exists(), "nothing was made");
        assert_eq!(r.calls, Vec::<String>::new());
    }

    /// A busy catalog is 75, with no file left behind and nothing pruned.
    #[test]
    fn a_busy_catalog_exits_75_and_prunes_nothing() {
        let past = ["tapectl-20200101T000000Z.db", "tapectl-20200102T000000Z.db"];
        let r = run(75, 1, &past);
        assert_eq!(r.code, 75, "{}", r.output);
        assert_eq!(
            r.left.len(),
            2,
            "a busy run pruned or left a file: {:?}",
            r.left
        );
    }

    /// The keep count is the host's, from the environment the unit's
    /// `EnvironmentFile=` fills: a count of its own is used, one that is not
    /// a number of at least 1 is refused before anything is written (with 0
    /// the prune would delete the copy just made), and a host that names none
    /// keeps 14. The opt-in for a copy of the keys is passed to `db backup`
    /// and to nothing else.
    #[test]
    fn the_keep_count_is_the_hosts_and_a_bad_one_writes_nothing() {
        let past: Vec<String> = (1..=20)
            .map(|d| format!("tapectl-202001{d:02}T000000Z.db"))
            .collect();
        let refs: Vec<&str> = past.iter().map(String::as_str).collect();

        let (r, _dir) = run_with(0, 0, Some("5"), &refs, true, &[]);
        assert_eq!((r.code, r.left.len()), (0, 5), "{}", r.output);

        for bad in ["0", "abc", "-3", "1.5"] {
            let (r, _dir) = run_with(0, 0, Some(bad), &refs, true, &[]);
            assert_eq!(r.code, 1, "{bad}: {}", r.output);
            assert!(
                r.output.contains(&format!(
                    "TAPECTL_BACKUP_KEEP must be an integer >= 1, got '{bad}'"
                )),
                "{bad}: {}",
                r.output
            );
            assert_eq!(r.left.len(), 20, "{bad}: nothing written, nothing pruned");
            assert_eq!(r.calls, Vec::<String>::new(), "{bad}");
        }

        // No count from the host, or an empty line in its file: 14.
        for keep in [None, Some("")] {
            let (r, _dir) = run_with(0, 0, keep, &refs, true, &[]);
            assert_eq!((r.code, r.left.len()), (0, 14), "{keep:?}: {}", r.output);
        }

        let (r, _dir) = run_with(
            0,
            0,
            Some("14"),
            &[],
            true,
            &[("TAPECTL_BACKUP_INCLUDE_KEYS", "1")],
        );
        let new = written(&r);
        assert_eq!(
            r.calls,
            [
                format!("db backup {new} --include-keys"),
                "db fsck".to_string()
            ],
            "{}",
            r.output
        );
    }
}

// ------------------------------------------------------------------------
// 4. build-gnu-tar.sh
// ------------------------------------------------------------------------

/// The tar build (the plan's 4.3), from part 7 of
/// `contrib/hosts/home2-prep.sh`. The real script runs: its download is a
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
            c.arg(repo().join("tests/common/first_run_tty.py"))
                .arg(format!(r#"[["\\[y/N\\] $", ["{answer}"]]]"#))
                .args(["bash", "-c"])
                .arg(self.program(Source::Pinned, "main"));
            Some(self.finish(c))
        }

        fn install_call(&self) -> String {
            format!("sudo make -C {} install", self.tree().display())
        }
    }

    /// The source is the release part 7 of `home2-prep.sh` built from: the
    /// same version, sha256 and place (verified against the GNU keyring on
    /// 2026-11-17). While that script exists, the pin is read out of it too.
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
        let old = repo().join("contrib/hosts/home2-prep.sh");
        if old.exists() {
            let old = code(&std::fs::read_to_string(old).unwrap());
            for line in ["TAR_VER=1.35".to_string(), format!("TAR_SHA256={PIN}")] {
                assert!(old.contains(&line), "home2-prep.sh: {line}");
            }
            // The same build: the same switches reach configure.
            let switches = "--prefix=/usr/local --with-posix-acls --with-xattrs --with-selinux=no";
            assert!(old.iter().any(|l| l.contains(switches)), "home2-prep.sh");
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
