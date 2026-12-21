//! `contrib/systemd/tapectl-scheduled-backup.sh` and the units the installer
//! renders (issue #470). Runs the real wrapper with `TAPECTL_BIN` pointing at
//! a stub, and the real installer in `--render-dir` mode, which installs
//! nothing. Ungated: no device, no catalog, no root.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

fn stub(dir: &Path, name: &str, body: &str) {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A `tapectl` whose `db backup X` writes a SQLite header to X and
/// exits `backup_rc` (no file at all when it is not 0), and whose `db fsck`
/// exits 0.
fn tapectl_stub(bin: &Path, backup_rc: i32) {
    stub(
        bin,
        "tapectl",
        &format!(
            r#"if [ "$1 $2" = "db backup" ]; then
  [ {backup_rc} = 0 ] || exit {backup_rc}
  printf 'SQLite format 3\000 stub' > "$3"; exit 0
fi
exit 0"#
        ),
    );
}

struct Run {
    code: i32,
    output: String,
    /// The `tapectl-*.db` files left in the backup directory, sorted.
    left: Vec<String>,
}

fn run(backup_rc: i32, keep: u32, existing: &[&str]) -> Run {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    let backups = dir.path().join("backups");
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir(&backups).unwrap();
    tapectl_stub(&bin, backup_rc);
    for name in existing {
        std::fs::write(backups.join(name), b"SQLite format 3\0older").unwrap();
    }
    let out = Command::new("bash")
        .arg("contrib/systemd/tapectl-scheduled-backup.sh")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("TAPECTL_BIN", bin.join("tapectl"))
        .env("TAPECTL_BACKUP_DIR", &backups)
        .env("TAPECTL_BACKUP_KEEP", keep.to_string())
        .env_remove("TAPECTL_HEALTHCHECK_URL")
        .output()
        .expect("bash must be available");
    let mut left: Vec<String> = std::fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tapectl-") && n.ends_with(".db"))
        .collect();
    left.sort();
    Run {
        code: out.status.code().unwrap_or(-1),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        left,
    }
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
/// backwards since they were written), the new copy sorts last. It must be
/// kept, and count toward KEEP.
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

/// The ordinary case is unchanged: the newest KEEP survive, the new one first.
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
        vec!["tapectl-20200103T000000Z.db".to_string(), new],
        "{}",
        r.output
    );
    assert!(!r.output.contains("named later"), "{}", r.output);
}

/// The wrapper run with a `tapectl` whose `db backup` writes a copy and whose
/// `db fsck` exits `fsck_rc`, into `TAPECTL_BACKUP_DIR` = `backups` under a
/// fresh directory, made with `existing` in it only when `make_dir`.
fn run_fsck(fsck_rc: i32, keep: u32, existing: &[&str], make_dir: bool) -> (Run, TempDir) {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    let backups = dir.path().join("mnt").join("backups");
    std::fs::create_dir(&bin).unwrap();
    stub(
        &bin,
        "tapectl",
        &format!(
            r#"if [ "$1 $2" = "db backup" ]; then
  printf 'SQLite format 3\000 stub' > "$3"; exit 0
fi
if [ "$1 $2" = "db fsck" ]; then exit {fsck_rc}; fi
exit 0"#
        ),
    );
    if make_dir {
        std::fs::create_dir_all(&backups).unwrap();
        for name in existing {
            std::fs::write(backups.join(name), b"SQLite format 3\0older").unwrap();
        }
    }
    let out = Command::new("bash")
        .arg("contrib/systemd/tapectl-scheduled-backup.sh")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("TAPECTL_BIN", bin.join("tapectl"))
        .env("TAPECTL_BACKUP_DIR", &backups)
        .env("TAPECTL_BACKUP_KEEP", keep.to_string())
        .env_remove("TAPECTL_HEALTHCHECK_URL")
        .output()
        .expect("bash must be available");
    let mut left: Vec<String> = std::fs::read_dir(&backups)
        .map(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("tapectl-") && n.ends_with(".db"))
                .collect()
        })
        .unwrap_or_default();
    left.sort();
    (
        Run {
            code: out.status.code().unwrap_or(-1),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            left,
        },
        dir,
    )
}

