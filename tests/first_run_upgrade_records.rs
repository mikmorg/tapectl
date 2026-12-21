//! #543's low findings in `scripts/first-run.sh` and `docs/install.md`.
//!
//! The upgrade needs a release tag, an installed binary and a catalog, so most
//! of these read the script's text, as `first_run_refusal_phrases.rs` does (the
//! tape lock is run for real in `script_tape_lock.rs`). The rest is the coordinator's run of
//! `scripts/upgrade-mhvtl.sh` (the report of T5.5 names it).

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The text of upgrade step `n`: from its `uhdr n` line to the next `uhdr`.
fn upgrade_step(script: &str, n: u32) -> String {
    let start = script
        .find(&format!("\nuhdr {n} "))
        .unwrap_or_else(|| panic!("no upgrade step {n}"));
    let rest = &script[start + 1..];
    let end = rest[5..].find("\nuhdr ").map_or(rest.len(), |e| e + 5);
    rest[..end].to_string()
}

#[test]
fn steps_4_and_5_refuse_without_the_records_of_steps_2_and_3() {
    let s = read("scripts/first-run.sh");
    assert!(
        s.contains("\nneed_rollback() {"),
        "need_rollback is not defined"
    );
    for n in [4, 5] {
        assert!(
            upgrade_step(&s, n).contains("need_rollback"),
            "upgrade step {n} does not require step 2's backup and step 3's kept binary"
        );
    }
    // The helper checks both records.
    let f = &s[s.find("\nneed_rollback() {").unwrap()..];
    let f = &f[..f.find("\n}\n").unwrap()];
    assert!(
        f.contains("ustate backup") && f.contains("\"$KEEP\""),
        "{f}"
    );
}

#[test]
fn a_reused_step_2_backup_states_its_age_and_is_not_reused_past_a_bound() {
    let s = read("scripts/first-run.sh");
    let step = upgrade_step(&s, 2);
    assert!(step.contains("TAPECTL_UPGRADE_BACKUP_MAX_AGE"), "{step}");
    assert!(step.contains("stat -c %Y"), "the backup's age is not read");
    assert!(
        step.contains("$U_BACKUP_AGE_TEXT old"),
        "the age is not said"
    );
    assert!(
        step.contains("is not reused, a new one is taken"),
        "a stale backup is still reused"
    );
}

#[test]
fn step_11_says_what_the_backup_service_did() {
    let s = read("scripts/first-run.sh");
    let step = upgrade_step(&s, 11);
    assert!(
        !step.contains("ok \"tapectl-backup.service ran\""),
        "step 11 still reports success whatever the service did"
    );
    assert!(step.contains("-newermt"), "no check for a copy written");
    assert!(
        step.contains("exited 75") && step.contains("wrote NO copy"),
        "exit 75 is not named"
    );
}

#[test]
fn step_7_leaves_the_host_home_pointer_alone_under_home() {
    let s = read("scripts/first-run.sh");
    // home_pointer: under --home only the caller's TAPECTL_HOME_POINTER, never
    // the host's /etc/tapectl/home; without --home the host's is the default.
    let at = s.find("home_pointer() {").expect("home_pointer");
    let body = &s[at..at + s[at..].find("\n}\n").expect("home_pointer's end")];
    let (under_home, otherwise) = body
        .split_once("else")
        .expect("home_pointer has an --home branch and an else");
    assert!(
        under_home.contains("if [ -n \"$HOME_DIR\" ]")
            && under_home.contains("${TAPECTL_HOME_POINTER:-}")
            && !under_home.contains("/etc/tapectl/home"),
        "under --home the pointer falls back to the host's: {body}"
    );
    assert!(
        otherwise.contains("${TAPECTL_HOME_POINTER:-/etc/tapectl/home}"),
        "without --home the host's pointer is the default: {body}"
    );
    // Positive control: the host's path appears in the script at all, so the
    // count below searched something.
    assert!(s.contains("/etc/tapectl/home"));
    // Every place step 7 names the pointer goes through home_pointer.
    assert_eq!(
        s.matches("${TAPECTL_HOME_POINTER:-/etc/tapectl/home}")
            .count(),
        1,
        "a pointer default outside home_pointer"
    );
    // The ops-group block (it writes the pointer) runs only with one.
    let at = s.find("THE OPS GROUP.").expect("the ops-group block");
    let line = s[..at]
        .lines()
        .rev()
        .find(|l| l.starts_with("if [ -n \"$OPS_GROUP\""))
        .expect("the ops-group block's condition");
    assert!(
        line.contains("[ -n \"$(home_pointer)\" ]"),
        "the block that writes the pointer is not guarded by home_pointer: {line}"
    );
    // The stale-pointer removal before init removes only home_pointer's.
    assert!(
        s.contains("_ptr=\"$(home_pointer)\"\n  if [ -n \"$_ptr\" ]"),
        "the stale-pointer removal does not go through home_pointer"
    );
}

