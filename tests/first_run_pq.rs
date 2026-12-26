//! `scripts/first-run.sh` for tapectl 2.2.0's post-quantum keys (ADR-0012
//! items 336 and 337), run for real with stubs first on `PATH`: no tape, no
//! account, no sudo (the `sudo` stub only records what it was asked), and
//! `--auto`, so no prompt reads a terminal.
//!
//! - `--upgrade` from an installed 2.0 or 2.1 refuses by name before anything
//!   changes (item 337). The installed binary is a stub reached through
//!   `TAPECTL_INSTALL_BIN`, the seam `scripts/upgrade-mhvtl.sh` uses; a stub
//!   saying 2.2.0 is the positive control.
//! - Step 2 requires `age` and `age-keygen` 1.3.0 or newer, names what it
//!   found, and installs the pinned release when they are older (item 336).

#[path = "common/stub.rs"]
mod stub;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

struct Rig {
    tmp: TempDir,
}

impl Rig {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        for d in ["h", "state", "work", "bin", "inst", "backup", "home"] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        let rig = Rig { tmp };
        // Every stub logs its call; none reaches the host.
        let calls = rig.p("calls");
        let calls = calls.display();
        for (name, body) in [
            ("sudo", format!("echo \"sudo $*\" >> {calls}\nexit 0")),
            ("curl", format!("echo \"curl $*\" >> {calls}\nexit 22")),
            // Other sessions on the host may run tapectl as this user.
            ("pgrep", "exit 1".to_string()),
            ("systemctl", "echo inactive\nexit 3".to_string()),
            ("mt", "exit 0".to_string()),
            ("sg_read_attr", "exit 0".to_string()),
            ("sg_logs", "exit 0".to_string()),
            ("sg_raw", "exit 0".to_string()),
            ("sg_modes", "exit 0".to_string()),
            ("sg_wr_mode", "exit 0".to_string()),
            ("lsscsi", "exit 0".to_string()),
            // No ACL on a file: step 2's tar ACL proof is skipped, by note.
            ("setfacl", "exit 1".to_string()),
        ] {
            rig.stub(&format!("bin/{name}"), &body);
        }
        rig
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }
    fn stub(&self, rel: &str, body: &str) -> PathBuf {
        let path = self.p(rel);
        stub::executable(&path, &format!("#!/bin/sh\n{body}\n"));
        path
    }
    fn calls(&self) -> String {
        std::fs::read_to_string(self.p("calls")).unwrap_or_default()
    }
    fn run(&self, args: &[&str], install_bin: Option<&Path>) -> Output {
        let mut c = Command::new("bash");
        c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/first-run.sh"))
            .args(["--no-service-user", "--auto", "--work-dir"])
            .arg(self.p("work"))
            .args(args);
        self.spawn(c, install_bin)
    }
    /// The command line `line`, typed on a terminal, its questions answered:
    /// yes, the default, and `words` in turn to "type WORD to proceed".
    fn on_a_terminal(&self, line: &str, words: &[&str]) -> Output {
        let rules = serde_json::json!([
            [r"type \S+ to proceed: $", words],
            [r"\[y/N\] $", ["y"]],
            [r"mint a new one: $", [""]],
            [r"\[[^\]\n]*\]: $", [""]],
        ]);
        let mut c = Command::new("python3");
        c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/first_run_tty.py"))
            .arg(rules.to_string())
            .args(["bash", "-c", line]);
        self.spawn(c, None)
    }
    /// `c` with this rig's environment, from the repository.
    fn spawn(&self, mut c: Command, install_bin: Option<&Path>) -> Output {
        let path = format!(
            "{}:{}",
            self.p("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        c.current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("PATH", path)
            .env("HOME", self.p("h"))
            .env("USER", "fr-tester")
            .env("XDG_STATE_HOME", self.p("state"))
            .env("TAPECTL_HOME_POINTER", self.p("home-pointer"))
            .env_remove("TAPECTL_HOME")
            .env_remove("TAPECTL_LOCAL_PROFILE")
            .env_remove("TAPECTL_INSTALL_BIN")
            .env_remove("TAPECTL_UNIT_DIR")
            .env_remove("XDG_CACHE_HOME")
            .stdin(std::process::Stdio::null());
        if let Some(bin) = install_bin {
            c.env("TAPECTL_INSTALL_BIN", bin);
        }
        c.output().expect("spawn first-run.sh")
    }
    /// `first-run.sh --upgrade` with an installed tapectl that says `version`.
    fn upgrade_from(&self, version: &str) -> (Output, PathBuf, Vec<u8>) {
        let bin = self.stub(
            "inst/tapectl",
            &format!("echo \"tapectl {version} (v{version}, 0123abcd)\""),
        );
        let before = std::fs::read(&bin).unwrap();
        let out = self.run(
            &[
                "--upgrade",
                "--home",
                self.p("home").to_str().unwrap(),
                "--backup-dir",
                self.p("backup").to_str().unwrap(),
            ],
            Some(&bin),
        );
        (out, bin, before)
    }
    /// Every file under `rel`, relative to it.
    fn files(&self, rel: &str) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, root, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.p(rel), &self.p(rel), &mut out);
        out.sort();
        out
    }
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