/// Review 15 #35 (B9-5): when the live catalog fails `db fsck`, the copy is
/// written and the run fails, but nothing is pruned: the older copies may
/// be the only ones from before the damage. Positive control: a busy fsck
/// (75) prunes as ever.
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
/// as `db backup` refuses it, and nothing is made: an unmounted backup disk
/// must not grow the directory on the filesystem below.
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

fn render(backup_dir: &str) -> (i32, String, TempDir) {
    let dir = TempDir::new().unwrap();
    let out = Command::new("bash")
        .arg("scripts/install-systemd.sh")
        .args(["--render-dir"])
        .arg(dir.path().join("r"))
        .args(["--user", "tapectl-render-test-nobody", "--home"])
        .arg(dir.path().join("svc"))
        .args([
            "--backup-dir",
            backup_dir,
            "--tapectl",
            "/usr/local/bin/tapectl",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("bash must be available");
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        dir,
    )
}

fn unit_lines(dir: &Path, unit: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join("r").join(unit))
        .unwrap_or_else(|e| panic!("{unit} not rendered: {e}"))
        .lines()
        .map(str::to_string)
        .collect()
}

/// The rendered units: exit 75 is success for the backup and the audit, and
/// the backup unit may write its directory under ProtectSystem=strict.
#[test]
fn the_rendered_units_take_75_as_success_and_let_the_backup_write() {
    let (code, out, dir) = render("/srv/backups-render-test");
    assert_eq!(code, 0, "{out}");
    let backup = unit_lines(dir.path(), "tapectl-backup.service");
    assert!(
        backup.iter().any(|l| l == "SuccessExitStatus=75"),
        "{backup:?}"
    );
    let rw = backup
        .iter()
        .find(|l| l.starts_with("ReadWritePaths="))
        .expect("the backup unit has ReadWritePaths");
    assert!(
        rw.split(['=', ' '])
            .any(|p| p == "/srv/backups-render-test"),
        "the backup directory is not writable under ProtectSystem=strict: {rw}"
    );
    let audit = unit_lines(dir.path(), "tapectl-audit.service");
    assert!(
        audit.iter().any(|l| l == "SuccessExitStatus=1 75"),
        "{audit:?}"
    );
}

/// A path the sed rendering cannot carry is refused by name, not rendered
/// into a broken unit.
#[test]
fn a_backup_dir_with_an_ampersand_is_refused() {
    let (code, out, dir) = render("/srv/a&b");
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("contains | & or"), "{out}");
    assert!(!dir.path().join("r").join("tapectl-backup.service").exists());
}