#[test]
fn the_rollback_puts_the_old_releases_wrappers_back_too() {
    let s = read("scripts/first-run.sh");
    let step = upgrade_step(&s, 13);
    assert!(
        step.contains("--from 14 --to 14") && step.contains("checkout v%s"),
        "step 13's rollback is the binary alone: {step}"
    );
    let doc = read("docs/install.md");
    let at = doc.find("**Rolling back.**").expect("Rolling back");
    let sec = &doc[at..at + 3500];
    assert!(sec.contains("--from 14 --to 14"), "{sec}");
}

#[test]
fn install_md_agrees_with_tapectl_op_on_volume_init() {
    let wrapper = read("contrib/systemd/tapectl-op.in");
    assert!(
        wrapper.contains("compact-read | init | identify)"),
        "tapectl-op.in no longer lists init as a tape command"
    );
    let doc = read("docs/install.md");
    assert!(doc.contains("`init` and\n`identify`"), "the list");
    assert!(
        !doc.contains("`volume init` is not in the list"),
        "install.md still says volume init is not in tapectl-op's list"
    );
}

// The tape lock's own rules (#543's symlink, #603's directory) are run for real
// in tests/script_tape_lock.rs, against scripts/lib/tape-lock.sh.

/// The text of first-run.sh's (non-upgrade) step `n`: from `hdr n ` to the next `hdr `.
fn first_run_step(script: &str, n: u32) -> String {
    let start = script
        .find(&format!("\nhdr {n} "))
        .unwrap_or_else(|| panic!("no step {n}"));
    let rest = &script[start + 1..];
    let end = rest[5..].find("\nhdr ").map_or(rest.len(), |e| e + 5);
    rest[..end].to_string()
}

/// Round 9 U1 (ADR-0012 item 359): upgrade step 6 re-runs step 14 and says the wrappers
/// are installed, so a declined prompt or a failed installer there must stop the run.
#[test]
fn upgrade_step_6_fails_when_step_14_installed_nothing() {
    let s = read("scripts/first-run.sh");
    let child = &s[s.find("\nupgrade_child() {").unwrap()..];
    let child = &child[..child.find("\n}\n").unwrap()];
    assert!(
        child.contains("FIRST_RUN_UPGRADE_CHILD=1"),
        "upgrade_child does not tell its child it is an upgrade: {child}"
    );
    let step14 = first_run_step(&s, 14);
    let dies = step14
        .lines()
        .filter(|l| l.contains("FIRST_RUN_UPGRADE_CHILD") && l.contains("die "))
        .count();
    assert_eq!(
        dies, 2,
        "step 14 must die under an upgrade on a decline and on a failed install: {step14}"
    );
}

/// Round 9 U3: a kit without the installed binary is stale; under --upgrade step 9
/// regenerates it instead of asking, and step 10's refusal names the answer.
#[test]
fn upgrade_step_9_regenerates_a_kit_without_the_installed_binary() {
    let s = read("scripts/first-run.sh");
    let step9 = first_run_step(&s, 9);
    assert!(
        step9.contains("FIRST_RUN_UPGRADE_CHILD") && step9.contains("tapectl-$_kitv"),
        "step 9 does not look for the installed binary's copy in an existing kit: {step9}"
    );
    assert!(
        upgrade_step(&s, 10).contains("answer y"),
        "step 10's refusal does not name the answer"
    );
}

/// Round 9 U9: the tidy lists a directory as a Heir Kit only when it holds more than
/// COVER.txt, and the mhvtl fixture's old kit then needs a catalog.db.age.
#[test]
fn upgrade_tidy_takes_a_cover_txt_folder_for_a_kit_only_with_the_catalog() {
    let s = read("scripts/first-run.sh");
    let tidy = upgrade_step(&s, 12);
    assert!(
        tidy.contains("catalog.db.age") && tidy.contains("escrow-kit.html"),
        "the tidy lists any COVER.txt folder as a kit: {tidy}"
    );
    let m = read("scripts/upgrade-mhvtl.sh");
    assert!(
        m.contains("old-kit/catalog.db.age"),
        "the mhvtl fixture's old kit has no catalog.db.age"
    );
}

/// A scratch directory for the real runs below, with stubs first on `PATH`
/// (`sudo` records and does nothing, no tapectl is running, no unit is
/// active) and a `tapectl` stub that logs its calls, answers `--version` with
/// 2.4.0, `status` with `{"interrupted": $STUB_INTERRUPTED}` and makes a kit.
struct Real {
    tmp: tempfile::TempDir,
}

