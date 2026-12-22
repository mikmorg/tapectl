//! `scripts/first-run.sh` and the host it runs on (#506, ADR-0012 items 187
//! and 190): the profile a host was installed with is recorded, and a later
//! run that names none refuses; a profile may set only the documented
//! variables; the step numbers are checked; and step 12 stops an active
//! `tapectl-drive-poll.timer` for the rehearsal and starts it again however
//! the step ends.
//!
//! Every run is `--no-service-user` with `HOME` and `XDG_STATE_HOME` in a
//! temp dir, so no account, no sudo and no record of the developer's own is
//! involved. Most runs stop with `--to 0`, before step 1. The step-12 runs put
//! stubs for `sudo`, `systemctl`, `age` and `sg_read_attr` first on `PATH`: the
//! `sudo` stub only records what it was asked, so nothing reaches the host,
//! and no run gets as far as the rehearsal itself (`/dev/null` is the drive).
//! Step 12 also refuses a test cartridge its catalog knows (ADR-0012 item
//! 192): those runs are given a home with cartridges registered in it.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/first-run.sh")
}

struct Rig {
    tmp: TempDir,
}

impl Rig {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        for d in ["h", "state", "work", "bin"] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        Rig { tmp }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }
    fn record(&self) -> PathBuf {
        self.p("state/tapectl/profile")
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.p("state/tapectl/first-run.log")).unwrap_or_default()
    }
    fn profile(&self, name: &str, body: &str) -> PathBuf {
        let path = self.p(name);
        std::fs::write(&path, body).unwrap();
        path
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new("bash");
        c.arg(script())
            .args(["--no-service-user", "--work-dir"])
            .arg(self.p("work"))
            .args(args)
            .env("HOME", self.p("h"))
            .env("USER", "fr-tester")
            .env("XDG_STATE_HOME", self.p("state"))
            .env("TAPECTL_HOME_POINTER", self.p("home-pointer"))
            .env_remove("TAPECTL_HOME")
            .env_remove("TAPECTL_LOCAL_PROFILE")
            .env_remove("XDG_CACHE_HOME")
            .stdin(std::process::Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("spawn first-run.sh")
    }
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn ok(o: &Output) -> String {
    let (out, err) = text(o);
    assert!(
        o.status.success(),
        "first-run.sh failed ({:?})\nstdout:\n{out}\nstderr:\n{err}",
        o.status
    );
    out
}

/// Item 187. The positive control comes first: with nothing recorded, a run
/// with no `--profile` goes ahead, so the refusal after it is the record's.
#[test]
fn a_recorded_profile_is_required_by_name_until_none_is_said() {
    let rig = Rig::new();
    ok(&rig.run(&["--to", "0"]));
    assert!(!rig.record().exists(), "a run with no profile records none");

    let first = rig.profile("first.profile", "OPERATOR=opr\n");
    let first_abs = first.canonicalize().unwrap();
    let first_s = first_abs.display().to_string();
    let out = ok(&rig.run(&["--profile", first.to_str().unwrap(), "--to", "0"]));
    assert!(out.contains(&format!("profile: {first_s}")), "{out}");
    assert_eq!(
        std::fs::read_to_string(rig.record()).unwrap(),
        format!("{first_s}\n"),
        "the record holds the profile's absolute path"
    );

    // No --profile while one is recorded: refused before step 0, naming it.
    let o = rig.run(&["--to", "0"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(
        err.contains(&format!(
            "this host was installed with the profile {first_s}"
        )) && err.contains(&format!("Re-run with --profile {first_s}"))
            && err.contains("or with --profile none to run without it"),
        "{err}"
    );
    assert!(!out.contains("tapectl first run"), "nothing ran: {out}");

    // --help still works with a record present.
    let out = ok(&rig.run(&["--help"]));
    assert!(
        out.contains("--profile none") && out.contains("--mint-escrow"),
        "{out}"
    );

    // --profile none: no profile, a note, and the record left as it is.
    let out = ok(&rig.run(&["--profile", "none", "--to", "0"]));
    assert!(
        out.contains(&format!(
            "the host's recorded profile {first_s} is not used (it stays recorded)"
        )),
        "{out}"
    );
    assert!(out.contains("profile: none"), "{out}");
    assert_eq!(
        std::fs::read_to_string(rig.record()).unwrap(),
        format!("{first_s}\n")
    );

    // Another profile replaces the record, and says so.
    let second = rig.profile("second.profile", "OPERATOR=opr2\n");
    let second_s = second.canonicalize().unwrap().display().to_string();
    let out = ok(&rig.run(&["--profile", second.to_str().unwrap(), "--to", "0"]));
    assert!(
        out.contains(&format!(
            "this host's recorded profile was {first_s}; it is now {second_s}"
        )),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(rig.record()).unwrap(),
        format!("{second_s}\n")
    );

    // One log line per run, --help aside: the arguments, the profile, the commit.
    let log = rig.log();
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(" first-run.sh "))
        .collect();
    assert_eq!(lines.len(), 5, "{log}");
    for (line, profile) in lines.iter().zip([
        "unset",
        first_s.as_str(),
        "unset",
        "none",
        second_s.as_str(),
    ]) {
        assert!(line.contains(&format!(" profile={profile} git=")), "{line}");
        assert!(line.contains(" --to 0 "), "{line}");
    }
    assert!(lines[1].contains(&format!("--profile {}", first.display())));
}

/// A profile that sets a name outside the documented set is refused by name,
/// before anything runs or is recorded. `MINT_ESCROW` is consent (item 188),
/// so a profile cannot give it either. The positive control is the spelling
/// the script reads, `STAGING_JOBS`.
#[test]
fn a_profile_variable_outside_the_documented_set_is_refused_by_name() {
    let rig = Rig::new();
    let typo = rig.profile("typo.profile", "OPERATOR=opr\nSTAGING_JOB=2\n");
    let o = rig.run(&["--profile", typo.to_str().unwrap(), "--to", "0"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(
        err.contains("sets STAGING_JOB, which is not a profile variable"),
        "{err}"
    );
    assert!(err.contains("the profile variables are: "), "{err}");
    assert!(!err.contains("sets OPERATOR"), "{err}");
    assert!(!out.contains("tapectl first run"), "{out}");
    assert!(!rig.record().exists(), "a refused profile is not recorded");

    let mint = rig.profile("mint.profile", "MINT_ESCROW=1\n");
    let o = rig.run(&["--profile", mint.to_str().unwrap(), "--to", "0"]);
    let (_, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(
        err.contains("sets MINT_ESCROW: minting an escrow identity is consent")
            && err.contains("(--mint-escrow), never by a profile"),
        "{err}"
    );

    let good = rig.profile("good.profile", "OPERATOR=opr\nSTAGING_JOBS=2\n_scratch=1\n");
    ok(&rig.run(&["--profile", good.to_str().unwrap(), "--to", "0"]));
}

/// The positive control for the refusal above, on the profiles in the repo:
/// home2's, with and without the local profile it sources (which on home2
/// sets `ESCROW_PUBLIC_KEY`, and may set `ADOPT_KEYS_FROM`), and the dev VM's.
#[test]
fn both_checked_in_profiles_pass_the_allowlist() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let home2 = repo.join("contrib/hosts/home2.profile");
    let vm = repo.join("contrib/hosts/vm-desk1-mhvtl.profile");

    let rig = Rig::new();
    let out = ok(&rig.run(&["--profile", home2.to_str().unwrap(), "--to", "0"]));
    assert!(out.contains("stopping before step 1"), "{out}");

    let rig = Rig::new();
    let local = rig.p("h/.config/tapectl/home2.local.profile");
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(
        &local,
        "ESCROW_PUBLIC_KEY=age1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq\n\
         ADOPT_KEYS_FROM=/nonexistent/keys\n",
    )
    .unwrap();
    let out = ok(&rig.run(&["--profile", home2.to_str().unwrap(), "--to", "0"]));
    assert!(out.contains("stopping before step 1"), "{out}");

    let rig = Rig::new();
    let home = rig.p("home");
    let out = ok(&rig.run(&[
        "--profile",
        vm.to_str().unwrap(),
        "--home",
        home.to_str().unwrap(),
        "--to",
        "0",
    ]));
    assert!(out.contains("stopping before step 1"), "{out}");
}

/// `--from` and `--to` name steps 0-14; anything else is refused before a
/// step runs (it used to reach `hdr` and die on bash's integer comparison).
#[test]
fn the_steps_are_numbered_0_to_14() {
    let rig = Rig::new();
    for (args, want) in [
        (
            &["--from", "x"][..],
            "--from must be a step number from 0 to 14, got 'x'",
        ),
        (
            &["--from", "15"][..],
            "--from must be a step number from 0 to 14, got '15'",
        ),
        (
            &["--to", "1.5"][..],
            "--to must be a step number from 0 to 14, got '1.5'",
        ),
        (
            &["--from", "9", "--to", "3"][..],
            "--from 9 comes after --to 3: no step would run",
        ),
    ] {
        let o = rig.run(args);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {out}\n{err}");
        assert!(err.contains(want), "{args:?}: {err}");
    }
    ok(&rig.run(&["--from", "0", "--to", "0"]));
}

// ---------------------------------------------------------------- step 7

fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// `PATH` with the rig's stubs first: a `sudo` that records what it was asked
/// in `calls` and does nothing, so no run reaches the host.
fn sudo_stub_path(rig: &Rig) -> String {
    let calls = rig.p("calls");
    stub(
        &rig.p("bin"),
        "sudo",
        &format!("echo \"sudo $*\" >> {}; exit 0", calls.display()),
    );
    format!(
        "{}:{}",
        rig.p("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// #511's third defect (ADR-0012 item 199): on 2026-11-03 home2's
/// `/srv/acache`, rebuilt root:root 0710 without `u:tapectl:x`, kept the service
/// user out of the staging directory below it, and step 7 blamed the staging
/// directory and offered a `chown`. Now the parent the account cannot traverse
/// is named, with the traverse-only `setfacl` that fixes it, nothing is created
/// or given away, and no `chown` is offered. Here the account is the test's
/// own (`--no-service-user`) and the parent is its own directory at mode 0600.
/// The positive control is the same step with traverse given back.
#[test]
fn step_7_names_the_staging_parent_the_account_cannot_traverse() {
    if is_root() {
        eprintln!("skipped: running as root, whom no mode keeps out");
        return;
    }
    let rig = Rig::new();
    let home = rig.p("tapectl-home");
    tapectl_at(
        &rig,
        &home,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    let acache = rig.p("srv/acache");
    let staging = acache.join("tapectl-staging");
    std::fs::create_dir_all(&staging).unwrap();
    let profile = rig.profile("p.profile", &format!("STAGING_DIR={}\n", staging.display()));
    let path = sudo_stub_path(&rig);
    let step7 = || {
        rig.command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "7",
            "--to",
            "7",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .expect("spawn first-run.sh")
    };

    std::fs::set_permissions(&acache, std::fs::Permissions::from_mode(0o600)).unwrap();
    let o = step7();
    // Given back before asserting, so the temp dir can be removed either way.
    std::fs::set_permissions(&acache, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (out, err) = text(&o);
    let calls = std::fs::read_to_string(rig.p("calls")).unwrap_or_default();
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}\n{calls}");
    let (a, s) = (acache.display(), staging.display());
    assert!(
        err.contains(&format!(
            "fr-tester cannot reach the staging directory {s}: {a} ("
        )) && err.contains(&format!("sudo setfacl -m u:fr-tester:x {a}")),
        "{err}"
    );
    assert!(
        !out.contains("chown") && !err.contains("chown") && !calls.contains("chown"),
        "a chown was offered:\n{out}\n{err}\n{calls}"
    );
    assert!(
        !err.contains("cannot write the staging directory") && !err.contains("is not writable"),
        "the staging directory was blamed: {err}"
    );
    assert!(
        !calls.contains("mkdir") && !calls.contains("install"),
        "something was created: {calls}"
    );

    let o = step7();
    let out = ok(&o);
    assert!(out.contains(&format!("staging at {s}")), "{out}");
}

// ---------------------------------------------------------------- step 8

/// Step 8 alone on `home`, with `/dev/null` as the drive: `drive add` writes a
/// device it cannot find a sg node for (a warning, never a refusal), and the
/// drive's facts (sysfs, `mt status`) are unreadable, which the step says.
fn step8(rig: &Rig, profile: &Path, home: &Path) -> Output {
    step8_with(rig, profile, home, Path::new(env!("CARGO_BIN_EXE_tapectl")))
}

/// `step8` with `tapectl` as the binary the script runs.
fn step8_with(rig: &Rig, profile: &Path, home: &Path, tapectl: &Path) -> Output {
    let path = sudo_stub_path(rig);
    rig.command(&[
        "--profile",
        profile.to_str().unwrap(),
        "--auto",
        "--from",
        "8",
        "--to",
        "8",
        "--tapectl",
        tapectl.to_str().unwrap(),
        "--home",
        home.to_str().unwrap(),
        "--device",
        "/dev/null",
        "--generation",
        "LTO-6",
    ])
    .env("PATH", path)
    .output()
    .expect("spawn first-run.sh")
}

fn initialised_home(rig: &Rig) -> PathBuf {
    let home = rig.p("tapectl-home");
    tapectl_at(
        rig,
        &home,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    home
}

/// The uncommented `post_warning_bytes` lines of a config.
fn post_warning_lines(cfg: &str) -> Vec<&str> {
    cfg.lines()
        .filter(|l| l.trim_start().starts_with("post_warning_bytes"))
        .collect()
}

/// ADR-0012 item 200: the profile's `POST_WARNING_BYTES` becomes the drive's
/// `post_warning_bytes` right after `drive add`. A re-run finds the drive
/// already configured and the value already there, says so and changes no
/// byte; a profile that says otherwise is refused, naming both values, and the
/// file is left as it was. Without the variable, a drive that has the key is
/// only reported.
#[test]
fn step_8_sets_post_warning_bytes_from_the_profile_and_never_replaces_it() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let cfg = home.join("config.toml");
    let profile = rig.profile("p.profile", "POST_WARNING_BYTES=99008M\n");

    let out = ok(&step8(&rig, &profile, &home));
    assert!(out.contains("$ tc drive add --name lto6"), "{out}");
    let set = out
        .find("$ tc config set backends.lto[lto6].post_warning_bytes 99008M")
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        out.find("$ tc drive add").unwrap() < set,
        "set after the drive is added: {out}"
    );
    assert!(
        out.contains("drive lto6: post_warning_bytes = 99008M (the profile's POST_WARNING_BYTES)"),
        "{out}"
    );
    let written = std::fs::read_to_string(&cfg).unwrap();
    assert_eq!(
        post_warning_lines(&written),
        vec!["post_warning_bytes = \"99008M\""],
        "{written}"
    );

    // The re-run: the drive exists, the value is the profile's.
    let out = ok(&step8(&rig, &profile, &home));
    assert!(
        out.contains("a [[backends.lto]] entry already exists"),
        "{out}"
    );
    assert!(
        out.contains("drive lto6: post_warning_bytes = 99008M already, as the profile says"),
        "{out}"
    );
    assert!(!out.contains("config set"), "{out}");
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), written);

    // A profile that disagrees with the drive: refused, nothing written.
    let other = rig.profile("other.profile", "POST_WARNING_BYTES=50000M\n");
    let o = step8(&rig, &other, &home);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}");
    assert!(
        err.contains(
            "drive lto6's post_warning_bytes is 99008M, and the profile's POST_WARNING_BYTES is 50000M"
        ) && err.contains("never replaces")
            && err.contains("config set 'backends.lto[lto6].post_warning_bytes' 50000M"),
        "{err}"
    );
    assert!(!out.contains("config set"), "{out}");
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), written);

    // No POST_WARNING_BYTES: the drive's value is reported, not the notice.
    let none = rig.profile("none.profile", "OPERATOR=fr-tester\n");
    let out = ok(&step8(&rig, &none, &home));
    assert!(
        out.contains(
            "drive lto6: post_warning_bytes = 99008M (already set; the profile sets no POST_WARNING_BYTES)"
        ),
        "{out}"
    );
    assert!(!out.contains("has no post_warning_bytes"), "{out}");
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), written);
}