/// A `'` in `--tapectl-home` would end the single quotes the wrapper bakes it
/// into (`TAPECTL_HOME_DIR='...'`), so every tapectl-op run would be a syntax
/// error while the install said it succeeded: refused by name, before anything
/// is rendered (review10 T6, ADR-0012 item 360 Q98).
#[test]
fn a_tapectl_home_with_a_single_quote_is_refused() {
    let dir = TempDir::new().unwrap();
    let out = Command::new("bash")
        .arg("scripts/install-systemd.sh")
        .arg("--render-dir")
        .arg(dir.path().join("r"))
        .args(["--user", "tapectl-render-test-nobody", "--home"])
        .arg(dir.path().join("svc"))
        .args(["--tapectl-home", "/srv/it's-home"])
        .args(["--backup-dir", "/srv/backups-render-test"])
        .args(["--tapectl", "/usr/local/bin/tapectl"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("bash must be available");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("/srv/it's-home"), "names the path: {text}");
    assert!(
        !dir.path().join("r").join("tapectl-op").exists(),
        "nothing rendered: {text}"
    );
    assert!(!dir.path().join("r").join("tapectl-backup.service").exists());
}

/// The installer's `--render-dir` run with one path option set to `value`
/// (the others clean): the exit code, the text, and the render directory.
fn render_with(option: &str, value: &str) -> (Option<i32>, String, TempDir) {
    let dir = TempDir::new().unwrap();
    let svc = dir.path().join("svc");
    let mut cmd = Command::new("bash");
    cmd.arg("scripts/install-systemd.sh")
        .arg("--render-dir")
        .arg(dir.path().join("r"))
        .args(["--user", "tapectl-render-test-nobody"]);
    let mut home = svc.to_string_lossy().into_owned();
    let mut thome = format!("{home}/.tapectl-h");
    let mut backup = "/srv/backups-render-test".to_string();
    let mut bin = "/usr/local/bin/tapectl".to_string();
    match option {
        "--home" => {
            home = value.replace("{d}", &home);
            thome = "/srv/clean-home".into();
        }
        "--tapectl-home" => thome = value.to_string(),
        "--backup-dir" => backup = value.replace("{t}", &thome),
        "--tapectl" => bin = value.to_string(),
        _ => unreachable!(),
    }
    let out = cmd
        .args(["--home", &home, "--tapectl-home", &thome])
        .args(["--backup-dir", &backup, "--tapectl", &bin])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("bash must be available");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code(), text, dir)
}

/// systemd reads quotes and `%` specifiers in `Environment=` and
/// `ReadWritePaths=`: a path carrying one loses the line or changes silently,
/// while the install says it succeeded. Refused by name before anything is
/// rendered (review12 A1, ADR-0012 item 361).
#[test]
fn a_path_systemd_would_reread_is_refused_by_name() {
    let cases = [
        ("--backup-dir", "/srv/o'neill-backups", "'"),
        ("--backup-dir", "/srv/\"q\"-backups", "\""),
        ("--backup-dir", "/srv/%h/backups", "%"),
        ("--tapectl-home", "/srv/\"q\"-home", "\""),
        ("--tapectl-home", "/srv/%h-home", "%"),
        ("--home", "{d}/o'neill", "'"),
        ("--home", "{d}/\"q\"", "\""),
        ("--home", "{d}/%h", "%"),
        ("--tapectl", "/usr/local/%h/tapectl", "%"),
        ("--tapectl-home", "/srv/it's-home", "'"),
    ];
    for (opt, val, ch) in cases {
        let (code, text, dir) = render_with(opt, val);
        assert_ne!(code, Some(0), "{opt} {val}: {text}");
        assert!(text.contains(ch), "{opt} {val} names the character: {text}");
        // Every message quotes the path, so the reason is what tells them apart:
        // one systemd cause gets one explanation, whichever option carried it.
        assert!(
            text.contains("systemd reads"),
            "{opt} {val} gives the systemd reason: {text}"
        );
        assert!(
            !dir.path().join("r").join("tapectl-backup.service").exists(),
            "{opt} {val}: nothing rendered: {text}"
        );
    }
}

/// Review14 F1: a relative `--backup-dir` cannot work. systemd ignores a
/// relative `ReadWritePaths=` entry, and the backup unit runs from `/` on a
/// read-only root, so every nightly run would fail while the install said
/// it succeeded. It is refused by its reason, before anything is rendered,
/// and so is a backup directory inside the tapectl home.
#[test]
fn a_relative_or_inside_the_home_backup_dir_is_refused() {
    for val in ["backups", "srv/local_backup/tapectl", "./backups"] {
        let (code, text, dir) = render_with("--backup-dir", val);
        assert_ne!(code, Some(0), "{val}: {text}");
        assert!(
            text.contains("must be an absolute path"),
            "{val} gives the reason: {text}"
        );
        assert!(
            !dir.path().join("r").join("tapectl-backup.service").exists(),
            "{val}: nothing rendered: {text}"
        );
    }
    let (code, text, dir) = render_with("--backup-dir", "{t}/backups");
    assert_ne!(code, Some(0), "{text}");
    assert!(
        text.contains("is inside the tapectl home"),
        "gives the reason: {text}"
    );
    assert!(!dir.path().join("r").join("tapectl-backup.service").exists());
}