const REFUSAL_337: &str =
    "there is no upgrade from 2.0 or 2.1 to 2.2.0 or later (ADR-0012 item 337)";

/// Item 337: `--upgrade` from a 2.0 or 2.1 install refuses by name, pointing
/// at the fresh start, before anything changes: no upgrade record, no backup,
/// no kept copy of the old binary, the binary itself untouched, nothing in
/// the home, and no command run through sudo.
#[test]
fn upgrade_from_2_0_or_2_1_is_refused_by_name_before_anything_changes() {
    for version in ["2.0.0", "2.1.0", "2.1.1"] {
        let rig = Rig::new();
        let (o, bin, before) = rig.upgrade_from(version);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(1), "{version}\n{out}\n{err}");
        for required in [
            &format!("the installed tapectl is {version}, and ") as &str,
            REFUSAL_337,
            "its home holds X25519 tenant, operator and escrow keys",
            "The way is a fresh start: a new home made by 2.2.0",
            "Nothing was changed",
        ] {
            assert!(
                err.contains(required),
                "{version}: missing {required:?}\n{err}"
            );
        }
        // The refusal is the upgrade's preflight, not some earlier failure.
        assert!(out.contains("Upgrade step 1 — Preflight"), "{out}");
        let state = rig.files("state");
        assert!(
            state.iter().all(|f| !f.contains("upgrade-")),
            "an upgrade record was written: {state:?}"
        );
        assert_eq!(std::fs::read(&bin).unwrap(), before, "the binary changed");
        assert_eq!(rig.files("inst"), ["tapectl"], "a copy was kept beside it");
        assert!(rig.files("backup").is_empty(), "a backup was taken");
        assert!(rig.files("home").is_empty(), "the home was touched");
        assert_eq!(rig.calls(), "", "a command ran through a stub");
    }
}

/// The positive control: the same run with a 2.2.0 install (and a 1.x one,
/// whose own refusal, pre-2.0.0, comes later, after the checkout is checked)
/// passes the item-337 refusal and stops at a later preflight check. Where it
/// stops depends on the checkout (a tagged HEAD gets further), so only the
/// refusal's absence and a stop are asserted, and that nothing changed.
#[test]
fn upgrade_from_2_2_or_1_x_passes_the_item_337_refusal() {
    for version in ["2.2.0", "1.8.0"] {
        let rig = Rig::new();
        let (o, bin, before) = rig.upgrade_from(version);
        let (out, err) = text(&o);
        assert!(
            !err.contains(REFUSAL_337),
            "{version}: refused as 2.0/2.1\n{err}"
        );
        assert!(!err.contains("X25519"), "{version}\n{err}");
        assert!(out.contains("Upgrade step 1 — Preflight"), "{out}");
        assert!(
            !o.status.success(),
            "{version}: an upgrade ran on a stub\n{out}\n{err}"
        );
        assert!(
            err.contains('✗'),
            "{version}: no refusal at all\n{out}\n{err}"
        );
        assert_eq!(std::fs::read(&bin).unwrap(), before);
    }
}