/// ADR-0012 item 200: without `POST_WARNING_BYTES`, step 8 says once what a
/// drive without `post_warning_bytes` loses (planning past the fill ceiling,
/// item 113; the slice cap, item 100) and where to read about measuring it,
/// and sets nothing. A re-run says it again, once, and still sets nothing.
#[test]
fn step_8_without_post_warning_bytes_says_once_what_is_lost() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let cfg = home.join("config.toml");
    let profile = rig.profile("p.profile", "OPERATOR=fr-tester\n");
    for run in ["first", "re-run"] {
        let out = ok(&step8(&rig, &profile, &home));
        // What is lost is said once, by the binary's `config check` note
        // (1.9.0, item 214); the script adds only the profile's part, once.
        assert_eq!(
            out.matches("has no post_warning_bytes").count(),
            1,
            "{run}: {out}"
        );
        assert_eq!(
            out.matches(
                "the profile sets no POST_WARNING_BYTES, so drive lto6 keeps no post_warning_bytes"
            )
            .count(),
            1,
            "{run}: {out}"
        );
        assert!(
            out.contains("fill ceiling")
                && out.contains("item 113")
                && out.contains("slice cap")
                && out.contains("item 100")
                && out.contains("docs/lto-profiling.md"),
            "{run}: {out}"
        );
        // The script runs no `config set` (a note may quote one).
        assert!(
            !out.lines()
                .any(|l| l.trim_start().starts_with("$ ") && l.contains("config set")),
            "{run}: {out}"
        );
        let written = std::fs::read_to_string(&cfg).unwrap();
        assert!(post_warning_lines(&written).is_empty(), "{run}: {written}");
    }
}