impl Real {
    fn new() -> Real {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        for d in ["bin", "h", "state", "work", "home", "backup"] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        let real = Real { tmp };
        let calls = real.p("calls");
        let calls = calls.display();
        for (name, body) in [
            ("sudo", format!("echo \"sudo $*\" >> {calls}\nexit 0")),
            ("pgrep", "exit 1".to_string()),
            ("systemctl", "echo inactive\nexit 3".to_string()),
            (
                "tapectl",
                format!(
                    r#"echo "tapectl $*" >> {calls}
[ "$1" = --home ] && shift 2
for a; do
  case "$a" in
    --version) echo "tapectl 2.4.0 (v2.4.0, 0123abcd)"; exit 0 ;;
    status) [ -n "${{STUB_STATUS+x}}" ] && {{ printf '%s' "$STUB_STATUS"; echo "${{STUB_STATUS_ERR:-}}" >&2; exit "${{STUB_STATUS_EXIT:-0}}"; }}
      echo "{{\"interrupted\": ${{STUB_INTERRUPTED:-[]}}}}"; exit 0 ;;
  esac
done
case "$1 $2" in
  "key escrow-kit") mkdir -p "$3" && echo cover > "$3/COVER.txt" ;;
esac
exit 0"#
                ),
            ),
        ] {
            let path = real.p(&format!("bin/{name}"));
            std::fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        real
    }
    fn p(&self, rel: &str) -> std::path::PathBuf {
        self.tmp.path().join(rel)
    }
    fn calls(&self) -> String {
        std::fs::read_to_string(self.p("calls")).unwrap_or_default()
    }
    /// `bash <script> --no-service-user --auto --work-dir W ARGS`.
    fn run(&self, script: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
        let path = format!(
            "{}:{}",
            self.p("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut c = std::process::Command::new("bash");
        c.arg(script)
            .args(["--no-service-user", "--auto", "--work-dir"])
            .arg(self.p("work"))
            .args(args)
            .env("PATH", path)
            .env("HOME", self.p("h"))
            .env("USER", "fr-tester")
            .env("XDG_STATE_HOME", self.p("state"))
            .env("TAPECTL_HOME_POINTER", self.p("home-pointer"))
            .env_remove("TAPECTL_HOME")
            .env_remove("TAPECTL_LOCAL_PROFILE")
            .env_remove("TAPECTL_UNIT_DIR")
            .env_remove("SSH_CONNECTION")
            .stdin(std::process::Stdio::null());
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().expect("spawn first-run.sh")
    }
}

fn out_err(o: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Review 15 #35 (B9-4): step 9 hands the kit directory's whole tree to the
/// service user and back by a root `chown -R`, so it refuses your home (or a
/// directory above it) and a directory that is not empty and holds no kit,
/// before the kit command runs. Positive control: a new directory is the
/// kit's.
#[test]
fn step_9_refuses_a_kit_directory_it_must_not_chown() {
    let real = Real::new();
    std::fs::create_dir_all(real.p("h/notes")).unwrap();
    std::fs::write(real.p("h/notes/a.txt"), "mine").unwrap();
    std::fs::create_dir_all(real.p("h/locked")).unwrap();
    std::fs::write(real.p("h/locked/secret"), "root's").unwrap();
    /// Gives the locked directory back on the way out, a failed assertion
    /// included, so the scratch directory can be removed.
    struct Unlock(std::path::PathBuf);
    impl Drop for Unlock {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let _unlock = Unlock(real.p("h/locked"));
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(real.p("h/locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/first-run.sh");
    let step9 = |kit: &Path| {
        let tapectl = real.p("bin/tapectl");
        let home = real.p("home");
        real.run(
            &script,
            &[
                "--from",
                "9",
                "--to",
                "9",
                "--home",
                home.to_str().unwrap(),
                "--tapectl",
                tapectl.to_str().unwrap(),
                "--kit-out",
                kit.to_str().unwrap(),
            ],
            &[],
        )
    };
    for (kit, why) in [
        (real.p("h"), "is your home or a directory above it"),
        (
            real.tmp.path().to_path_buf(),
            "is your home or a directory above it",
        ),
        (real.p("h/notes"), "is not empty and holds no Heir Kit"),
        // Review 15 delta w1-setup-1: a directory you cannot list (a
        // root-only one such as /root) is not taken for an empty one.
        (real.p("h/locked"), "you cannot list"),
    ] {
        if kit.ends_with("locked") && std::fs::read_dir(&kit).is_ok() {
            continue; // root lists any directory: nothing to refuse
        }
        let o = step9(&kit);
        let text = out_err(&o);
        assert_eq!(o.status.code(), Some(1), "{kit:?}: {text}");
        assert!(text.contains(why), "{kit:?}: {text}");
        assert!(
            !real.calls().contains("escrow-kit"),
            "{kit:?}: {}",
            real.calls()
        );
    }
    assert_eq!(
        std::fs::read_to_string(real.p("h/notes/a.txt")).unwrap(),
        "mine"
    );
    let o = step9(&real.p("h/heir-kit"));
    assert_eq!(o.status.code(), Some(0), "{}", out_err(&o));
    assert!(real.calls().contains("key escrow-kit"), "{}", real.calls());
}

/// Review 15 #35 (B9-6): `--upgrade`'s preflight asks the installed binary
/// for `status --json` and refuses while a write session is interrupted,
/// naming the volume and `volume resume`, before step 2 backs anything up.
/// Positive control: with none interrupted it goes on to step 2. Run from a
/// scratch checkout of this tree's scripts at an annotated release tag, as
/// the preflight requires.
#[test]
fn upgrade_preflight_refuses_an_interrupted_write_session() {
    let real = Real::new();
    let repo = real.p("repo");
    std::fs::create_dir_all(repo.join("docs/releases")).unwrap();
    let copy = std::process::Command::new("cp")
        .arg("-r")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts"))
        .arg(repo.join("scripts"))
        .status()
        .unwrap();
    assert!(copy.success(), "cp -r scripts");
    std::fs::create_dir_all(repo.join("src/db/migrations")).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"tapectl\"\nversion = \"9.9.9\"\n",
    )
    .unwrap();
    std::fs::write(repo.join("docs/releases/9.9.9.md"), "notes\n").unwrap();
    std::fs::write(repo.join("src/db/migrations/001_baseline.sql"), "-- x\n").unwrap();
    let git = |args: &[&str]| {
        let s = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(s.status.success(), "git {args:?}: {}", out_err(&s));
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "scratch"]);
    git(&["tag", "-a", "v9.9.9", "-m", "v9.9.9"]);
    std::fs::write(real.p("home/tapectl.db"), "").unwrap();
    let tapectl = real.p("bin/tapectl");
    let home = real.p("home");
    let backup = real.p("backup");
    let upgrade = |interrupted: &str| {
        let _ = std::fs::remove_dir_all(real.p("state"));
        real.run(
            &repo.join("scripts/first-run.sh"),
            &[
                "--upgrade",
                "--home",
                home.to_str().unwrap(),
                "--backup-dir",
                backup.to_str().unwrap(),
            ],
            &[
                ("TAPECTL_INSTALL_BIN", tapectl.to_str().unwrap()),
                ("STUB_INTERRUPTED", interrupted),
            ],
        )
    };
    let o = upgrade("[\"L6-0003\"]");
    let text = out_err(&o);
    assert_eq!(o.status.code(), Some(1), "{text}");
    assert!(
        text.contains("a write session is interrupted on L6-0003"),
        "{text}"
    );
    assert!(text.contains("volume resume <label>"), "{text}");
    assert!(!text.contains("Upgrade step 2"), "{text}");
    assert!(!real.calls().contains("db backup"), "{}", real.calls());

    let o = upgrade("[]");
    let text = out_err(&o);
    assert!(!text.contains("is interrupted"), "{text}");
    assert!(text.contains("Upgrade step 2"), "{text}");

    // Review 15 delta w1-setup-3: the preflight fails closed. A status that
    // could not tell (`interrupted` null: the catalog busy, exit 75, or
    // unreadable, exit 2) or an answer that is not JSON refuses, naming why,
    // before step 2; it never goes on silently.
    let refused = |status: &str, exit: &str, err: &str, why: &[&str]| {
        let _ = std::fs::remove_file(real.p("calls"));
        let _ = std::fs::remove_dir_all(real.p("state"));
        let o = real.run(
            &repo.join("scripts/first-run.sh"),
            &[
                "--upgrade",
                "--home",
                home.to_str().unwrap(),
                "--backup-dir",
                backup.to_str().unwrap(),
            ],
            &[
                ("TAPECTL_INSTALL_BIN", tapectl.to_str().unwrap()),
                ("STUB_STATUS", status),
                ("STUB_STATUS_EXIT", exit),
                ("STUB_STATUS_ERR", err),
            ],
        );
        let text = out_err(&o);
        assert_eq!(o.status.code(), Some(1), "{status}: {text}");
        for w in why {
            assert!(text.contains(w), "{status}: {w:?} in {text}");
        }
        assert!(!text.contains("Upgrade step 2"), "{status}: {text}");
        assert!(!real.calls().contains("db backup"), "{}", real.calls());
    };
    refused(
        r#"{"interrupted": null, "error": "opening the catalog: database is locked", "exit_code": 75}"#,
        "75",
        "",
        &["busy", "database is locked", "when the timer is done"],
    );
    refused(
        r#"{"interrupted": null, "error": "opening the catalog: file is not a database", "exit_code": 2}"#,
        "2",
        "",
        &["could not tell", "file is not a database"],
    );
    refused(
        "",
        "70",
        "error: the config does not load",
        &["could not read", "the config does not load"],
    );
}
