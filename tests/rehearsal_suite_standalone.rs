//! The rehearsal suite runs from a copy of its folder, with no checkout
//! (docs/design/v2.6-install-plan.md section 8, T4.1; the ledger's G26 a).
//!
//! The copy holds what the suite's own header lists and nothing else. It is run
//! from another folder with an environment of its own, so nothing names the
//! repository. No tape: `--list`, the dry run, and real runs that end at a
//! refusal before the tape lock and before any device is opened.

#[path = "common/stub.rs"]
mod stub;
#[path = "common/suite_files.rs"]
mod suite_files;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SUITE: &str = "lifecycle-suite.sh";

/// The tools a real run looks for before it looks at the drive.
const TOOLS: [&str; 7] = ["lsscsi", "mtx", "mt", "tar", "age", "sha256sum", "python3"];

fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} is not on PATH"))
}

struct Copy {
    dir: TempDir,
}

impl Copy {
    fn new() -> Copy {
        let c = Copy {
            dir: TempDir::new().unwrap(),
        };
        let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
        assert!(!c.dir.path().starts_with(env!("CARGO_MANIFEST_DIR")));
        for f in suite_files::stated() {
            let to = c.at("suite").join(&f);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(scripts.join(&f), to).unwrap();
        }
        for d in ["bin", "cwd", "home"] {
            std::fs::create_dir(c.at(d)).unwrap();
        }
        // The tools are stand-ins that note a call, and `dirname`, with which
        // the scripts find their folder, is real.
        for t in TOOLS.iter().chain(&["tapectl"]) {
            c.stand_in(t);
        }
        std::os::unix::fs::symlink(on_path("dirname"), c.at("bin/dirname")).unwrap();
        c
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn stand_in(&self, name: &str) {
        stub::executable(
            &self.at("bin").join(name),
            &format!(
                "#!/bin/sh\necho \"{name} $*\" >>'{}'\nexit 9\n",
                self.at("calls").display()
            ),
        );
    }

    /// `script` of the copy, with only the copy's `bin` on PATH.
    fn command(&self, script: &str, args: &[&str]) -> Command {
        let mut c = Command::new(on_path("bash"));
        c.arg(self.at("suite").join(script))
            .args(args)
            .current_dir(self.at("cwd"))
            .env_clear()
            .env("PATH", self.at("bin"))
            .env("HOME", self.at("home"))
            .env("TAPECTL_LIFECYCLE_OUT", self.at("out"))
            // A run that got as far as the lock would take this one.
            .env("TAPECTL_TAPE_LOCK", self.at("no-such-dir/tape.lock"))
            .env("TAPECTL_BIN", self.at("bin/tapectl"));
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(SUITE, args).output().unwrap()
    }

    fn assert_nothing_was_touched(&self) {
        for made in ["calls", "out"] {
            assert!(!self.at(made).exists(), "{made} was made");
        }
        let left = std::fs::read_dir(self.at("cwd")).unwrap().count();
        assert_eq!(left, 0, "files left in the working folder");
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Exit 0 alone proves little: the suite does not stop at a failed command,
/// so a file it could not find would show on stderr only.
fn assert_clean(o: &Output) {
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stderr(o), "");
    assert!(
        !stdout(o).contains(env!("CARGO_MANIFEST_DIR")),
        "the copy names the checkout"
    );
}

#[test]
fn list_and_the_first_year_dry_run_from_a_copy() {
    let c = Copy::new();
    let o = c.run(&["--list"]);
    assert_clean(&o);
    assert!(stdout(&o).starts_with("first-year "), "{o:?}");

    let o = c.run(&["--scenario", "first-year", "--dry-run"]);
    assert_clean(&o);
    // From its first step to its last.
    for step in ["fy.init", "fy.write", "fy-photos.escrow", "fy.summary"] {
        assert!(
            stdout(&o).contains(&format!("PLAN: check {step} --")),
            "{step}"
        );
    }
    c.assert_nothing_was_touched();
}

/// The control of the list: a copy without the lock's library is refused, not
/// run without a lock.
#[test]
fn a_copy_without_the_lock_library_is_refused() {
    let c = Copy::new();
    std::fs::remove_file(c.at("suite/lib/tape-lock.sh")).unwrap();
    let o = c.run(&["--scenario", "first-year", "--dry-run"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        stderr(&o).contains("lib/tape-lock.sh is not beside this script"),
        "{o:?}"
    );
    assert!(!stdout(&o).contains("PLAN:"), "{o:?}");
}

/// G26 (a): a packaged host has no compiler and no shellcheck. A real run with
/// `TAPECTL_BIN` gets past its tools to the drive that is not there.
#[test]
fn with_a_program_named_neither_cargo_nor_shellcheck_is_asked_for() {
    let c = Copy::new();
    let drive = c.at("no-such-drive");
    let args = [
        "--scenario",
        "first-year",
        "--device",
        drive.to_str().unwrap(),
    ];
    let refusal = |o: Output| {
        assert_eq!(o.status.code(), Some(2), "{o:?}");
        assert_eq!(stdout(&o), "");
        stderr(&o)
    };
    assert_eq!(
        refusal(c.run(&args)),
        format!(
            "LIFECYCLE PRECONDITION FAILED: {} missing\n",
            drive.display()
        )
    );

    // Without a program it would build one, and asks for both as before.
    let mut building = c.command(SUITE, &args);
    building.env_remove("TAPECTL_BIN");
    let said = refusal(building.output().unwrap());
    assert!(said.contains("required binary missing: cargo"), "{said}");
    c.stand_in("cargo");
    let said = refusal(building.output().unwrap());
    assert!(
        said.contains("required binary missing: shellcheck"),
        "{said}"
    );

    // And each tool it does need is still asked for.
    for t in TOOLS {
        std::fs::remove_file(c.at("bin").join(t)).unwrap();
        let said = refusal(c.run(&args));
        assert!(
            said.contains(&format!("required binary missing: {t}\n")),
            "{said}"
        );
        c.stand_in(t);
    }
    c.assert_nothing_was_touched();
}

/// The dry run does not reach the device script, so the copy's own is run: it
/// starts, and ends at its own refusal.
#[test]
fn the_device_script_starts_from_the_copy() {
    let c = Copy::new();
    let drive = c.at("no-such-drive");
    let o = c
        .command("mhvtl-device.sh", &["--tape", drive.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert_eq!(
        stderr(&o),
        format!("mhvtl-device.sh: {} does not exist\n", drive.display())
    );
    c.assert_nothing_was_touched();
}