// ---------------------------------------------------------------- step 12

fn stub(dir: &Path, name: &str, body: &str) {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Step 12 alone (`--from 12 --to 12 --auto`) with `/dev/null` as the drive and
/// `sg` as its sg node, the poll service and timer in the given states.
/// Returns the output and the calls the stubs recorded.
fn step12(service: &str, timer: &str, sg: &str) -> (Output, String) {
    step12_with(&Rig::new(), service, timer, sg, &[])
}

/// `step12` on a given rig, with more arguments after the usual ones.
fn step12_with(
    rig: &Rig,
    service: &str,
    timer: &str,
    sg: &str,
    extra: &[&str],
) -> (Output, String) {
    step12_sg(rig, service, timer, sg, extra, "exit 0")
}

/// `step12_with`, with `sg_read_attr`'s stub body given (`sh`).
fn step12_sg(
    rig: &Rig,
    service: &str,
    timer: &str,
    sg: &str,
    extra: &[&str],
    sg_read_attr: &str,
) -> (Output, String) {
    let bin = rig.p("bin");
    let calls = rig.p("calls");
    // One run's calls: a rig may run the step more than once.
    let _ = std::fs::remove_file(&calls);
    let calls_s = calls.display();
    stub(
        &bin,
        "sudo",
        &format!("echo \"sudo $*\" >> {calls_s}; exit 0"),
    );
    stub(
        &bin,
        "systemctl",
        &format!(
            r#"echo "systemctl $*" >> {calls_s}
if [ "$1" = is-active ]; then
  for a; do u="$a"; done
  case "$u" in *.service) s="{service}" ;; *) s="{timer}" ;; esac
  [ "$2" = --quiet ] || echo "$s"
  [ "$s" = active ] && exit 0
  exit 3
fi
exit 0"#
        ),
    );
    stub(&bin, "age", "exit 0");
    stub(&bin, "sg_read_attr", sg_read_attr);
    // A TEST_BARCODE from the profile, not from --barcode: the rehearsal is
    // offered, and under --auto its erase is refused (a default is never consent).
    let profile = rig.profile("p.profile", "TEST_BARCODE=TESTSERIAL\n");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = rig
        .command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "12",
            "--to",
            "12",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--device",
            "/dev/null",
            "--sg",
            sg,
        ])
        .args(extra)
        .env("PATH", path)
        .output()
        .expect("spawn first-run.sh");
    (out, std::fs::read_to_string(&calls).unwrap_or_default())
}

fn stop_then_start(calls: &str) {
    let stop = calls
        .find("sudo systemctl stop tapectl-drive-poll.timer")
        .unwrap_or_else(|| panic!("the timer was not stopped:\n{calls}"));
    let start = calls
        .find("sudo systemctl start tapectl-drive-poll.timer")
        .unwrap_or_else(|| panic!("the timer was not started again:\n{calls}"));
    assert!(stop < start, "{calls}");
    assert_eq!(calls.matches("systemctl start").count(), 1, "{calls}");
}

/// Item 190, the step ending without a rehearsal (the erase refused under
/// --auto): the active timer was stopped and is started again at the step's
/// end, and the run goes on (exit 0 at `--to 12`).
#[test]
fn step_12_stops_an_active_poll_timer_and_starts_it_again_at_its_end() {
    let (o, calls) = step12("inactive", "active", "/dev/null");
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}\n{err}\n{calls}");
    assert!(out.contains("THE DRIVE POLL"), "{out}");
    assert!(
        out.contains("was NOT supplied via a flag — refusing under --auto"),
        "{out}"
    );
    // At the step's end, not at the script's exit: before step 13 begins.
    let started = out
        .find("tapectl-drive-poll.timer started again")
        .unwrap_or_else(|| panic!("{out}"));
    let next = out
        .find("stopping before step 13")
        .unwrap_or_else(|| panic!("{out}"));
    assert!(started < next, "{out}");
    stop_then_start(&calls);
}

/// Item 190, the step dying after the stop (the user cannot open the sg node
/// and is not in the drive's group): the EXIT trap starts the timer again, and
/// the script's exit status is still the die's.
#[test]
fn step_12_starts_the_poll_timer_again_when_it_dies() {
    let (o, calls) = step12("inactive", "active", "/nonexistent/sg-506");
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}\n{calls}");
    assert!(err.contains("is not in group"), "{err}");
    assert!(
        out.contains("tapectl-drive-poll.timer started again"),
        "{out}"
    );
    stop_then_start(&calls);
}

/// Item 190: a poll running now (a oneshot unit is "activating" while it
/// runs) refuses the step, and the timer is not touched. The other control:
/// with the timer inactive, nothing is stopped or started, and the step is
/// otherwise the same as the first test's.
#[test]
fn step_12_waits_for_a_running_poll_and_leaves_an_inactive_timer_alone() {
    let (o, calls) = step12("activating", "active", "/dev/null");
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}\n{calls}");
    assert!(
        err.contains("tapectl-drive-poll.service is running now (activating"),
        "{err}"
    );
    assert!(!calls.contains("sudo systemctl"), "{calls}");

    let (o, calls) = step12("inactive", "inactive", "/dev/null");
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}\n{err}\n{calls}");
    assert!(
        calls.contains("systemctl is-active --quiet tapectl-drive-poll.timer"),
        "the timer was asked about: {calls}"
    );
    assert!(!calls.contains("sudo systemctl"), "{calls}");
    assert!(!out.contains("THE DRIVE POLL"), "{out}");
}

// ------------------------------------------- step 12: the chip's preview (#511)

/// The question step 12 asks for the test cartridge's serial.
const SERIAL_QUESTION: &str = "medium serial of the TEST cartridge in the drive";

/// #511's first defect: on 2026-11-02 the drive was empty, the preview printed
/// nothing, and step 12 asked for the serial "as printed above". Now Not Ready
/// refuses with sg_read_attr's own words, before anything is asked, without a
/// second read, and the poll timer the step stopped is started again.
#[test]
fn step_12_refuses_a_drive_that_is_not_ready_before_asking_for_the_serial() {
    let rig = Rig::new();
    let calls = rig.p("calls");
    let (o, calls) = step12_sg(
        &rig,
        "inactive",
        "active",
        "/dev/null",
        &[],
        &format!(
            "echo \"sg_read_attr $*\" >> {}\n\
             echo 'Read attribute failed: Not ready, medium not present' >&2\nexit 2",
            calls.display()
        ),
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}\n{calls}");
    assert!(
        err.contains(
            "the drive is not ready: sg_read_attr /dev/null exited 2: \
             Read attribute failed: Not ready, medium not present"
        ) && err.contains("nothing was asked and nothing was erased"),
        "{err}"
    );
    assert!(
        !out.contains(SERIAL_QUESTION),
        "the serial was asked: {out}"
    );
    assert!(!out.contains("supplied via a flag"), "{out}");
    assert_eq!(
        calls.matches("sg_read_attr /dev/null").count(),
        1,
        "Not Ready is not read again: {calls}"
    );
    stop_then_start(&calls);
}