/// Item 336: step 2 names the age it found and, when it is older than 1.3.0,
/// installs the pinned release (here the stub `curl` fails, so the step
/// stops at the download, having tried it). An age-keygen too old beside a
/// new age is refused the same way: the kit's check runs age-keygen.
#[test]
fn step_2_installs_the_pinned_age_when_the_one_found_is_older_than_1_3() {
    for (age, keygen) in [
        ("v1.2.1", "v1.2.1"),
        ("v1.3.2", "v1.2.1"),
        ("(devel)", "v1.3.2"),
    ] {
        let rig = Rig::new();
        rig.stub("bin/age", &format!("echo '{age}'"));
        rig.stub("bin/age-keygen", &format!("echo '{keygen}'"));
        let o = rig.run(&["--from", "2", "--to", "2"], None);
        let (out, err) = text(&o);
        let bin = rig.p("bin");
        let found = format!(
            "found: age {age} at {}/age, age-keygen {keygen} at {}/age-keygen",
            bin.display(),
            bin.display()
        );
        assert!(
            out.contains(&found),
            "{age}/{keygen}: {found:?} not said\n{out}\n{err}"
        );
        assert!(
            rig.calls().contains("curl -fsSL -o")
                && rig.calls().contains("age-v1.3.2-linux-amd64.tar.gz"),
            "{age}/{keygen}: the pinned release was not fetched: {}",
            rig.calls()
        );
        assert_eq!(o.status.code(), Some(1), "{out}\n{err}");
        assert!(err.contains("download failed"), "{err}");
    }
}

/// The positive control: an age and age-keygen at 1.3.0 or newer pass, named,
/// and nothing is fetched. (Whether the step goes on to pass depends on the
/// host's tar, which this test does not judge.)
#[test]
fn step_2_takes_an_age_of_1_3_or_newer_and_names_it() {
    for v in ["v1.3.0", "v1.3.2", "v1.10.0"] {
        let rig = Rig::new();
        rig.stub("bin/age", &format!("echo '{v}'"));
        rig.stub("bin/age-keygen", &format!("echo '{v}'"));
        let o = rig.run(&["--from", "2", "--to", "2"], None);
        let (out, err) = text(&o);
        let bin = rig.p("bin");
        let ok = format!(
            "age: age {v} at {}/age, age-keygen {v} at {}/age-keygen",
            bin.display(),
            bin.display()
        );
        assert!(out.contains(&ok), "{v}: {ok:?} not said\n{out}\n{err}");
        assert!(!out.contains("found: age"), "{v}: taken for too old\n{out}");
        assert!(
            !rig.calls().contains("curl"),
            "{v}: fetched: {}",
            rig.calls()
        );
    }
}

