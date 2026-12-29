//! The nightly catalog backup's wrapper, the packaged
//! `tapectl-scheduled-backup.sh` (issue #470; review 15 #35): what it writes,
//! what it prunes and when it prunes nothing. Run for real over a stub
//! `tapectl`; every call it makes must carry the system config.
//!
//! The unit files are `tests/packaging_units.rs`'s, and a host's own backup
//! folder is `tapectl setup --system`'s (`src/setup/system/`).
//!
//! Ungated: no device, no catalog.

#[path = "common/scheduled.rs"]
mod scheduled;

use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use scheduled::{calls_with_the_config, recording, repo, sh_stub, WRAPPER_DIR};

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
    // The last argument is the URL; record what follows the base.
    sh_stub(
        &bin,
        "curl",
        &format!(
            "for a; do url=$a; done\necho \"${{url#http://hc.invalid/x}}\" >> '{}'",
            dir.path().join("pings").display()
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

/// The ping is optional: with a URL set, each way the run can end has its own
/// (a busy catalog has none, so it is no failure), and with none set nothing is
/// pinged.
#[test]
fn a_set_url_is_pinged_with_how_the_run_ended_and_no_url_pings_nothing() {
    let pings = |backup_rc, fsck_rc, extra: &[(&str, &str)]| -> Vec<String> {
        let (_, dir) = run_with(backup_rc, fsck_rc, None, &[], true, extra);
        std::fs::read_to_string(dir.path().join("pings"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let url = [("TAPECTL_HEALTHCHECK_URL", "http://hc.invalid/x")];
    assert_eq!(pings(0, 0, &url), ["/start", ""], "a copy written");
    assert_eq!(pings(2, 0, &url), ["/start", "/fail"], "no copy");
    assert_eq!(pings(0, 2, &url), ["/start", "/fail"], "a failed fsck");
    assert_eq!(pings(75, 0, &url), ["/start"], "a busy catalog");
    assert!(pings(0, 0, &[]).is_empty(), "no URL");
}