/// #511's first defect, the other two answers. A unit attention (the first
/// command after the cartridge loaded, 2026-11-02 23:32) is read again, once,
/// and the chip's serial is shown before the question. Any other failure says
/// what failed, with sg_read_attr's words and exit status, and the step goes on
/// to the question (the suite checks the serial against the chip itself).
#[test]
fn step_12_reads_the_chip_again_on_a_unit_attention_and_says_what_else_failed() {
    let rig = Rig::new();
    let calls = rig.p("calls");
    let count = rig.p("sg-count");
    let (o, calls_seen) = step12_sg(
        &rig,
        "inactive",
        "inactive",
        "/dev/null",
        &[],
        &format!(
            "echo \"sg_read_attr $*\" >> {calls}\n\
             n=$(cat {count} 2>/dev/null || echo 0); echo $((n + 1)) > {count}\n\
             if [ \"$n\" = 0 ]; then echo 'Read attribute failed: Unit attention' >&2; exit 6; fi\n\
             echo '  Medium serial number: TESTSERIAL'",
            calls = calls.display(),
            count = count.display()
        ),
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}\n{err}\n{calls_seen}");
    assert!(
        out.contains("a unit attention (exit 6)") && out.contains("reading the chip again"),
        "{out}"
    );
    assert_eq!(
        calls_seen.matches("sg_read_attr /dev/null").count(),
        2,
        "{calls_seen}"
    );
    let serial = out
        .find("Medium serial number: TESTSERIAL")
        .unwrap_or_else(|| panic!("the chip's serial was not shown: {out}"));
    let question = out.find(SERIAL_QUESTION).unwrap_or_else(|| panic!("{out}"));
    assert!(serial < question, "{out}");

    let (o, calls_seen) = step12_sg(
        &rig,
        "inactive",
        "inactive",
        "/dev/null",
        &[],
        &format!(
            "echo \"sg_read_attr $*\" >> {}\n\
             echo 'sg_read_attr: open error: Permission denied' >&2\nexit 15",
            calls.display()
        ),
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}\n{err}\n{calls_seen}");
    let failed = out
        .find(
            "sg_read_attr /dev/null failed (exit 15): sg_read_attr: open error: Permission denied",
        )
        .unwrap_or_else(|| panic!("{out}"));
    let question = out.find(SERIAL_QUESTION).unwrap_or_else(|| panic!("{out}"));
    assert!(failed < question, "{out}");
    assert_eq!(
        calls_seen.matches("sg_read_attr /dev/null").count(),
        1,
        "{calls_seen}"
    );
}

// ------------------------------------------- step 12: a cartridge the catalog knows

/// A home initialised by the binary itself, holding two cartridges: `B1`, whose
/// serial is only claimed (`operator_serial` S1, as `cartridge register --serial`
/// writes it), and `B2`, whose serial S2 the chip reported (`serial_number`, which
/// only a MAM read writes, so the test writes it into the catalog directly).
fn home_with_cartridges(rig: &Rig) -> PathBuf {
    let home = rig.p("tapectl-home");
    let tc = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .arg("--home")
            .arg(&home)
            .args(args)
            .env("HOME", rig.p("h"))
            .env("TAPECTL_HOME_POINTER", rig.p("home-pointer"))
            .env_remove("TAPECTL_HOME")
            .output()
            .expect("spawn tapectl");
        let (out, err) = text(&o);
        assert!(o.status.success(), "tapectl {args:?}: {out}\n{err}");
    };
    tc(&["init", "--operator", "fr-tester", "--no-escrow"]);
    tc(&[
        "cartridge",
        "register",
        "--barcode",
        "B1",
        "--generation",
        "LTO-6",
        "--serial",
        "S1",
    ]);
    tc(&[
        "cartridge",
        "register",
        "--barcode",
        "B2",
        "--generation",
        "LTO-6",
    ]);
    let conn = rusqlite::Connection::open(home.join("tapectl.db")).unwrap();
    let n = conn
        .execute(
            "UPDATE cartridges SET serial_number = 'S2' WHERE barcode = 'B2'",
            [],
        )
        .unwrap();
    assert_eq!(n, 1);
    home
}

/// Item 192: the rehearsal erases the cartridge it is given, so a serial or
/// barcode the catalog has recorded is refused by name, after the consent and
/// before the suite runs, whichever of the three it matches; and the poll timer
/// the step stopped is started again. The suite is never started: its command
/// line is not in the output.
#[test]
fn step_12_refuses_a_cartridge_its_catalog_knows() {
    let rig = Rig::new();
    let home = home_with_cartridges(&rig);
    let home_s = home.to_str().unwrap();
    for (given, cartridge) in [("S1", "B1"), ("S2", "B2"), ("B1", "B1")] {
        let (o, calls) = step12_with(
            &rig,
            "inactive",
            "active",
            "/dev/null",
            &["--home", home_s, "--barcode", given],
        );
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(1), "{given}: {out}\n{err}\n{calls}");
        assert!(
            err.contains(&format!("{given} is a cartridge this catalog knows"))
                && err.contains(&format!("cartridge info {cartridge})")),
            "{given}: {err}"
        );
        assert!(err.contains("Nothing was erased"), "{err}");
        assert!(
            out.contains("supplied via a flag"),
            "the refusal came after the consent: {out}"
        );
        assert!(!out.contains("lifecycle-suite.sh"), "the suite ran: {out}");
        stop_then_start(&calls);
    }
}

/// Item 192, fail-closed: with no catalog to ask (a home that does not exist),
/// nothing proves the cartridge is not one the catalog knows, so the rehearsal
/// is refused too, and the suite never runs.
#[test]
fn step_12_refuses_when_the_catalog_cannot_say() {
    let rig = Rig::new();
    let missing = rig.p("no-such-home");
    let (o, calls) = step12_with(
        &rig,
        "inactive",
        "inactive",
        "/dev/null",
        &["--home", missing.to_str().unwrap(), "--barcode", "S9"],
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}\n{calls}");
    assert!(
        err.contains("cannot read this catalog's cartridges"),
        "{err}"
    );
    assert!(!out.contains("lifecycle-suite.sh"), "the suite ran: {out}");
}

// ------------------------------------------- the installed home outside ~/.tapectl

/// `tapectl --home HOME ...` as the test account, asserting success; its stdout.
fn tapectl_at(rig: &Rig, home: &Path, args: &[&str]) -> String {
    let o = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--home")
        .arg(home)
        .args(args)
        .env("HOME", rig.p("h"))
        .env("TAPECTL_HOME_POINTER", rig.p("home-pointer"))
        .env_remove("TAPECTL_HOME")
        .output()
        .expect("spawn tapectl");
    let (out, err) = text(&o);
    assert!(o.status.success(), "tapectl {args:?}: {out}\n{err}");
    out
}