/// Review14 F2: the tape-priority knobs are checked in the shapes nice(1),
/// ionice(1) and systemd all accept, by the definition first-run.sh shares
/// (`scripts/lib/install-values.sh`), so the two scripts refuse the same set.
#[test]
fn the_tape_priority_shapes_are_refused_by_reason() {
    let run = |nice: &str, ionice: &str| {
        let dir = TempDir::new().unwrap();
        let out = Command::new("bash")
            .arg("scripts/install-systemd.sh")
            .arg("--render-dir")
            .arg(dir.path().join("r"))
            .args(["--user", "tapectl-render-test-nobody", "--home"])
            .arg(dir.path().join("svc"))
            .args(["--backup-dir", "/srv/backups-render-test"])
            .args(["--tapectl", "/usr/local/bin/tapectl"])
            .args(["--tape-nice", nice, "--tape-ionice", ionice])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("bash must be available");
        (
            out.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let cases = [
        ("-21", "-c2 -n0", "must be an integer from -20 to 19"),
        ("-10", "-c2", "needs -n LEVEL"),
        ("-10", "-c3 -n7", "takes no -n level"),
        ("-10", "-c0", "needs -c 1 (realtime)"),
        ("-10", "-n4", "needs -c 1 (realtime)"),
        ("-10", "-c2 -n9", "-n must be 0-7"),
        ("-10", "-x", "takes only -c CLASS and -n LEVEL"),
    ];
    for (nice, ionice, why) in cases {
        let (code, text) = run(nice, ionice);
        assert_ne!(code, Some(0), "{nice} {ionice}: {text}");
        assert!(text.contains(why), "{nice} {ionice}: {why}: {text}");
    }
    for (nice, ionice) in [("-10", "-c2 -n0"), ("-10", "-c3"), ("", "-c9"), ("0", "")] {
        let (code, text) = run(nice, ionice);
        assert_eq!(code, Some(0), "{nice:?} {ionice:?} renders: {text}");
    }
}

/// Positive control for the refusals above: clean paths still render.
#[test]
fn clean_paths_still_render() {
    let (code, text, dir) = render_with("--backup-dir", "/srv/backups-render-test");
    assert_eq!(code, Some(0), "{text}");
    assert!(dir.path().join("r").join("tapectl-backup.service").exists());
}

/// The installer run for real or dry (`--dry-run` in `args`) against a
/// scratch "installed" unit directory (`TAPECTL_UNIT_DIR`) whose
/// `tapectl-backup.service` names `installed` (none when `None`), with stubs
/// first on `PATH`: `sudo` records that it was called and fails, so no run can
/// change the host; `systemctl` does nothing; `findmnt` and `lsblk` say the
/// home's filesystem is on disk `sda` and one under `/proc` is on
/// `backup_disk`. Issue #502.
fn install(args: &[&str], installed: Option<&str>, backup_disk: &str) -> (i32, String, TempDir) {
    let unit = installed.map(|d| format!("[Service]\nEnvironment=TAPECTL_BACKUP_DIR={d}\n"));
    install_over(args, unit.as_deref(), backup_disk)
}

/// [`install`] over an installed `tapectl-backup.service` whose whole text is
/// `unit` (none when `None`).
fn install_over(args: &[&str], unit: Option<&str>, backup_disk: &str) -> (i32, String, TempDir) {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    let units = dir.path().join("units");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&units).unwrap();
    let log = dir.path().join("calls");
    let log = log.display();
    stub(&bin, "sudo", &format!("echo \"sudo $*\" >> {log}; exit 97"));
    stub(&bin, "systemctl", "exit 0");
    stub(
        &bin,
        "findmnt",
        &format!(
            r#"echo "findmnt $*" >> {log}
for a; do p="$a"; done
case "$p" in /proc*) echo /dev/mapper/vg-backup ;; *) echo /dev/mapper/vg-home ;; esac"#
        ),
    );
    stub(
        &bin,
        "lsblk",
        &format!(
            r#"echo "lsblk $*" >> {log}
for a; do s="$a"; done
case "$s" in
  */vg-backup) printf 'vg-backup lvm\nback_crypt crypt\n{backup_disk}1 part\n{backup_disk} disk\n' ;;
  *) printf 'vg-home lvm\nsda5_crypt crypt\nsda5 part\nsda disk\n' ;;