/// Review 2 of r31-a, S1: the stop is remembered. Ctrl-C at the question (a
/// dropped terminal is the same to the script), then a plain re-run: the home
/// is there, so nothing is minted, and the question comes again before
/// anything goes on. Answered, the next run asks nothing. Under `--auto`,
/// which cannot ask, the re-run stops and names the run without it.
#[test]
fn step_7_asks_for_written_again_after_an_interrupted_run() {
    const ASKED: &str = "type written to proceed: ";
    let rig = Rig::new();
    let step7 = format!(
        "scripts/first-run.sh --no-service-user --work-dir {} --from 7 --to 7 --home {} \
         --tapectl {} --staging {}",
        rig.p("work").display(),
        rig.p("home/a").display(),
        env!("CARGO_BIN_EXE_tapectl"),
        rig.p("work").display(),
    );
    let o = rig.on_a_terminal(&step7, &["\u{3}"]);
    let out = redacted(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("<SECRET>"), "{out}");
    assert_eq!(out.matches(ASKED).count(), 1, "{out}");
    assert!(!out.contains("$ tc config check"), "{out}");
    assert!(rig.p("home/a/tapectl.db").exists(), "the home was made");

    // Unattended, nobody can be asked: a stop, and the command to go on
    // with, which is the plain re-run.
    let o = rig.on_a_terminal(&format!("{step7} --auto"), &["no"]);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(!out.contains(ASKED), "{out}");
    assert!(!out.contains("$ tc config check"), "{out}");
    let stop = &out[out.find("--auto cannot ask").expect("the stop")..];
    let named = stop.split('`').nth(1).expect("the command it names");
    let words = |line: &str| {
        let mut w: Vec<String> = line.split_whitespace().map(String::from).collect();
        w.sort();
        w
    };
    assert_eq!(words(named), words(&step7), "{stop}");

    let o = rig.on_a_terminal(named, &["", "written"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("already initialised"), "{out}");
    assert!(!out.contains("<SECRET>"), "a second secret: {out}");
    let asked: Vec<usize> = out.match_indices(ASKED).map(|(at, _)| at).collect();
    assert_eq!(
        asked.len(),
        2,
        "asked again, and Enter is not the word: {out}"
    );
    let next = out.find("$ tc config check").expect("the step goes on");
    assert!(asked[1] < next, "{out}");

    let o = rig.on_a_terminal(&step7, &["written"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{out}");
    assert!(!out.contains(ASKED), "asked once it was answered: {out}");
}

/// Review 18 K1: a run that starts after step 7, or an `--upgrade`, does not
/// walk past a secret nobody confirmed: the question comes before anything
/// else, `--auto` stops, and once answered it is not asked again. Refused five
/// times, the home may be set aside only while its catalog has no write.
#[test]
fn a_run_that_skips_step_7_asks_for_written_first() {
    const ASKED: &str = "type written to proceed: ";
    const NO: &[&str] = &["no"; 5];
    let rig = Rig::new();
    let home = rig.p("home/a");
    let line = |from: &str| {
        format!(
            "scripts/first-run.sh --no-service-user --work-dir {} --from {from} --home {} \
             --tapectl {} --staging {}",
            rig.p("work").display(),
            home.display(),
            env!("CARGO_BIN_EXE_tapectl"),
            rig.p("work").display(),
        )
    };
    let o = rig.on_a_terminal(&line("7 --to 7"), &["\u{3}"]);
    assert!(redacted(&o).contains("<SECRET>"), "{}", redacted(&o));
    let mark = rig.p("state/tapectl/escrow-not-confirmed");
    assert!(mark.exists());
    let step10 = line("10 --to 10 --location shelf");

    // Nobody to ask: a stop, naming this run without `--auto`.
    let o = rig.on_a_terminal(&format!("{step10} --auto"), &["no"]);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(!out.contains("== Step"), "{out}");
    let stop = &out[out.find("--auto cannot ask").expect("the stop")..];
    let named = stop.split('`').nth(1).expect("the command it names");
    assert!(
        named.contains("--from 10 ") && !named.contains("--auto"),
        "{stop}"
    );
    let bin = rig.stub("inst/tapectl", "echo 'tapectl 2.4.0 (v2.4.0, 0123abcd)'");
    let upgrade = ["--upgrade", "--home", home.to_str().unwrap()];
    let o = rig.run(&upgrade, Some(&bin));
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}{err}");
    assert!(
        err.contains("--auto cannot ask") && !out.contains("== Upgrade step"),
        "{out}{err}"
    );

    // Not on paper. Nothing written: the home may go. A write in the
    // catalog: it may not, and what still opens those tapes is said.
    let o = rig.on_a_terminal(&step10, NO);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(
        out.contains("nothing is written to it yet, so move the home aside")
            && out.contains("`mv "),
        "{out}"
    );
    assert!(!out.contains("== Step"), "{out}");
    let written = |sql: &str| {
        let conn = rusqlite::Connection::open(home.join("tapectl.db")).unwrap();
        conn.execute_batch(&format!("PRAGMA foreign_keys = OFF; {sql}"))
            .unwrap();
    };
    written(
        "INSERT INTO writes (id, stage_set_id, snapshot_id, volume_id, status)
              VALUES (1, 1, 1, 1, 'completed')",
    );
    let o = rig.on_a_terminal(&step10, NO);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(
        !out.contains("nothing is written") && !out.contains("`mv "),
        "{out}"
    );
    for part in [
        "its catalog records writes to tape",
        "open with the key files in",
        "do not delete this home",
    ] {
        assert!(out.contains(part), "{part}: {out}");
    }
    written("DELETE FROM writes");
    assert!(mark.exists(), "still not confirmed");

    // Answered, before the first step; and then never again.
    let o = rig.on_a_terminal(&step10, &["", "written"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{out}");
    let asked = out.rfind(ASKED).expect("asked");
    assert!(asked < out.find("== Step 1 ").expect("the steps"), "{out}");
    let o = rig.on_a_terminal(&step10, &["no"]);
    let out = redacted(&o);
    assert!(o.status.success() && !out.contains(ASKED), "{out}");
}

/// An `init` that refuses has minted nothing, so it leaves no "not confirmed"
/// mark: followed as its words say (the backup imported), the re-run finds the
/// home initialised and goes on, with no question about a secret that never
/// was, and no advice to set the archive's home aside. An `init` that failed
/// after it made the catalog may have printed one: the mark stays.
#[test]
fn step_7_forgets_the_escrow_question_of_an_init_that_made_nothing() {
    let rig = Rig::new();
    let step7 = |tapectl: &str| {
        format!(
            "scripts/first-run.sh --no-service-user --work-dir {} --from 7 --to 7 --home {} \
             --tapectl {tapectl} --staging {}",
            rig.p("work").display(),
            rig.p("home/a").display(),
            rig.p("work").display(),
        )
    };
    let real = env!("CARGO_BIN_EXE_tapectl");
    let mark = rig.p("state/tapectl/escrow-not-confirmed");
    let tapectl = |args: &[&str]| {
        let mut c = Command::new(real);
        c.arg("--home").arg(rig.p("home/a")).args(args);
        let o = rig.spawn(c, None);
        assert!(o.status.success(), "{args:?}: {:?}", text(&o));
    };
    // The archive's home, its backup, and then its catalog lost.
    tapectl(&["init", "--operator", "fr-tester"]);
    let backup = rig.p("backup.db");
    tapectl(&["db", "backup", backup.to_str().unwrap()]);
    for file in ["tapectl.db", "tapectl.db-wal", "tapectl.db-shm"] {
        let _ = std::fs::remove_file(rig.p("home/a").join(file));
    }

    let o = rig.on_a_terminal(&step7(real), &["no"]);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(
        out.contains("db import") && out.contains("init did not finish"),
        "init's own refusal, and the stop: {out}"
    );
    assert!(!out.contains("<SECRET>"), "{out}");
    assert!(!mark.exists(), "nothing was minted: {out}");

    tapectl(&["--yes", "db", "import", backup.to_str().unwrap()]);
    let o = rig.on_a_terminal(&step7(real), &["no"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("already initialised"), "{out}");
    assert!(
        !out.contains("An earlier run minted") && !out.contains("move the home aside"),
        "{out}"
    );

    // The control: a catalog made, then a failure.
    std::fs::remove_dir_all(rig.p("home/a")).unwrap();
    let failing = rig.stub(
        "inst/tapectl",
        &format!(
            "case \"$*\" in *' init '*) mkdir -p {home} && : > {home}/tapectl.db; exit 1;; esac\n\
             exec {real} \"$@\"",
            home = rig.p("home/a").display()
        ),
    );
    let o = rig.on_a_terminal(&step7(failing.to_str().unwrap()), &["no"]);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(mark.exists(), "the secret may have been printed: {out}");
}

/// Item 337: step 7 refuses an X25519 escrow public key (ESCROW_PUBLIC_KEY,
/// `--escrow-public-key`) with the binary's own refusal, from init's dry run,
/// before the paper is asked for and before anything is created. A
/// post-quantum key passes the same dry run: the positive control.
#[test]
fn step_7_refuses_an_x25519_escrow_public_key_before_the_paper() {
    const X25519: &str = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";
    let pq = tapectl::crypto::keys::generate_keypair().public_key;
    for (key, refused) in [(X25519.to_string(), true), (pq, false)] {
        let rig = Rig::new();
        let home = rig.p("home/t");
        let o = rig.run(
            &[
                "--from",
                "7",
                "--to",
                "7",
                "--home",
                home.to_str().unwrap(),
                "--tapectl",
                env!("CARGO_BIN_EXE_tapectl"),
                "--staging",
                rig.p("work").to_str().unwrap(),
                "--escrow-public-key",
                &key,
            ],
            None,
        );
        let (out, err) = text(&o);
        let all = format!("{out}\n{err}");
        assert!(
            out.contains("--dry-run init --operator"),
            "no dry run\n{all}"
        );
        if refused {
            assert_eq!(o.status.code(), Some(1), "{all}");
            for required in [
                "is an X25519 recipient",
                "tapectl 2.2.0 writes only to post-quantum (mlkem768x25519) recipients",
                "init refuses the escrow public key age1ql3z",
                "tapectl 2.2.0 adopts only post-quantum keys, ADR-0012 items 336 and 337",
                "nothing was created",
            ] {
                assert!(all.contains(required), "missing {required:?}\n{all}");
            }
            assert!(
                !out.contains("PAPER READY"),
                "the paper was asked for\n{all}"
            );
            assert!(!home.join("tapectl.db").exists(), "a home was made");
        } else {
            assert!(!all.contains("X25519"), "{all}");
            assert!(
                out.contains("PAPER READY"),
                "the dry run refused a PQ key\n{all}"
            );
            assert!(home.join("tapectl.db").exists(), "init did not run\n{all}");
        }
    }
}

/// `out`'s text, with each secret key in it replaced.
fn redacted(o: &Output) -> String {
    let (out, _) = text(o);
    out.lines()
        .map(|l| match l.find("AGE-SECRET-KEY") {
            Some(at) => format!("{}<SECRET>\n", &l[..at]),
            None => format!("{l}\n"),
        })
        .collect()
}

/// FR-2: once step 7 has printed a minted escrow secret, nothing more is
/// asked or run until the operator types that it is on paper. Never typed,
/// the step stops, and both ways on that it names are followed: the home
/// kept, when the secret is on paper after all, and a new home with a new
/// escrow when it is not. Under `--auto`, `--mint-escrow` was the consent
/// (ADR-0012 item 188) and nothing waits.
#[test]
fn step_7_stops_after_the_escrow_secret_until_it_is_on_paper() {
    const ASKED: &str = "type written to proceed: ";
    let rig = Rig::new();
    let step7 = |home: &str| {
        format!(
            "scripts/first-run.sh --no-service-user --work-dir {} --from 7 --to 7 --home {} \
             --tapectl {} --staging {}",
            rig.p("work").display(),
            rig.p(home).display(),
            env!("CARGO_BIN_EXE_tapectl"),
            rig.p("work").display(),
        )
    };
    let o = rig.on_a_terminal(&step7("home/a"), &["", "y", "written"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{out}");
    let secret = out.find("<SECRET>").expect("the secret is printed");
    let asked: Vec<usize> = out.match_indices(ASKED).map(|(at, _)| at).collect();
    assert_eq!(asked.len(), 3, "Enter and y are not the word: {out}");
    let next = out.find("$ tc config check").expect("the step goes on");
    assert!(secret < asked[0] && asked[2] < next, "{out}");
    assert!(out[secret..].contains("shown this once"), "{out}");
    assert!(
        out[secret..].contains("stored nowhere on this machine"),
        "{out}"
    );

    // Never typed.
    let o = rig.on_a_terminal(&step7("home/b"), &["no"]);
    let out = redacted(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(!out.contains("$ tc config check"), "{out}");
    let stop = &out[out.find("was not confirmed").expect("the stop")..];
    let named: Vec<&str> = stop.split('`').skip(1).step_by(2).collect();
    assert_eq!(named.len(), 3, "{stop}");
    let escrow = |home: &str| {
        std::fs::read_to_string(rig.p(home).join("keys/fr-tester-escrow.age.pub")).unwrap()
    };
    for rerun in [named[0], named[2]] {
        assert!(
            rerun.contains(&format!("--staging {}", rig.p("work").display())),
            "a flag of the run is dropped: {rerun}"
        );
    }
    let first = escrow("home/b");
    let o = rig.on_a_terminal(named[0], &["written"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{}: {out}", named[0]);
    assert!(!out.contains("<SECRET>"), "{out}");
    assert_eq!(escrow("home/b"), first);
    let o = rig.on_a_terminal(&format!("{} && {}", named[1], named[2]), &["written"]);
    let out = redacted(&o);
    assert!(o.status.success(), "{} && {}: {out}", named[1], named[2]);
    assert!(out.contains("<SECRET>"), "{out}");
    assert_ne!(escrow("home/b"), first, "a new escrow");
    assert_eq!(escrow("home/b-unused"), first, "the old home is kept");

    // Unattended.
    let home = rig.p("home/c");
    let o = rig.run(
        &[
            "--mint-escrow",
            "--from",
            "7",
            "--to",
            "7",
            "--home",
            home.to_str().unwrap(),
            "--tapectl",
            env!("CARGO_BIN_EXE_tapectl"),
            "--staging",
            rig.p("work").to_str().unwrap(),
        ],
        None,
    );
    let out = redacted(&o);
    assert!(o.status.success(), "{out}");
    assert!(!out.contains(ASKED), "{out}");
    assert!(out.contains("--auto does not wait for it"), "{out}");
}