/// ADR-0012 item 197: a profile's `TAPECTL_HOME_DIR` is the home every command
/// opens. Step 10 adds the profile's location to that home's catalog, and no
/// `~/.tapectl` is made: before the item, `tc` passed no `--home` for it, so the
/// step reached `$HOME/.tapectl`, which holds no catalog. A `--home` on the
/// command line still names a throwaway home over it.
#[test]
fn tapectl_home_dir_is_the_home_every_command_opens() {
    let rig = Rig::new();
    let home = rig.p("srv/tapectl/home");
    tapectl_at(
        &rig,
        &home,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    let profile = rig.profile(
        "p.profile",
        &format!(
            "TAPECTL_HOME_DIR={}\nLOCATIONS=(\n  \"t-rack|the test rack\"\n)\n",
            home.display()
        ),
    );
    let o = rig.run(&[
        "--profile",
        profile.to_str().unwrap(),
        "--auto",
        "--from",
        "10",
        "--to",
        "10",
        "--tapectl",
        env!("CARGO_BIN_EXE_tapectl"),
    ]);
    let out = ok(&o);
    assert!(out.contains(&format!("home: {}", home.display())), "{out}");
    let locations = tapectl_at(&rig, &home, &["location", "list"]);
    assert!(locations.contains("t-rack"), "{locations}");
    assert!(
        !rig.p("h/.tapectl").exists(),
        "a ~/.tapectl was made beside the home"
    );

    let other = rig.p("rehearsal-home");
    let o = rig.run(&[
        "--profile",
        profile.to_str().unwrap(),
        "--to",
        "0",
        "--home",
        other.to_str().unwrap(),
    ]);
    let out = ok(&o);
    assert!(out.contains(&format!("home: {}", other.display())), "{out}");
}

/// Review 15 Q5 (UX3-5, ADR-0012 item 365; r24-delta staging-audit-4): step
/// 10 writes the profile's two places to `[defaults] copies_at`, one copy at
/// each, as `tapectl setup` does, when it adds them and config.toml names no
/// `copies_at`. A home whose config.toml already names one keeps it (the
/// control), and a re-run, which adds nothing, writes nothing.
#[test]
fn step_10_arms_the_profiles_two_places_as_setup_does() {
    let step10 = |rig: &Rig, home: &Path| {
        let profile = rig.profile(
            "p.profile",
            &format!(
                "TAPECTL_HOME_DIR={}\nLOCATIONS=(\n  \"t-rack|the test rack\"\n  \"t-off|offsite\"\n)\n",
                home.display()
            ),
        );
        ok(&rig.run(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "10",
            "--to",
            "10",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
        ]))
    };
    let copies_at = |rig: &Rig, home: &Path| {
        tapectl_at(
            rig,
            home,
            &["config", "get", "defaults.copies_at", "--json"],
        )
    };

    let rig = Rig::new();
    let home = rig.p("srv/tapectl/home");
    tapectl_at(
        &rig,
        &home,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    step10(&rig, &home);
    let got: serde_json::Value = serde_json::from_str(&copies_at(&rig, &home)).unwrap();
    assert_eq!(
        got["value"],
        serde_json::json!({"t-off": 1, "t-rack": 1}),
        "{got}"
    );

    // The control: a home that already names a copies_at keeps it.
    let rig = Rig::new();
    let home = rig.p("srv/tapectl/home");
    tapectl_at(
        &rig,
        &home,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    tapectl_at(
        &rig,
        &home,
        &["config", "set", "defaults.copies_at.elsewhere", "2"],
    );
    let before = std::fs::read_to_string(home.join("config.toml")).unwrap();
    step10(&rig, &home);
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        before
    );

    // A re-run adds no place, so it arms nothing either.
    let rig = Rig::new();
    let home = rig.p("srv/tapectl/home");
    tapectl_at(
        &rig,
        &home,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    tapectl_at(&rig, &home, &["location", "add", "t-rack"]);
    tapectl_at(&rig, &home, &["location", "add", "t-off"]);
    let before = std::fs::read_to_string(home.join("config.toml")).unwrap();
    step10(&rig, &home);
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        before
    );
}

/// Item 197: a relative `TAPECTL_HOME_DIR` is refused. (The refusal of a
/// `~/.tapectl` left beside it was step 0's until 2.0.0 and is step 14's now:
/// ADR-0012 item 258(c) removed the pre-step-1 check; install-systemd.sh keeps
/// its own.)
#[test]
fn a_relative_tapectl_home_dir_is_refused() {
    let rig = Rig::new();
    let rel = rig.profile("rel.profile", "TAPECTL_HOME_DIR=srv/home\n");
    let o = rig.run(&["--profile", rel.to_str().unwrap(), "--to", "0"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("must be an absolute path"), "{err}");
}

/// `value` as a single-quoted shell word, for a profile line.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Q109 (review13 A1, review14 F1/F2): every value step 14 hands
/// install-systemd.sh is checked before step 1, by the installer's own
/// definition (`scripts/lib/install-values.sh`). Before, a home, backup
/// directory or ionice shape the installer refuses was used to build the
/// home, keys, kit and two tapes, and only step 14 refused it. Each case is
/// refused with exit 2 and its reason (not the character: every message
/// quotes the value), before anything is made or recorded.
#[test]
fn a_value_the_installer_refuses_is_refused_before_step_1() {
    // Never made: every case is refused before step 1.
    let srv = |rest: &str| format!("/nonexistent-q109/{rest}");
    let home_ok = srv("home");
    let cases: Vec<(String, &str)> = vec![
        (
            format!("TAPECTL_HOME_DIR={}", sh_quote(&srv("o'neill"))),
            "systemd reads",
        ),
        (
            format!("TAPECTL_HOME_DIR={}", sh_quote(&srv("\"q\""))),
            "systemd reads",
        ),
        (
            format!("TAPECTL_HOME_DIR={}", sh_quote(&srv("%h"))),
            "systemd reads",
        ),
        (
            format!("TAPECTL_HOME_DIR={}", sh_quote(&srv("a b"))),
            "contains whitespace",
        ),
        (
            format!("TAPECTL_HOME_DIR={}", sh_quote(&srv("a|b"))),
            "contains | & or",
        ),
        (
            format!("BACKUP_DIR={}", sh_quote(&srv("o'neill"))),
            "systemd reads",
        ),
        (
            format!("BACKUP_DIR={}", sh_quote(&srv("%h"))),
            "systemd reads",
        ),
        (
            format!("BACKUP_DIR={}", sh_quote(&srv("a b"))),
            "contains whitespace",
        ),
        (
            format!("BACKUP_DIR={}", sh_quote(&srv("a&b"))),
            "contains | & or",
        ),
        ("BACKUP_DIR=backups".to_string(), "must be an absolute path"),
        (
            format!(
                "TAPECTL_HOME_DIR={}\nBACKUP_DIR={}",
                sh_quote(&home_ok),
                sh_quote(&format!("{home_ok}/backups"))
            ),
            "is inside the tapectl home",
        ),
        ("TAPE_IONICE='-c2'".to_string(), "needs -n LEVEL"),
        ("TAPE_IONICE='-c3 -n7'".to_string(), "takes no -n level"),
        ("TAPE_IONICE='-c0'".to_string(), "needs -c 1 (realtime)"),
        (
            "TAPE_NICE=20".to_string(),
            "must be an integer from -20 to 19",
        ),
        ("TAPECTL='/opt/$x/tapectl'".to_string(), "may not contain"),
    ];
    for (body, why) in &cases {
        let rig = Rig::new();
        let p = rig.profile("p.profile", &format!("{body}\n"));
        let o = rig.run(&["--profile", p.to_str().unwrap(), "--to", "0"]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{body}:\n{out}\n{err}");
        assert!(err.contains(why), "{body}: the reason {why:?}:\n{err}");
        assert!(!out.contains("== Step"), "{body}: no step ran:\n{out}");
        assert!(!rig.record().exists(), "{body}: no profile recorded");
    }
    // The positive control: clean values pass the same check.
    let rig = Rig::new();
    let home = rig.p("srv/home");
    let p = rig.profile(
        "p.profile",
        &format!(
            "TAPECTL_HOME_DIR={}\nBACKUP_DIR={}\nTAPE_IONICE='-c3'\n",
            sh_quote(&home.display().to_string()),
            sh_quote(&rig.p("backups").display().to_string())
        ),
    );
    ok(&rig.run(&["--profile", p.to_str().unwrap(), "--to", "0"]));
}

/// Q109: a `--home` rehearsal driven by a production profile checks the
/// profile's `TAPECTL_HOME_DIR`, which the `--home` replaces for this run:
/// the rehearsal is where a bad one should be caught.
#[test]
fn a_home_rehearsal_checks_the_profiles_tapectl_home_dir() {
    let rig = Rig::new();
    let bad = rig.profile(
        "p.profile",
        &format!(
            "TAPECTL_HOME_DIR={}\n",
            sh_quote(&rig.p("srv/it's-home").display().to_string())
        ),
    );
    let rehearsal = rig.p("rehearsal-home");
    let o = rig.run(&[
        "--profile",
        bad.to_str().unwrap(),
        "--home",
        rehearsal.to_str().unwrap(),
        "--to",
        "0",
    ]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("systemd reads"), "{err}");
    let rel = rig.profile("rel.profile", "TAPECTL_HOME_DIR=srv/home\n");
    let o = rig.run(&[
        "--profile",
        rel.to_str().unwrap(),
        "--home",
        rehearsal.to_str().unwrap(),
        "--to",
        "0",
    ]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("must be an absolute path"), "{err}");
}

/// Q109: `--upgrade` meets the same check before its step 1, so a value step 6
/// (step 14 again) would refuse never gets as far as the backup, the binary
/// swap and the migrations.
#[test]
fn an_upgrade_is_refused_before_its_step_1() {
    let rig = Rig::new();
    let p = rig.profile("p.profile", "BACKUP_DIR=backups\n");
    let o = rig
        .command(&["--profile", p.to_str().unwrap(), "--upgrade", "--auto"])
        .env("TAPECTL_INSTALL_BIN", rig.p("bin/tapectl"))
        .output()
        .expect("spawn first-run.sh");
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("must be an absolute path"), "{err}");
    assert!(!out.contains("Upgrade step 1"), "{out}");
    assert!(!out.contains("Preflight"), "{out}");
}

/// Item 197: step 14 installs the timers for a `TAPECTL_HOME_DIR` with
/// `--tapectl-home` (the units, tapectl-op and the pointer name it), and a
/// `--home` stays a throwaway home whose install is only planned. The stubs
/// record `sudo` and do nothing, and the installer refuses the test account
/// (not a user), so nothing reaches the host either way.
#[test]
fn step_14_installs_for_tapectl_home_dir_and_only_plans_for_a_home() {
    let rig = Rig::new();
    let bin = rig.p("bin");
    let calls = rig.p("calls");
    let calls_s = calls.display();
    stub(
        &bin,
        "sudo",
        &format!("echo \"sudo $*\" >> {calls_s}; exit 97"),
    );
    stub(&bin, "systemctl", "exit 0");
    std::fs::create_dir_all(rig.p("units")).unwrap();
    let home = rig.p("srv/tapectl/home");
    let profile = rig.profile(
        "p.profile",
        &format!("TAPECTL_HOME_DIR={}\n", home.display()),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let step14 = |extra: &[&str]| {
        rig.command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "14",
            "--to",
            "14",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
        ])
        .args(extra)
        .env("PATH", &path)
        .env("TAPECTL_UNIT_DIR", rig.p("units"))
        .output()
        .expect("spawn first-run.sh")
    };
    let installer = |out: &str| -> String {
        out.lines()
            .find(|l| l.contains("$ bash ") && l.contains("scripts/install-systemd.sh"))
            .unwrap_or_else(|| panic!("no installer command line:\n{out}"))
            .to_string()
    };

    let o = step14(&[]);
    let out = ok(&o);
    let line = installer(&out);
    assert!(
        line.contains(&format!("--tapectl-home {}", home.display())) && !line.contains("--dry-run"),
        "{line}"
    );
    assert!(
        out.contains(&format!("Its home: {}", home.display())),
        "{out}"
    );

    let other = rig.p("rehearsal-home");
    let o = step14(&["--home", other.to_str().unwrap()]);
    let out = ok(&o);
    let line = installer(&out);
    assert!(
        line.contains("--dry-run") && line.contains(&format!("--tapectl-home {}", other.display())),
        "{line}"
    );
    assert!(!out.contains(&home.display().to_string()), "{out}");
    let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(!recorded.contains("systemctl enable"), "{recorded}");
}

// ---------------------------------------------------------------- 1.9.0's consumers

/// W2-A's residual: step 7 made a missing staging directory with `install
/// -d`, which makes missing parents too, so an unmounted `/srv/acache` put
/// staging on the filesystem below it. Now a missing parent is refused by
/// name ("mounted?") and nothing is made; with the parent there, the staging
/// directory alone is made (`mkdir` without `-p`). The `sudo` stub runs the
/// `mkdir` for real (the test's own account can, in its temp dir).
#[test]
fn step_7_never_makes_a_staging_directory_under_a_missing_parent() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    std::fs::create_dir_all(rig.p("srv")).unwrap();
    let acache = rig.p("srv/acache");
    let staging = acache.join("tapectl-staging");
    let profile = rig.profile("p.profile", &format!("STAGING_DIR={}\n", staging.display()));
    let calls = rig.p("calls");
    stub(
        &rig.p("bin"),
        "sudo",
        &format!(
            "echo \"sudo $*\" >> {}\ncase \"$1\" in mkdir) \"$@\" ;; esac\nexit 0",
            calls.display()
        ),
    );
    let path = format!(
        "{}:{}",
        rig.p("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let step7 = || {
        rig.command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "7",
            "--to",
            "7",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .expect("spawn first-run.sh")
    };
    let (a, s) = (acache.display(), staging.display());

    let o = step7();
    let (out, err) = text(&o);
    let made = std::fs::read_to_string(&calls).unwrap_or_default();
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}\n{made}");
    assert!(
        err.contains(&format!(
            "the staging directory {s} cannot be made: {a} does not exist. Is its filesystem mounted?"
        )),
        "{err}"
    );
    assert!(!acache.exists(), "the missing parent was made");
    assert!(
        !made.contains("mkdir") && !made.contains("install"),
        "something was made: {made}"
    );

    // The parent there: the staging directory alone is made.
    std::fs::create_dir(&acache).unwrap();
    let out = ok(&step7());
    let made = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(out.contains(&format!("staging at {s}")), "{out}");
    assert!(staging.is_dir(), "{out}");
    assert!(
        made.contains(&format!("sudo mkdir -m 0700 -- {s}")) && !made.contains("install -d"),
        "{made}"
    );
}