esac"#
        ),
    );
    if let Some(unit) = unit {
        std::fs::write(units.join("tapectl-backup.service"), unit).unwrap();
    }
    let me = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("bash")
        .arg("scripts/install-systemd.sh")
        .args(["--user", me.trim(), "--home"])
        .arg(dir.path().join("svc"))
        .args(["--tapectl", "/usr/local/bin/tapectl"])
        .args(args)
        .env("PATH", path)
        .env("TAPECTL_UNIT_DIR", &units)
        .env("TAPECTL_HOME_POINTER", dir.path().join("home-pointer"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("bash must be available");
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        dir,
    )
}

fn calls(dir: &TempDir) -> String {
    std::fs::read_to_string(dir.path().join("calls")).unwrap_or_default()
}

/// Issue #502: a re-run with no `--backup-dir` over an installed backup unit
/// that names another directory refuses, naming both, before it changes
/// anything. 2026-10-20's run moved home2's daily copies to the catalog's own
/// disk that way, without a word.
#[test]
fn a_rerun_without_backup_dir_refuses_to_move_the_installed_one() {
    // As root the script runs its commands without sudo, so the stub could
    // not stop a run that failed to refuse. Never risk the host for it.
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    if uid.trim() == "0" {
        eprintln!("skipped: running as root");
        return;
    }
    let (code, out, dir) = install(&[], Some("/srv/old-backups"), "sdb");
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("backs the catalog up to /srv/old-backups")
            && out.contains("would move it to the default /var/backups/tapectl")
            && out.contains("Pass --backup-dir /srv/old-backups to keep it"),
        "{out}"
    );
    assert!(!calls(&dir).contains("sudo"), "{}", calls(&dir));

    // The dry run shows the same refusal and goes on with the plan.
    let (code, out, _dir) = install(&["--dry-run"], Some("/srv/old-backups"), "sdb");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("the real run refuses: the installed"), "{out}");
}

/// Review 15 #35 (B9-2): a backup directory whose parent is missing (a
/// second disk not mounted) is refused, before any root command, and only
/// its last part is ever made: `install -d` would make every parent on the
/// filesystem below. Positive control: under a parent that exists, the
/// directory is made.
#[test]
fn a_backup_dir_under_a_missing_parent_is_refused() {
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    if uid.trim() == "0" {
        eprintln!("skipped: running as root");
        return;
    }
    let disk = TempDir::new().unwrap();
    let unmounted = disk.path().join("unmounted").join("tapectl");
    let unmounted = unmounted.to_str().unwrap();
    let (code, out, dir) = install(&["--backup-dir", unmounted], None, "sdb");
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains(&format!(
            "{} does not exist. Is its filesystem mounted?",
            disk.path().join("unmounted").display()
        )),
        "{out}"
    );
    assert!(!calls(&dir).contains("sudo"), "{}", calls(&dir));
    assert!(!disk.path().join("unmounted").exists(), "nothing was made");

    let (code, out, _dir) = install(&["--dry-run", "--backup-dir", unmounted], None, "sdb");
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("the real run refuses: the backup directory"),
        "{out}"
    );
    assert!(
        !out.lines()
            .any(|l| l.contains("install -d") && l.contains(unmounted)),
        "{out}"
    );

    std::fs::create_dir(disk.path().join("mounted")).unwrap();
    let present = disk.path().join("mounted").join("tapectl");
    let (code, out, _dir) = install(
        &["--dry-run", "--backup-dir", present.to_str().unwrap()],
        None,
        "sdb",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.lines()
            .any(|l| l.contains("would: sudo install -d -m 0700")
                && l.contains(present.to_str().unwrap())),
        "{out}"
    );
    assert!(!out.contains("refuses"), "{out}");
}

/// Review 15 #35 (B9-3): an existing backup directory that is not already
/// the service user's at 0700 (the top of a shared disk) is refused, never
/// chowned and chmodded in silence; the dry run says the real run refuses.
/// Positive control: the service user's own at 0700 is taken as it is.
#[test]
fn an_existing_backup_dir_not_the_service_users_0700_is_refused() {
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    if uid.trim() == "0" {
        eprintln!("skipped: running as root");
        return;
    }
    let disk = TempDir::new().unwrap();
    let shared = disk.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    let shared_s = shared.to_str().unwrap();
    let (code, out, dir) = install(&["--backup-dir", shared_s], None, "sdb");
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("exists, owned by"), "{out}");
    assert!(out.contains("with mode 755"), "{out}");
    assert!(!calls(&dir).contains("sudo"), "{}", calls(&dir));
    let (code, out, _dir) = install(&["--dry-run", "--backup-dir", shared_s], None, "sdb");
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("the real run refuses: the backup directory"),
        "{out}"
    );
    assert!(!out.contains("would: sudo chown"), "{out}");

    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (code, out, _dir) = install(&["--dry-run", "--backup-dir", shared_s], None, "sdb");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("exists ("), "{out}");
    assert!(!out.contains("refuses"), "{out}");
}

/// With `--backup-dir` named, a move is the operator's decision: it goes
/// ahead and says so, and says the old copies are no longer pruned. The same
/// directory as the installed one, or no installed unit, says nothing.
#[test]
fn a_named_backup_dir_moves_the_installed_one_and_says_so() {
    let (code, out, _dir) = install(
        &["--dry-run", "--backup-dir", "/srv/new-backups"],
        Some("/srv/old-backups"),
        "sdb",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("moving the daily catalog backup from /srv/old-backups to /srv/new-backups"),
        "{out}"
    );
    assert!(out.contains("are no longer pruned"), "{out}");
    for installed in [Some("/srv/new-backups"), None] {
        let (code, out, _dir) = install(
            &["--dry-run", "--backup-dir", "/srv/new-backups"],
            installed,
            "sdb",
        );
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("moving the daily"), "{installed:?}: {out}");
        assert!(!out.contains("refuses"), "{installed:?}: {out}");
    }
}

/// Issue #502: two filesystems on one disk are one failure domain. The
/// backup directory under `/proc` is a different filesystem from the home
/// under the temp dir, so only the disk check can see it; the stubs put both
/// on `sda`, then the backup on `sdb`.
#[test]
fn the_same_disk_under_two_filesystems_is_warned() {
    let (code, out, dir) = install(
        &["--dry-run", "--backup-dir", "/proc/tapectl-502-backups"],
        None,
        "sda",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("are different filesystems on the same disk (sda)"),
        "{out}"
    );
    assert!(!out.contains("on the same filesystem as"), "{out}");
    assert_eq!(calls(&dir).matches("lsblk ").count(), 2, "{}", calls(&dir));

    let (code, out, dir) = install(
        &["--dry-run", "--backup-dir", "/proc/tapectl-502-backups"],
        None,
        "sdb",
    );
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("WARNING"), "{out}");
    // The negative's positive control: both paths were resolved to disks.
    assert_eq!(calls(&dir).matches("lsblk ").count(), 2, "{}", calls(&dir));
}