/// U11 (ADR-0012 item 347, Q14): step 7 writes `staging.directory` and `[tar]
/// binary` through `config set`, as it writes its neighbours, not with a
/// `sed` whose `|` delimiter and `&` broke on a path holding either. Here both
/// paths hold both; each lands in config.toml as given.
#[test]
fn step_7_writes_staging_and_tar_through_config_set() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let odd = rig.p("a&b|c");
    let staging = odd.join("tapectl-staging");
    std::fs::create_dir_all(&staging).unwrap();
    let real_tar = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v tar"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let tar = odd.join("tar");
    std::os::unix::fs::symlink(real_tar.trim(), &tar).unwrap();
    let profile = rig.profile(
        "p.profile",
        &format!(
            "STAGING_DIR='{}'\nTAR_BIN='{}'\n",
            staging.display(),
            tar.display()
        ),
    );
    let path = sudo_stub_path(&rig);
    let o = rig
        .command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "7",
            "--to",
            "7",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .expect("spawn first-run.sh");
    let out = ok(&o);
    assert!(
        out.contains(&format!("staging at {}", staging.display())),
        "{out}"
    );
    let get = |key: &str| -> serde_json::Value {
        let doc = tapectl_at(&rig, &home, &["--json", "config", "get", key]);
        serde_json::from_str::<serde_json::Value>(&doc).unwrap()["value"].clone()
    };
    assert_eq!(get("staging.directory"), staging.display().to_string());
    assert_eq!(get("tar.binary"), tar.display().to_string());
}

/// ADR-0012 item 214 (W4-B): step 8 reads the drive's `post_warning_bytes`
/// with `config get` (`{key, value, source}`), and `config show --json` only
/// to find the drive's name. A wrapper `tapectl` records every call.
#[test]
fn step_8_reads_the_drives_post_warning_bytes_with_config_get() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let calls = rig.p("tc-calls");
    stub(
        &rig.p("bin"),
        "tapectl-rec",
        &format!(
            "echo \"$*\" >> {}\nexec {} \"$@\"",
            calls.display(),
            env!("CARGO_BIN_EXE_tapectl")
        ),
    );
    let tc = rig.p("bin/tapectl-rec");
    let profile = rig.profile("p.profile", "POST_WARNING_BYTES=99008M\n");
    let get = "config get backends.lto[lto6].post_warning_bytes --json";

    // The first run: the drive is added, its value read (none) and set.
    let out = ok(&step8_with(&rig, &profile, &home, &tc));
    let seen = std::fs::read_to_string(&calls).unwrap();
    assert_eq!(seen.matches(get).count(), 1, "{seen}");
    assert!(
        out.contains("drive lto6: post_warning_bytes = 99008M (the profile's POST_WARNING_BYTES)"),
        "{out}"
    );

    // The re-run, by device: the name from `config show --json`, the value
    // from `config get`, which now says the profile's.
    std::fs::remove_file(&calls).unwrap();
    let out = ok(&step8_with(&rig, &profile, &home, &tc));
    let seen = std::fs::read_to_string(&calls).unwrap();
    assert!(seen.contains("config show --json"), "{seen}");
    assert_eq!(seen.matches(get).count(), 1, "{seen}");
    assert!(
        out.contains("drive lto6: post_warning_bytes = 99008M already, as the profile says"),
        "{out}"
    );
}

/// ADR-0012 item 206 (W2-B): step 11 configures the profile's COLLECTIONS
/// with `collection add`, which takes an older init's `collections = []` line
/// itself, and `collection sync`'s exit 1 (warnings: here a file outside every
/// unit) is a note, not a stop (OQ6). A re-run finds the collection configured
/// and adds nothing.
#[test]
fn step_11_adds_collections_with_collection_add_and_a_sync_warning_is_a_note() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let cfg = home.join("config.toml");
    let old = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("collections = []\n{old}")).unwrap();
    let root = rig.p("src/keepsake");
    for u in ["a", "b"] {
        std::fs::create_dir_all(root.join(u)).unwrap();
        std::fs::write(root.join(u).join("f"), u).unwrap();
    }
    std::fs::write(root.join("loose.txt"), "outside every unit").unwrap();
    let profile = rig.profile(
        "p.profile",
        &format!(
            "TENANTS=(\"family|the family\")\nCOLLECTIONS=(\"keepsake|{}|family|1\")\n",
            root.display()
        ),
    );
    let path = sudo_stub_path(&rig);
    let step11 = || {
        rig.command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "11",
            "--to",
            "11",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .expect("spawn first-run.sh")
    };

    let out = ok(&step11());
    assert!(
        out.contains(&format!(
            "$ tc collection add keepsake {} --tenant family --unit-depth 1",
            root.display()
        )),
        "{out}"
    );
    for what in ["collection sync --dry-run", "collection sync"] {
        assert!(
            out.contains(&format!("{what} reported warnings (exit 1, above)")),
            "{what}: {out}"
        );
    }
    let written = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        !written.lines().any(|l| l.trim() == "collections = []"),
        "{written}"
    );
    let show: serde_json::Value =
        serde_json::from_str(&tapectl_at(&rig, &home, &["config", "show", "--json"])).unwrap();
    let names: Vec<&str> = show["collections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["keepsake"]);
    let units = tapectl_at(&rig, &home, &["unit", "list", "--json"]);
    assert!(
        units.contains("keepsake/a") && units.contains("keepsake/b"),
        "the sync registered the units: {units}"
    );

    // The re-run: configured already, nothing added.
    let out = ok(&step11());
    assert!(
        out.contains("collection keepsake is already in config.toml"),
        "{out}"
    );
    assert!(!out.contains("$ tc collection add"), "{out}");
}