/// ADR-0012 item 191: a re-run that replaces an installed unit names each
/// `Environment=` line of it that the render drops (a setting added by hand),
/// and says to move it to a drop-in. The positive control is the same run over
/// a unit without such a line: it re-renders that unit too (the `install`
/// line), and names nothing. A line whose variable the render sets to another
/// value (the backup directory, moved by `--backup-dir`) is this script's
/// option changing, not a setting dropped.
#[test]
fn a_reinstall_names_the_environment_lines_it_drops() {
    let hand = "Environment=TAPECTL_HEALTHCHECK_URL=https://hc-ping.com/506-test";
    let unit = format!(
        "[Service]\nEnvironment=HOME=/elsewhere\nEnvironment=TAPECTL_BACKUP_DIR=/srv/old-backups\n{hand}\n"
    );
    let rerender = "install -D -m 0644";
    let (code, out, _dir) = install_over(
        &["--dry-run", "--backup-dir", "/srv/old-backups"],
        Some(&unit),
        "sdb",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(&format!("sets {hand}, which this install drops: move it to a drop-in (sudo systemctl edit tapectl-backup.service), which a reinstall leaves alone")),
        "{out}"
    );
    assert_eq!(out.matches("which this install drops").count(), 1, "{out}");
    assert!(out.contains(rerender), "{out}");

    // Moved by --backup-dir: the old directory's line is not a dropped setting.
    let (code, out, _dir) = install_over(
        &["--dry-run", "--backup-dir", "/srv/new-backups"],
        Some(&unit),
        "sdb",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        !out.contains("TAPECTL_BACKUP_DIR=/srv/old-backups, which"),
        "{out}"
    );
    assert_eq!(out.matches("which this install drops").count(), 1, "{out}");

    let plain =
        "[Service]\nEnvironment=HOME=/elsewhere\nEnvironment=TAPECTL_BACKUP_DIR=/srv/old-backups\n";
    let (code, out, _dir) = install_over(
        &["--dry-run", "--backup-dir", "/srv/old-backups"],
        Some(plain),
        "sdb",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.lines()
            .any(|l| l.contains(rerender) && l.ends_with("tapectl-backup.service")),
        "the unit is re-rendered: {out}"
    );
    assert!(!out.contains("which this install drops"), "{out}");
}

/// ADR-0012 item 197: with `--tapectl-home`, a `~/.tapectl` left in the
/// account's home would be what a plain `sudo -u USER -H tapectl` opens
/// (tapectl ranks it above the pointer), so the install refuses before it
/// changes anything, and a dry run says the real run would. With it moved
/// aside, the dry run says nothing of it and names the home as the pointer's.
#[test]
fn a_dot_tapectl_beside_the_tapectl_home_is_refused() {
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    if uid.trim() == "0" {
        eprintln!("skipped: running as root");
        return;
    }
    let svc = TempDir::new().unwrap();
    std::fs::create_dir_all(svc.path().join(".tapectl")).unwrap();
    let svc_s = svc.path().to_str().unwrap();
    let home = svc.path().join("home");
    let home_s = home.to_str().unwrap();
    let args = ["--home", svc_s, "--tapectl-home", home_s];

    let (code, out, dir) = install(&args, None, "sdb");
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains(&format!(
            "{svc_s}/.tapectl exists, and the tapectl home is {home_s} (--tapectl-home)"
        )),
        "{out}"
    );
    assert!(!calls(&dir).contains("sudo"), "{}", calls(&dir));

    let dry: Vec<&str> = args.iter().copied().chain(["--dry-run"]).collect();
    let (code, out, _dir) = install(&dry, None, "sdb");
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("the real run refuses: ") && out.contains("/.tapectl exists"),
        "{out}"
    );

    std::fs::rename(svc.path().join(".tapectl"), svc.path().join(".tapectl-old")).unwrap();
    let (code, out, _dir) = install(&dry, None, "sdb");
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains(".tapectl exists"), "{out}");
    assert!(
        out.contains("home pointer: ") && out.contains(&format!("-> {home_s}")),
        "{out}"
    );
}