/// Item 349 (Q14's line): a `--from 11` run on the manual TENANT/UNIT_PATH
/// path whose `unit discover` fails prints its note naming config.toml. Before,
/// step 11 set `CFG` only inside the profile's TENANTS/COLLECTIONS branch, so
/// under `set -u` the note died "CFG: unbound variable" instead. The rig's
/// tapectl is a wrapper that refuses `unit discover` and runs every other
/// command with the real binary.
#[test]
fn step_11_a_failing_unit_discover_prints_its_note_on_a_from_11_run() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let data = rig.p("src/alice-data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("f"), "x").unwrap();
    let before = rig.p("before-home");
    tapectl_at(
        &rig,
        &before,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    tapectl_at(&rig, &before, &["tenant", "add", "alice"]);
    tapectl_at(
        &rig,
        &before,
        &[
            "unit",
            "init",
            "--tenant",
            "alice",
            "--name",
            "alice/data",
            data.to_str().unwrap(),
        ],
    );
    assert!(data.join(".tapectl-unit.toml").exists());

    let path = sudo_stub_path(&rig);
    stub(
        &rig.p("bin"),
        "tapectl-no-discover",
        &format!(
            "case \"$*\" in *'unit discover'*) echo 'stand-in: discover refused' >&2; exit 1 ;; esac\n\
             exec '{}' \"$@\"",
            env!("CARGO_BIN_EXE_tapectl")
        ),
    );
    let profile = rig.profile(
        "p.profile",
        &format!("TENANT=alice\nUNIT_PATH='{}'\n", data.display()),
    );
    let o = rig
        .command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "11",
            "--to",
            "11",
            "--tapectl",
            rig.p("bin/tapectl-no-discover").to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .expect("spawn first-run.sh");
    let out = ok(&o);
    assert!(
        out.contains("already carries a .tapectl-unit.toml — adopting it"),
        "the adopt branch ran: {out}"
    );
    assert!(
        out.contains(&format!(
            "(unit discover did not adopt every folder: its error lines above say which and why; it scans watch_roots in {}/config.toml)",
            home.display()
        )),
        "the note names the config: {out}"
    );
}

/// `PATH` with a `sudo` that stands in for the service-user mode: it records
/// every call in `calls`, runs `sudo -u USER -H CMD…` as `CMD…` (so `as_svc`,
/// `tc` and `svc_test` run as the test account), runs the read-only and
/// rig-local `test`, `stat`, `getfacl`, `install`, `chmod` and `tee` itself,
/// and answers everything else (`usermod`, `groupadd`, `setfacl`, `setpriv`,
/// …) with success and no effect, so nothing reaches the host.
fn service_sudo_stub_path(rig: &Rig) -> String {
    let calls = rig.p("calls");
    stub(
        &rig.p("bin"),
        "sudo",
        &format!(
            "echo \"sudo $*\" >> {}\n\
             if [ \"$1\" = -u ]; then shift 3; exec \"$@\"; fi\n\
             case \"$1\" in test|stat|getfacl|install|chmod|tee) exec \"$@\" ;; esac\n\
             exit 0",
            calls.display()
        ),
    );
    format!(
        "{}:{}",
        rig.p("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// The name of the account the test runs as.
fn own_account() -> String {
    nix::unistd::User::from_uid(nix::unistd::geteuid())
        .unwrap()
        .unwrap()
        .name
}

/// The rig's run of first-run.sh in the service-user mode, for an account
/// (`fr-svc`) that is not the test's own: as [`Rig::command`] without
/// `--no-service-user`, and with `USER` the test's own account, which the
/// ops-group check looks up (`getent passwd`, `id -u`). Only with
/// [`service_sudo_stub_path`] on `PATH`.
fn service_command(rig: &Rig, args: &[&str]) -> Command {
    let mut c = Command::new("bash");
    c.arg(script())
        .args(["--user", "fr-svc", "--work-dir"])
        .arg(rig.p("work"))
        .args(args)
        .env("HOME", rig.p("h"))
        .env("USER", own_account())
        .env("XDG_STATE_HOME", rig.p("state"))
        .env("TAPECTL_HOME_POINTER", rig.p("home-pointer"))
        .env_remove("TAPECTL_HOME")
        .env_remove("TAPECTL_LOCAL_PROFILE")
        .env_remove("XDG_CACHE_HOME")
        .stdin(std::process::Stdio::null());
    c
}

/// `config get KEY`'s value in `home`.
fn config_value(rig: &Rig, home: &Path, key: &str) -> serde_json::Value {
    let doc = tapectl_at(rig, home, &["--json", "config", "get", key]);
    serde_json::from_str::<serde_json::Value>(&doc).unwrap()["value"].clone()
}

/// U11 (ADR-0012 item 347, Q14): step 7 sets the profile's `OPS_GROUP` over
/// an `[ops]` table that names another group. Before, it saw `[ops]`,
/// printed "[ops] is already in config.toml" and left the old group, though
/// it had just put both accounts in the profile's. Run in the service-user
/// mode, the only one that sets up an ops group, with the `sudo` stub of
/// [`service_sudo_stub_path`]; the group is this process's own primary
/// group, which exists, and the old one does not (a warning to tapectl, never
/// a failure).
#[test]
fn step_7_sets_the_profiles_ops_group_over_another_groups_ops_table() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let cfg = home.join("config.toml");
    let old = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{old}\n[ops]\ngroup = \"fr-old-ops\"\n")).unwrap();
    assert_eq!(config_value(&rig, &home, "ops.group"), "fr-old-ops");
    let staging = rig.p("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let group = nix::unistd::Group::from_gid(nix::unistd::getegid())
        .unwrap()
        .unwrap()
        .name;
    let profile = rig.profile(
        "p.profile",
        &format!("STAGING_DIR='{}'\nOPS_GROUP='{group}'\n", staging.display()),
    );
    let path = service_sudo_stub_path(&rig);
    let o = service_command(
        &rig,
        &[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "7",
            "--to",
            "7",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            home.to_str().unwrap(),
        ],
    )
    .env("PATH", &path)
    .output()
    .expect("spawn first-run.sh");
    let calls = std::fs::read_to_string(rig.p("calls")).unwrap_or_default();
    let out = ok(&o);
    assert!(
        calls.contains(&format!("sudo usermod -aG {group} fr-svc")),
        "the step put the service user in the profile's group: {calls}"
    );
    assert!(
        !out.contains("[ops] is already in config.toml"),
        "the old group was kept: {out}"
    );
    assert_eq!(config_value(&rig, &home, "ops.group"), group.as_str());
}

/// U11 (ADR-0012 item 347, Q14): step 11 adopts a directory that already
/// carries a `.tapectl-unit.toml` by adding it to `discovery.watch_roots`,
/// on a config.toml with no `watch_roots` line too (a hand-written or
/// restored one). Before, a `sed` that matched only an existing
/// `watch_roots = []` line exited 0 with no match, said nothing, and `unit
/// discover` had no root to scan. The dotfile is written by another home's
/// `unit init`, as on the machine this one replaces.
#[test]
fn step_11_adopts_a_registered_directory_on_a_config_with_no_watch_roots_line() {
    let rig = Rig::new();
    let home = initialised_home(&rig);
    let cfg = home.join("config.toml");
    let without: String = std::fs::read_to_string(&cfg)
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with("watch_roots"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&cfg, &without).unwrap();
    assert_eq!(
        config_value(&rig, &home, "discovery.watch_roots"),
        serde_json::json!([])
    );

    let data = rig.p("src/alice-data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("f"), "x").unwrap();
    let before = rig.p("before-home");
    tapectl_at(
        &rig,
        &before,
        &["init", "--operator", "fr-tester", "--no-escrow"],
    );
    tapectl_at(&rig, &before, &["tenant", "add", "alice"]);
    tapectl_at(
        &rig,
        &before,
        &[
            "unit",
            "init",
            "--tenant",
            "alice",
            "--name",
            "alice/data",
            data.to_str().unwrap(),
        ],
    );
    assert!(data.join(".tapectl-unit.toml").exists());

    let profile = rig.profile(
        "p.profile",
        &format!("TENANT=alice\nUNIT_PATH='{}'\n", data.display()),
    );
    let path = sudo_stub_path(&rig);
    let o = rig
        .command(&[
            "--profile",
            profile.to_str().unwrap(),
            "--auto",
            "--from",
            "11",
            "--to",
            "11",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .expect("spawn first-run.sh");
    let out = ok(&o);
    assert!(
        out.contains("already carries a .tapectl-unit.toml — adopting it"),
        "the adopt branch ran: {out}"
    );
    assert_eq!(
        config_value(&rig, &home, "discovery.watch_roots"),
        serde_json::json!([data.display().to_string()])
    );
}

// ---------------------------------------------------------------- step 14's next step, step 5's homes

/// Review14 F3: after a `--profile none` run on a host with a recorded
/// profile, step 14's printed next step must carry `--profile none` too, as
/// `upgrade_child` and the rollback text do: without it, the command it
/// prints is refused by item 187 when run.
#[test]
fn step_14s_next_step_keeps_profile_none() {
    let rig = Rig::new();
    let recorded = rig.profile("p.profile", "LOCATION=shelf\n");
    ok(&rig.run(&["--profile", recorded.to_str().unwrap(), "--to", "0"]));
    assert!(rig.record().exists());
    let path = sudo_stub_path(&rig);
    stub(&rig.p("bin"), "systemctl", "exit 0");
    let rehearsal = rig.p("rehearsal-home");
    let o = rig
        .command(&[
            "--profile",
            "none",
            "--auto",
            "--from",
            "14",
            "--to",
            "14",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--home",
            rehearsal.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .env("TAPECTL_UNIT_DIR", rig.p("units"))
        .output()
        .expect("spawn first-run.sh");
    let out = ok(&o);
    let next: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("first-run.sh") && l.contains("--from 13"))
        .collect();
    assert!(!next.is_empty(), "no next-step command:\n{out}");
    for l in next {
        assert!(
            l.contains("scripts/first-run.sh --profile none --from 13"),
            "{l}"
        );
    }
}

/// [`service_sudo_stub_path`] plus an `id` and a `getent` that say the
/// service account `fr-svc` exists with `home` as its home directory, and ask
/// the real tools about anything else.
fn existing_account_path(rig: &Rig, home: &Path) -> String {
    let path = service_sudo_stub_path(rig);
    stub(
        &rig.p("bin"),
        "id",
        "if [ \"$1\" = fr-svc ]; then echo 'uid=64999(fr-svc) gid=64999(fr-svc) groups=64999(fr-svc)'; exit 0; fi\nexec /usr/bin/id \"$@\"",
    );
    stub(
        &rig.p("bin"),
        "getent",
        &format!(
            "if [ \"$1\" = passwd ] && [ \"$2\" = fr-svc ]; then echo 'fr-svc:x:64999:64999::{}:/usr/sbin/nologin'; exit 0; fi\nexec /usr/bin/getent \"$@\"",
            home.display()
        ),
    );
    path
}

/// Step 5 alone, in the service-user mode, for the existing account of
/// [`existing_account_path`] whose home is `home`, with `profile`'s body.
fn step5_existing(rig: &Rig, home: &Path, profile: &str) -> (Output, String) {
    let path = existing_account_path(rig, home);
    let p = rig.profile("p.profile", profile);
    let o = service_command(
        rig,
        &[
            "--profile",
            p.to_str().unwrap(),
            "--auto",
            "--from",
            "5",
            "--to",
            "5",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
        ],
    )
    .env("PATH", &path)
    .output()
    .expect("spawn first-run.sh");
    let calls = std::fs::read_to_string(rig.p("calls")).unwrap_or_default();
    (o, calls)
}

/// Review14 F4, Q112: an existing service account whose home directory is
/// missing is most likely a home on a filesystem that is not mounted. Step 5
/// made it with `mkdir -p`, on the filesystem below, and the steps after it
/// built a second tapectl home there (a new operator key, a kit of an empty
/// catalog). Now it refuses, naming the remedy, and makes nothing.
#[test]
fn step_5_refuses_an_existing_accounts_missing_home() {
    let rig = Rig::new();
    let home = rig.p("mnt/svc-home");
    let (o, calls) = step5_existing(&rig, &home, "\n");
    let (out, err) = text(&o);
    assert!(!o.status.success(), "{out}\n{err}");
    assert!(err.contains("mounted"), "{err}");
    assert!(
        err.contains(&rig.p("mnt").display().to_string()),
        "names the first missing directory: {err}"
    );
    assert!(!calls.contains("mkdir"), "nothing made: {calls}");
    assert!(!home.exists());
}

/// Review14 F4, Q112: the tapectl home (`TAPECTL_HOME_DIR`) is made with a
/// plain `mkdir`, and only when its parent exists; a missing parent is
/// refused by name ("mounted?") and nothing is made, as staging_ready does
/// for staging (ADR-0012 item 199). The positive control: with the parent
/// there, the home alone is made, never with `-p`.
#[test]
fn step_5_makes_the_tapectl_home_only_under_an_existing_parent() {
    let rig = Rig::new();
    let home = rig.p("svc-home");
    std::fs::create_dir_all(&home).unwrap();
    let thome = rig.p("mnt/tapectl/home");
    let (o, calls) = step5_existing(
        &rig,
        &home,
        &format!(
            "TAPECTL_HOME_DIR={}\n",
            sh_quote(&thome.display().to_string())
        ),
    );
    let (out, err) = text(&o);
    assert!(!o.status.success(), "{out}\n{err}");
    assert!(err.contains("mounted"), "{err}");
    assert!(
        err.contains(&rig.p("mnt").display().to_string()),
        "names the first missing directory: {err}"
    );
    assert!(!calls.contains("mkdir"), "nothing made: {calls}");

    let rig = Rig::new();
    let home = rig.p("svc-home");
    std::fs::create_dir_all(&home).unwrap();
    let thome = rig.p("svc-home/thome");
    let (o, calls) = step5_existing(
        &rig,
        &home,
        &format!(
            "TAPECTL_HOME_DIR={}\n",
            sh_quote(&thome.display().to_string())
        ),
    );
    ok(&o);
    assert!(
        calls.contains(&format!("sudo mkdir -- {}", thome.display())),
        "{calls}"
    );
    assert!(!calls.contains("mkdir -p"), "{calls}");
}

/// Q112's other half: nothing changes on a fresh host. For an account step 5
/// creates (`id` says there is none; the `sudo` stub's `useradd` makes
/// nothing), the new account's home is still made, as before.
#[test]
fn step_5_still_makes_a_new_accounts_home() {
    let rig = Rig::new();
    let home = rig.p("var-lib/fr-svc");
    let path = existing_account_path(&rig, &home);
    stub(
        &rig.p("bin"),
        "id",
        "if [ \"$1\" = fr-svc ]; then exit 1; fi\nexec /usr/bin/id \"$@\"",
    );
    let p = rig.profile("p.profile", "\n");
    let o = service_command(
        &rig,
        &[
            "--profile",
            p.to_str().unwrap(),
            "--auto",
            "--from",
            "5",
            "--to",
            "5",
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
        ],
    )
    .env("PATH", &path)
    .output()
    .expect("spawn first-run.sh");
    ok(&o);
    let calls = std::fs::read_to_string(rig.p("calls")).unwrap_or_default();
    assert!(calls.contains("sudo useradd --system"), "{calls}");
    assert!(
        calls.contains(&format!("sudo mkdir -p {}", home.display())),
        "{calls}"
    );
}
