//! `tapectl setup` (ADR-0012 items 227, 229, 231), run as the binary against
//! a throwaway home, a throwaway user unit directory and no drive: the drive
//! is declared by a path that does not exist and its generation, as `drive
//! add` takes a drive not attached now. Group membership comes through
//! `TAPECTL_TEST_SETUP_GROUPS` and the drive listing through
//! `TAPECTL_TEST_SETUP_BY_ID_DIR`, so nothing depends on the test machine.

#[path = "common/stub.rs"]
mod stub;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

/// One throwaway world: the account's home, the tapectl home inside it, a
/// collection folder of two units, a backup directory, the unit directory
/// and an empty drive listing.
struct World {
    root: TempDir,
}

impl World {
    fn new() -> World {
        let root = TempDir::new().unwrap();
        for unit in ["2019-italy", "2020-garden"] {
            let dir = root.path().join("media/photos").join(unit);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.txt"), unit).unwrap();
        }
        std::fs::create_dir_all(root.path().join("user")).unwrap();
        std::fs::create_dir_all(root.path().join("by-id")).unwrap();
        std::fs::create_dir_all(root.path().join("backups")).unwrap();
        World { root }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn home(&self) -> PathBuf {
        self.p("archive")
    }

    fn units(&self) -> PathBuf {
        self.p("units")
    }

    /// `tapectl --home <home> ARGS`, stdin closed (not a terminal).
    fn tapectl(&self, args: &[&str]) -> Output {
        self.tapectl_at(&self.home(), args)
    }

    /// The same, for another home in the same account.
    fn tapectl_at(&self, home: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .arg("--home")
            .arg(home)
            .args(args)
            .env("HOME", self.p("user"))
            .env("USER", "friend")
            .env_remove("TAPECTL_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("TAPECTL_SETUP_UNIT_DIR", self.units())
            .env("TAPECTL_TEST_SETUP_GROUPS", "friend,users")
            .env("TAPECTL_TEST_SETUP_BY_ID_DIR", self.p("by-id"))
            .stdin(Stdio::null())
            .output()
            .expect("spawn tapectl")
    }

    /// `setup --yes` with every answer that has no default, minting the
    /// escrow identity (item 320: under --yes, only when asked to).
    fn setup_args(&self) -> Vec<String> {
        vec![
            "setup".into(),
            "--yes".into(),
            "--mint-escrow".into(),
            "--staging".into(),
            self.p("staging").display().to_string(),
            "--device".into(),
            "/dev/nonexistent-nst".into(),
            "--generation".into(),
            "LTO-6".into(),
            "--collection-root".into(),
            self.p("media/photos").display().to_string(),
            "--backup-dir".into(),
            self.p("backups").display().to_string(),
        ]
    }

    fn setup(&self, extra: &[&str]) -> Output {
        let mut args = self.setup_args();
        args.extend(extra.iter().map(|s| s.to_string()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.tapectl(&args)
    }

    /// What `systemctl --user enable` leaves in the unit directory: a link
    /// to each timer in `timers.target.wants`.
    fn turn_timers_on(&self, timers: &[&str]) {
        let wants = self.units().join("timers.target.wants");
        std::fs::create_dir_all(&wants).unwrap();
        for t in timers {
            std::os::unix::fs::symlink(self.units().join(t), wants.join(t)).unwrap();
        }
    }

    /// Every path under the world, with its bytes (directories empty).
    fn tree(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let path = e.unwrap().path();
                if path.is_dir() {
                    out.insert(path.clone(), Vec::new());
                    walk(&path, out);
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.root.path(), &mut out);
        out
    }
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn assert_ok(out: &Output, what: &str) -> (String, String) {
    let (stdout, stderr) = text(out);
    assert!(
        out.status.success(),
        "{what} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    (stdout, stderr)
}

/// `--yes` with the answers that have no default finishes: a home `config
/// check` passes, two locations, the collection with its units registered,
/// the four unit files running this tapectl as the user, the root block
/// naming `usermod` for an account outside the drive's group, and the
/// escrow secret shown once, as `init` shows it, and stored nowhere.
#[test]
fn yes_with_the_needed_flags_finishes_a_working_home() {
    let w = World::new();
    let (stdout, stderr) = assert_ok(&w.setup(&[]), "setup --yes");

    // A13 (ADR-0012 item 347 Q27): a test hook that is set says so, once
    // each, so a stray export on a real host is never silent.
    for hook in ["TAPECTL_TEST_SETUP_GROUPS", "TAPECTL_TEST_SETUP_BY_ID_DIR"] {
        assert_eq!(
            stderr
                .lines()
                .filter(|l| l.contains("test hook") && l.contains(hook))
                .count(),
            1,
            "{hook}: {stderr}"
        );
    }

    // config check passes on the home it left.
    assert_ok(&w.tapectl(&["config", "check"]), "config check");
    assert!(stdout.contains("config check: ok"), "{stdout}");

    // Two locations, home and offsite.
    let (locations, _) = assert_ok(&w.tapectl(&["--json", "location", "list"]), "location list");
    let locations: serde_json::Value = serde_json::from_str(&locations).unwrap();
    let names: Vec<&str> = locations
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{locations}");
    assert!(
        names.contains(&"home") && names.contains(&"offsite"),
        "{names:?}"
    );

    // The collection, named for its folder, and its two units registered.
    let config = std::fs::read_to_string(w.home().join("config.toml")).unwrap();
    assert!(config.contains("name = \"photos\""), "{config}");
    assert!(config.contains("[[backends.lto]]"), "{config}");
    assert!(
        config.contains(&format!("directory = \"{}\"", w.p("staging").display())),
        "{config}"
    );
    let (units, _) = assert_ok(&w.tapectl(&["--json", "unit", "list"]), "unit list");
    for unit in ["photos/2019-italy", "photos/2020-garden"] {
        assert!(units.contains(unit), "{unit} not registered: {units}");
    }

    // The unit files: this tapectl, as the user, into the backup directory.
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_tapectl")).unwrap();
    let backup = std::fs::read_to_string(w.units().join("tapectl-backup.service")).unwrap();
    assert!(
        backup.contains(&format!(
            "ExecStart={} db backup {} --keep 14\n",
            exe.display(),
            w.p("backups").display()
        )),
        "{backup}"
    );
    assert!(
        backup.contains(&format!(
            "Environment=TAPECTL_HOME={}\n",
            w.home().display()
        )),
        "{backup}"
    );
    let audit = std::fs::read_to_string(w.units().join("tapectl-audit.service")).unwrap();
    assert!(
        audit.contains(&format!("ExecStart={} audit\n", exe.display())),
        "{audit}"
    );
    for timer in ["tapectl-backup.timer", "tapectl-audit.timer"] {
        let t = std::fs::read_to_string(w.units().join(timer)).unwrap();
        assert!(
            t.contains("OnCalendar=") && t.contains("Persistent=true"),
            "{t}"
        );
    }
    // U10 (ADR-0012 item 347, Q26): the catalog is backed up DAILY, as
    // contrib's timer for the service-user path backs it up (2026-09-24 item
    // 5: a backup after every session), not only on Sunday nights.
    let backup_timer = std::fs::read_to_string(w.units().join("tapectl-backup.timer")).unwrap();
    assert!(
        backup_timer.contains("\nOnCalendar=*-*-* 03:00:00\n"),
        "{backup_timer}"
    );
    assert!(stdout.contains("a daily copy of the catalog"), "{stdout}");
    assert!(
        stdout.contains("systemctl --user daemon-reload && systemctl --user enable --now"),
        "{stdout}"
    );

    // The root block: the account is not in the drive's group.
    assert!(stdout.contains("sudo usermod -aG tape friend"), "{stdout}");

    // The escrow secret is shown once on stderr, as `init` shows it
    // (ADR-0005), and stored nowhere. Positive control: the box and exactly
    // one secret line are there to be found.
    assert!(
        stderr.contains("ESCROW IDENTITY GENERATED -- THIS SECRET IS SHOWN EXACTLY ONCE"),
        "{stderr}"
    );
    // UX-7 (item 339): grouped as the Heir Kit's box, its first row after
    // the prefix and two more under it.
    let lines: Vec<&str> = stderr.lines().map(str::trim).collect();
    let firsts: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i].starts_with("AGE-SECRET-KEY-"))
        .collect();
    assert_eq!(firsts.len(), 1, "{stderr}");
    let escrow_secret: String = lines[firsts[0]..firsts[0] + 3]
        .concat()
        .chars()
        .filter(|c| *c != ' ')
        .collect();
    assert_eq!(escrow_secret.len(), 77, "{escrow_secret}");
    let escrow_secret = escrow_secret.as_str();
    assert!(
        !stdout.contains("AGE-SECRET-KEY-"),
        "a secret key is in stdout"
    );
    // No file under the home, staging, the backups or the unit directory
    // holds it. The only secrets on disk are the tenants' own key files in
    // keys/ (the operator's primary and backup), which `init` writes too.
    let mut tenant_keys = 0;
    for dir in [w.home(), w.p("staging"), w.p("backups"), w.units()] {
        for (path, bytes) in w.tree() {
            if !path.starts_with(&dir) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(escrow_secret),
                "the escrow secret is in {}",
                path.display()
            );
            if text.contains("AGE-SECRET-KEY-") {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                assert!(
                    path.parent() == Some(w.home().join("keys").as_path())
                        && (name.ends_with("-primary.age.key")
                            || name.ends_with("-backup.age.key")),
                    "a secret key outside the tenants' key files: {}",
                    path.display()
                );
                tenant_keys += 1;
            }
        }
    }
    assert_eq!(tenant_keys, 2, "the operator's primary and backup keys");

    // The next commands, in this release's spellings. The run was given
    // --home, so each carries it (review 16 CSD-4): as printed before, a
    // bare `tapectl collection plan` went to ~/.tapectl, found no archive
    // there and offered to start a second one.
    let home = w.home().display().to_string();
    for next in [
        "collection plan".to_string(),
        "collection run photos --label L6-0001 --init --full-confirm --move-to home".to_string(),
        "volume write L6-0002 --init --full-confirm --move-to offsite".to_string(),
        "status".to_string(),
    ] {
        assert!(
            stdout.contains(&format!("    tapectl --home {home} {next}\n")),
            "{next:?} with --home:\n{stdout}"
        );
        assert!(
            !stdout.contains(&format!("    tapectl {next}\n")),
            "{next:?} without --home:\n{stdout}"
        );
    }

    // `status` names its next command the same way, and that command is one
    // the binary takes as printed.
    let (status, _) = assert_ok(&w.tapectl(&["status"]), "status");
    let next: Vec<&str> = status
        .lines()
        .skip_while(|l| *l != "next:")
        .skip(1)
        .collect();
    assert!(!next.is_empty(), "{status}");
    for line in &next {
        assert!(
            line.starts_with(&format!("  tapectl --home {home} ")),
            "{line:?} in:\n{status}"
        );
    }
    // The JSON document's commands are unchanged: a script adds its own home.
    let (json, _) = assert_ok(&w.tapectl(&["--json", "status"]), "status --json");
    assert!(!json.contains("tapectl --home"), "{json}");

    // Positive control: a home named by TAPECTL_HOME needs no flag on the
    // next command, and none is printed.
    let by_env = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("status")
        .env("HOME", w.p("user"))
        .env("TAPECTL_HOME", w.home())
        .stdin(Stdio::null())
        .output()
        .expect("spawn tapectl");
    let (status, _) = assert_ok(&by_env, "status under TAPECTL_HOME");
    assert!(status.contains("next:\n  tapectl "), "{status}");
    assert!(!status.contains("tapectl --home"), "{status}");
}

/// A second run on a finished home changes nothing and says so, and never
/// shows a secret again.
#[test]
fn a_second_run_is_a_no_op_that_says_done() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "the first setup");
    w.turn_timers_on(&["tapectl-backup.timer", "tapectl-audit.timer"]);
    let before = w.tree();
    let (stdout, stderr) = assert_ok(&w.setup(&[]), "the second setup");
    assert!(
        stdout.contains("every step was already done; nothing changed"),
        "{stdout}"
    );
    assert!(!stdout.contains("not turned on"), "{stdout}");
    assert!(stdout.contains("already done: the escrow identity is registered"));
    assert!(!stderr.contains("AGE-SECRET-KEY-"), "{stderr}");
    let after = w.tree();
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        // The catalog's own files move whenever it is opened.
        .filter(|p| !p.to_string_lossy().contains("tapectl.db"))
        .filter(|p| !p.starts_with(w.home().join("logs")))
        .collect();
    assert!(changed.is_empty(), "the second run changed {changed:?}");
}

/// P-4: setup writes the timers' files and turns nothing on. A later run
/// that finds the files says which timer was never turned on, with the
/// command, and does not end "every step was already done".
#[test]
fn a_second_run_says_the_timers_were_never_turned_on() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "the first setup");
    for (on, off) in [
        (None, "tapectl-backup.timer tapectl-audit.timer"),
        (Some("tapectl-backup.timer"), "tapectl-audit.timer"),
    ] {
        if let Some(t) = on {
            w.turn_timers_on(&[t]);
        }
        let (stdout, _) = assert_ok(&w.setup(&[]), "setup again");
        assert!(
            stdout.contains(&format!("systemctl --user enable --now {off}\n")),
            "{off}: {stdout}"
        );
        assert!(
            stdout.contains("not done: timers written and not turned on (step 7)"),
            "{stdout}"
        );
        assert!(!stdout.contains("every step was already done"), "{stdout}");
    }
}

/// `--dry-run` writes nothing: the whole tree is byte for byte the same.
#[test]
fn a_dry_run_writes_nothing() {
    let w = World::new();
    let before = w.tree();
    let mut args = w.setup_args();
    args.retain(|a| a != "--yes");
    args.push("--dry-run".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl(&args), "setup --dry-run");
    assert!(stdout.contains("DRY RUN"), "{stdout}");
    assert!(stdout.contains("would make it"), "{stdout}");
    assert!(stdout.contains("would add drive \"lto6\""), "{stdout}");
    assert_eq!(before, w.tree(), "the dry run changed the tree");
    assert!(!w.home().exists());
}

/// Without a terminal and without `--yes`, setup refuses before anything,
/// naming --yes.
#[test]
fn no_terminal_and_no_yes_refuses_with_the_hint() {
    let w = World::new();
    let before = w.tree();
    let out = w.tapectl(&["setup"]);
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("stdin is not a terminal"), "{stderr}");
    assert!(stderr.contains("--yes"), "{stderr}");
    assert_eq!(before, w.tree());
}

/// Under `--yes` a question with no default is refused, naming its flag; the
/// steps before it stay done and the next run finishes.
#[test]
fn yes_refuses_a_question_without_a_default_and_a_rerun_finishes() {
    let w = World::new();
    let mut args = w.setup_args();
    let at = args.iter().position(|a| a == "--collection-root").unwrap();
    args.drain(at..at + 2);
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = w.tapectl(&args_ref);
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--collection-root DIR"), "{stderr}");
    assert!(w.home().join("tapectl.db").exists());

    let (stdout, _) = assert_ok(&w.setup(&[]), "setup again");
    assert!(stdout.contains("already done: the operator"), "{stdout}");
    assert!(stdout.contains("added collection \"photos\""), "{stdout}");
}

/// `setup_args` without `--mint-escrow`, with `extra` after it.
fn setup_args_without_mint(w: &World, extra: &[&str]) -> Vec<String> {
    let mut args = w.setup_args();
    args.retain(|a| a != "--mint-escrow");
    args.extend(extra.iter().map(|s| s.to_string()));
    args
}

/// The escrow rows in `home`'s catalog.
fn escrow_rows(home: &Path) -> i64 {
    let conn = rusqlite::Connection::open(home.join("tapectl.db")).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM encryption_keys WHERE is_escrow = 1",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

/// Whether `home`'s keys/ holds an escrow public key file.
fn escrow_key_files(home: &Path) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(home.join("keys")) else {
        return Vec::new();
    };
    dir.map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains("escrow"))
        .collect()
}

/// Item 320 (#613): unattended, setup mints the permanent escrow identity
/// only when `--mint-escrow` asks for it, as `first-run.sh --auto` does
/// (item 188). Without it, `--yes` refuses at the keys step, naming the
/// flag and the alternative, and mints nothing: no secret shown, no escrow
/// row, no escrow key file. The run after it, with the flag, mints as before.
#[test]
fn yes_without_mint_escrow_refuses_and_mints_nothing() {
    let w = World::new();
    let args = setup_args_without_mint(&w, &[]);
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = w.tapectl(&args_ref);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(stderr.contains("--mint-escrow"), "{stderr}");
    assert!(stderr.contains("--escrow-public-key"), "{stderr}");
    for out in [&stdout, &stderr] {
        assert!(!out.contains("AGE-SECRET-KEY-"), "{out}");
        assert!(!out.contains("ESCROW IDENTITY GENERATED"), "{out}");
    }
    assert_eq!(escrow_rows(&w.home()), 0, "an escrow row was written");
    assert!(
        escrow_key_files(&w.home()).is_empty(),
        "{:?}",
        escrow_key_files(&w.home())
    );

    // With the flag, the next run mints it, as before.
    let (stdout, stderr) = assert_ok(&w.setup(&[]), "setup --yes --mint-escrow");
    assert!(stderr.contains("AGE-SECRET-KEY-"), "{stderr}");
    assert!(stdout.contains("escrow:   age1"), "{stdout}");
    // This test's stderr is a pipe, which now holds the secret.
    assert!(
        stdout.contains("delete every file that holds it"),
        "{stdout}"
    );
    assert_eq!(escrow_rows(&w.home()), 1);
    assert_eq!(escrow_key_files(&w.home()).len(), 1);
}

/// `--mint-escrow` and `--escrow-public-key` are two answers to one
/// question: clap refuses the pair before anything is made.
#[test]
fn mint_escrow_and_an_adopted_key_conflict() {
    let w = World::new();
    let kp = tapectl::crypto::keys::generate_keypair();
    let out = w.setup(&["--escrow-public-key", &kp.public_key]);
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("cannot be used with"), "{stderr}");
    assert!(!w.home().exists());
}

/// Adopting an escrow public key prints no secret, and under `--yes` needs
/// no `--mint-escrow`.
#[test]
fn an_adopted_escrow_key_prints_no_secret() {
    let w = World::new();
    let kp = tapectl::crypto::keys::generate_keypair();
    let args = setup_args_without_mint(&w, &["--escrow-public-key", &kp.public_key]);
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, stderr) = assert_ok(&w.tapectl(&args_ref), "setup --escrow-public-key");
    assert!(stdout.contains(&format!("adopted the escrow public key {}", kp.public_key)));
    assert!(!stderr.contains("ESCROW IDENTITY GENERATED"), "{stderr}");
    for out in [&stdout, &stderr] {
        assert!(!out.contains("AGE-SECRET-KEY-"), "{out}");
    }
}

/// Item 336: setup takes the escrow public key as the file `age-keygen -y
/// escrow.key > escrow.pub` writes (one `age1pq1…` line and a newline), the
/// form the Heir Kit gives a rebuilt machine, as `init` does.
#[test]
fn an_escrow_public_key_file_as_age_keygen_writes_it_is_adopted() {
    let w = World::new();
    let kp = tapectl::crypto::keys::generate_keypair();
    let dir = TempDir::new().unwrap();
    let pub_file = dir.path().join("escrow.pub");
    std::fs::write(&pub_file, format!("{}\n", kp.public_key)).unwrap();
    let args = setup_args_without_mint(&w, &["--escrow-public-key", pub_file.to_str().unwrap()]);
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl(&args_ref), "setup --escrow-public-key FILE");
    assert!(
        stdout.contains(&format!("adopted the escrow public key {}", kp.public_key)),
        "{stdout}"
    );
    assert_eq!(escrow_rows(&w.home()), 1);
}

/// PQ-3 (ADR-0012 item 339): an X25519 or malformed `--escrow-public-key`
/// is refused before step 1, in the dry run and the real run alike: no
/// home, no drive, no operator key is made first.
#[test]
fn a_bad_escrow_public_key_is_refused_before_anything_is_made() {
    const X25519: &str = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";
    for key in [X25519, "age1pq1notakey"] {
        for dry in [true, false] {
            let w = World::new();
            let before = w.tree();
            let mut args = setup_args_without_mint(&w, &["--escrow-public-key", key]);
            if dry {
                args.retain(|a| a != "--yes");
                args.push("--dry-run".into());
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = w.tapectl(&args);
            let (stdout, stderr) = text(&out);
            assert!(
                !out.status.success(),
                "{key} dry={dry}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(stderr.contains("invalid --escrow-public-key"), "{stderr}");
            assert!(
                !stdout.contains("1. Home"),
                "refused before step 1: {stdout}"
            );
            assert!(!w.home().exists(), "{key} dry={dry}: a home was made");
            assert_eq!(before, w.tree(), "{key} dry={dry}");
        }
    }
}

/// PQ-3: the dry run shows a post-quantum key short, with its
/// FINGERPRINT as the Heir Kit prints it, never the 1,959 characters.
#[test]
fn a_dry_run_shows_the_escrow_key_short_with_its_fingerprint() {
    let w = World::new();
    let kp = tapectl::crypto::keys::generate_keypair();
    let mut args = setup_args_without_mint(&w, &["--escrow-public-key", &kp.public_key]);
    args.retain(|a| a != "--yes");
    args.push("--dry-run".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl(&args), "setup --dry-run --escrow-public-key");
    assert!(!stdout.contains(&kp.public_key), "the whole key: {stdout}");
    let fingerprint = tapectl::crypto::escrow_kit::fingerprint(&kp.public_key);
    assert!(
        stdout.contains(&format!(
            "would adopt the escrow public key {}… (1959 characters, FINGERPRINT {fingerprint})",
            &kp.public_key[..20]
        )),
        "{stdout}"
    );
    assert!(!w.home().exists());
}

/// A world whose home has a `config.toml` with a drive in it (made by
/// `init` and `drive add` in another home) and no catalog: what an operator
/// restores before setting up again.
fn world_with_a_kept_config() -> World {
    let w = World::new();
    let donor = w.p("donor");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .arg("--home")
            .arg(&donor)
            .args(args)
            .env("HOME", w.p("user"))
            .env_remove("TAPECTL_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_ok(&out, &args.join(" "));
    };
    run(&["init", "--no-escrow", "--operator", "friend"]);
    run(&[
        "drive",
        "add",
        "--name",
        "kept-drive",
        "--device-tape",
        "/dev/nonexistent-kept-nst",
        "--generation",
        "LTO-6",
    ]);
    std::fs::create_dir_all(w.home()).unwrap();
    std::fs::copy(donor.join("config.toml"), w.home().join("config.toml")).unwrap();
    w
}

/// Issue #538: `setup` in a home that has a `config.toml` and no catalog
/// keeps the file (its drive is the one setup then finds) and says so. On
/// the parent step 1 wrote the defaults over it.
#[test]
fn setup_keeps_a_config_toml_it_finds() {
    let w = world_with_a_kept_config();
    let (stdout, _) = assert_ok(&w.setup(&[]), "setup --yes");
    let config = std::fs::read_to_string(w.home().join("config.toml")).unwrap();
    assert!(config.contains("kept-drive"), "{config}");
    assert!(
        stdout.contains("already done: drive kept-drive"),
        "the drive in the kept file is the one setup finds: {stdout}"
    );
    assert!(
        stdout.contains("kept the config.toml that was there"),
        "{stdout}"
    );
}

/// Issue #538: its dry run says the file would be kept.
#[test]
fn setup_dry_run_says_it_would_keep_a_config_toml_it_finds() {
    let w = world_with_a_kept_config();
    let mut args = w.setup_args();
    args.retain(|a| a != "--yes");
    args.push("--dry-run".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl(&args), "setup --dry-run");
    assert!(
        stdout.contains("would keep the config.toml there"),
        "{stdout}"
    );
}

/// #599 9-1: a kept `config.toml` that names a collection, and no catalog,
/// is the same recovery; its dry run previews every step and exits 0. On the
/// parent step 6 panicked ("a config means a home", exit 101).
#[test]
fn setup_dry_run_on_a_kept_config_with_a_collection_does_not_panic() {
    let w = world_with_a_kept_config();
    let mut config = std::fs::read_to_string(w.home().join("config.toml")).unwrap();
    config.push_str(&format!(
        "\n[[collections]]\nname = \"photos\"\nroot = \"{}\"\ntenant = \"friend\"\n",
        w.p("media/photos").display()
    ));
    std::fs::write(w.home().join("config.toml"), config).unwrap();
    let mut args = w.setup_args();
    args.retain(|a| a != "--yes");
    args.push("--dry-run".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl(&args), "setup --dry-run");
    assert!(stdout.contains("collection photos"), "{stdout}");
}

/// Review 15 Q5 (UX3-5, ADR-0012 item 365): setup asks for two places "so
/// one copy survives", so it writes them to `[defaults] copies_at`, one copy
/// at each, and audit's `location_presence` holds every unit to them. A dry
/// run says it would; one place writes no target.
#[test]
fn setup_writes_its_two_places_to_copies_at() {
    let w = World::new();
    let mut args = w.setup_args();
    args.retain(|a| a != "--yes");
    args.push("--dry-run".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl(&args), "setup --dry-run");
    assert!(
        stdout.contains("would set defaults.copies_at.home = 1")
            && stdout.contains("would set defaults.copies_at.offsite = 1"),
        "{stdout}"
    );

    assert_ok(&w.setup(&[]), "setup --yes");
    let config = tapectl::config::Config::load(&w.home().join("config.toml")).unwrap();
    let want: BTreeMap<String, i64> = [("home".to_string(), 1), ("offsite".to_string(), 1)]
        .into_iter()
        .collect();
    assert_eq!(config.defaults.copies_at, want);
    assert_eq!(
        config.defaults.min_copies, 2,
        "the copy floor does not move"
    );

    let one = World::new();
    assert_ok(
        &one.setup(&["--location", "vault"]),
        "setup --location vault",
    );
    let config = tapectl::config::Config::load(&one.home().join("config.toml")).unwrap();
    assert!(
        config.defaults.copies_at.is_empty(),
        "one place is no target"
    );
}

/// #599 9-2: one `--location` is one place; the printed copy 2 is not
/// shelved beside copy 1, and setup says a second place is missing.
#[test]
fn one_location_does_not_send_both_copies_to_it() {
    let w = World::new();
    let (stdout, _) = assert_ok(&w.setup(&["--location", "vault"]), "setup --location vault");
    assert!(
        !stdout.contains("L6-0002 --init --full-confirm --move-to vault"),
        "{stdout}"
    );
    assert!(stdout.contains("one place is not two"), "{stdout}");
    assert!(stdout.contains("<SECOND-PLACE>"), "{stdout}");
}

/// SETUP-1 (ADR-0012 item 341): quick-start §3's start over, under another
/// operator, leaves each unit's `.tapectl-unit.toml` naming the first home's
/// tenant, and the sync refuses them all. Setup said "the sync had warnings"
/// and exited 0, with nothing registered. It fails now (exit 2), says what
/// failed and the fix, and points to `collection sync`.
#[test]
fn a_collection_sync_that_fails_fails_setup_and_names_the_fix() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "the first setup");
    std::fs::remove_dir_all(w.home()).unwrap();
    let out = w.setup(&["--operator", "other"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("the sync had warnings"),
        "a failure is not a warning: {stdout}"
    );
    let all = format!("{stdout}\n{stderr}");
    assert!(
        all.contains("names tenant \"friend\", which does not exist"),
        "{all}"
    );
    assert!(all.contains(".tapectl-unit.toml"), "{all}");
    // The home was named by --home, so the commands of the fix carry it
    // (review 16 CSD-4 nit): bare, they would go to another home.
    let home = w.home().display().to_string();
    for fix in ["tenant add NAME", "collection sync", "collection status"] {
        assert!(
            stderr.contains(&format!("`tapectl --home {home} {fix}`")),
            "{fix:?} for this home: {stderr}"
        );
    }
    assert!(!stderr.contains("`tapectl collection sync`"), "{stderr}");
    // Review 15 #22 (G5-1): run again with nothing fixed, setup syncs again
    // and fails the same way, never "already done" with exit 0.
    let again = w.setup(&["--operator", "other"]);
    let (stdout, stderr) = text(&again);
    assert_eq!(
        again.status.code(),
        Some(2),
        "the re-run\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("every step was already done"),
        "the re-run: {stdout}"
    );
    assert!(
        stdout.contains("the last sync refused some of its folders"),
        "the re-run says why it syncs again: {stdout}"
    );
    let all = format!("{stdout}\n{stderr}");
    assert!(
        all.contains("names tenant \"friend\", which does not exist"),
        "the re-run: {all}"
    );
}

/// Review 15 #22 (G5-2): a run that skipped a step names it instead of
/// saying every step was already done. Positive control: a run with nothing
/// skipped still says so.
#[test]
fn a_rerun_names_the_steps_it_did_not_do() {
    let w = World::new();
    assert_ok(&w.setup(&["--no-timers"]), "setup --no-timers");
    let (stdout, _) = assert_ok(&w.setup(&["--no-timers"]), "setup --no-timers again");
    assert!(!stdout.contains("every step was already done"), "{stdout}");
    assert!(
        stdout.contains("setup: nothing changed; not done: timers skipped by --no-timers"),
        "{stdout}"
    );
    let control = World::new();
    assert_ok(&control.setup(&[]), "setup");
    control.turn_timers_on(&["tapectl-backup.timer", "tapectl-audit.timer"]);
    let (stdout, _) = assert_ok(&control.setup(&[]), "setup again");
    assert!(
        stdout.contains("setup: every step was already done; nothing changed"),
        "{stdout}"
    );
}

/// Review 15 #22 (G5-3): on a home with a catalog, a config.toml that does
/// not load is to be fixed, not moved aside: no new default one is ever
/// written there. Positive control: a home with no catalog yet, where step
/// 1 does write a default, still gives the `mv`.
#[test]
fn a_bad_config_on_a_made_home_is_never_to_be_moved_aside() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "setup");
    let config = w.home().join("config.toml");
    let mut text_of = std::fs::read_to_string(&config).unwrap();
    text_of.push_str("\n[no_such_section]\nkey = 1\n");
    std::fs::write(&config, &text_of).unwrap();
    let out = w.setup(&[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("is there already and does not load"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "`tapectl --home {} config check` names each problem",
            w.home().display()
        )),
        "the check, for the home --home named: {stderr}"
    );
    assert!(!stderr.contains("mv "), "{stderr}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), text_of);

    let fresh = World::new();
    std::fs::create_dir_all(fresh.home()).unwrap();
    std::fs::write(
        fresh.home().join("config.toml"),
        "[no_such_section]\nkey = 1\n",
    )
    .unwrap();
    let out = fresh.setup(&[]);
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("for a new default one"), "{stderr}");
}

/// Review 15 #22 (G5-6): a home the system pointer chose is the service
/// user's, set up by first-run.sh: setup refuses it before anything, naming
/// the pointer, `tapectl-op` and `--home DIR`, and makes nothing there.
/// Positive control: the same account with --home sets up its own.
#[test]
fn setup_refuses_a_home_chosen_by_the_pointer() {
    let w = World::new();
    // The home the pointer names exists (first-run.sh made it); setup must
    // still make nothing in it.
    let service_home = w.p("srv/tapectl/home");
    std::fs::create_dir_all(&service_home).unwrap();
    let pointer = w.p("etc-tapectl-home");
    std::fs::write(&pointer, format!("{}\n", service_home.display())).unwrap();
    let mut args = w.setup_args();
    args.push("--dry-run".into());
    for dry in [false, true] {
        let used: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .filter(|a| dry || *a != "--dry-run")
            .collect();
        let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args(&used)
            .env("HOME", w.p("user"))
            .env("USER", "friend")
            .env_remove("TAPECTL_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("TAPECTL_HOME_POINTER", &pointer)
            .env("TAPECTL_SETUP_UNIT_DIR", w.units())
            .env("TAPECTL_TEST_SETUP_GROUPS", "friend,users")
            .env("TAPECTL_TEST_SETUP_BY_ID_DIR", w.p("by-id"))
            .stdin(Stdio::null())
            .output()
            .expect("spawn tapectl");
        let (stdout, stderr) = text(&out);
        assert_eq!(
            out.status.code(),
            Some(2),
            "dry {dry}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        for needed in [
            "named by the home pointer",
            "scripts/first-run.sh",
            "tapectl-op",
            "tapectl --home DIR setup",
        ] {
            assert!(stderr.contains(needed), "dry {dry}: {needed:?} in {stderr}");
        }
        assert_eq!(
            std::fs::read_dir(&service_home).unwrap().count(),
            0,
            "dry {dry}: nothing made there"
        );
        assert!(!w.p("user/.tapectl").exists(), "dry {dry}");
    }
    assert_ok(&w.setup(&[]), "the same account, --home");
}

/// KEY-1 (ADR-0012 item 341): setup's escrow line gives the box's stdin
/// check of the paper copy, never a file holding the secret.
#[test]
fn the_escrow_line_checks_the_paper_copy_on_stdin() {
    let w = World::new();
    let (stdout, stderr) = assert_ok(&w.setup(&[]), "setup");
    assert!(
        stdout.contains(
            "check it with `age-keygen -y | sha256sum`, typing the secret without the spaces, \
             then Enter and Ctrl-D"
        ),
        "{stdout}"
    );
    assert!(
        !stdout.contains("escrow.key") && !stderr.contains("escrow.key"),
        "{stdout}\n{stderr}"
    );
}

/// SETUP-1's control: a sync that registered its units and only warned (an
/// entry outside every unit) is no failure: setup finishes, exit 0, and says
/// the sync had warnings.
#[test]
fn a_collection_sync_with_warnings_only_finishes_setup() {
    let w = World::new();
    std::fs::write(w.p("media/photos/stray.txt"), "not a unit").unwrap();
    let (stdout, _) = assert_ok(&w.setup(&[]), "setup with a stray file");
    assert!(stdout.contains("the sync had warnings"), "{stdout}");
}

/// #599 9-5: timers written for one home are not "already done" for
/// another home in the same account.
#[test]
fn timers_written_for_another_home_are_not_already_done() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "setup for home A");
    let other = w.p("other-home");
    let mut args = w.setup_args();
    args.retain(|a| a != "--yes");
    args.push("--dry-run".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, _) = assert_ok(&w.tapectl_at(&other, &args), "setup --dry-run, home B");
    assert!(
        !stdout.contains("already done: tapectl-backup.timer"),
        "{stdout}"
    );
    assert!(stdout.contains("for another home"), "{stdout}");
    // The same home still finds its own timers done.
    let (again, _) = assert_ok(&w.setup(&[]), "setup again, home A");
    assert!(
        again.contains("already done: tapectl-backup.timer"),
        "{again}"
    );
}

/// The catalog-backup timer every `tapectl setup` wrote before 2.5.0 (v1.9.1
/// to v2.4.0), byte for byte: weekly, on Sunday nights.
const WEEKLY_BACKUP_TIMER: &str = "# Written by `tapectl setup`.
[Unit]
Description=Weekly tapectl catalog backup

[Timer]
# Weekly, Sunday night. After a write session, a backup at once:
# systemctl --user start tapectl-backup.service
OnCalendar=Sun *-*-* 03:00:00
# A machine that was off then backs up at its next start.
Persistent=true
RandomizedDelaySec=15m
Unit=tapectl-backup.service

[Install]
WantedBy=timers.target
";

/// ADR-0012 item 349 (Q41): `tapectl setup` run again over the weekly
/// catalog-backup timer an earlier setup wrote replaces it with the daily one
/// (U10), and says so; a daily timer already there stays "already done", and
/// the other three unit files are left as they are.
#[test]
fn setup_again_replaces_a_weekly_backup_timer_with_the_daily_one() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "the first setup");
    let timer = w.units().join("tapectl-backup.timer");
    let daily = std::fs::read_to_string(&timer).unwrap();
    assert!(daily.contains("\nOnCalendar=*-*-* 03:00:00\n"), "{daily}");
    std::fs::write(&timer, WEEKLY_BACKUP_TIMER).unwrap();
    let others: Vec<(PathBuf, Vec<u8>)> = [
        "tapectl-backup.service",
        "tapectl-audit.service",
        "tapectl-audit.timer",
    ]
    .iter()
    .map(|f| {
        let p = w.units().join(f);
        let bytes = std::fs::read(&p).unwrap();
        (p, bytes)
    })
    .collect();

    let (stdout, _) = assert_ok(&w.setup(&[]), "setup over the weekly timer");
    assert_eq!(std::fs::read_to_string(&timer).unwrap(), daily);
    assert!(
        stdout.contains(&format!(
            "replaced {}: the catalog backup ran weekly and now runs daily",
            timer.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "systemctl --user daemon-reload && systemctl --user restart tapectl-backup.timer"
        ),
        "{stdout}"
    );
    assert!(
        !stdout.contains("every step was already done; nothing changed"),
        "{stdout}"
    );
    for (p, bytes) in &others {
        assert_eq!(&std::fs::read(p).unwrap(), bytes, "{}", p.display());
    }

    // The daily timer, now there, is done.
    let (again, _) = assert_ok(&w.setup(&[]), "setup over the daily timer");
    assert!(
        again.contains("already done: tapectl-backup.timer"),
        "{again}"
    );
    assert!(!again.contains("replaced "), "{again}");
    assert_eq!(std::fs::read_to_string(&timer).unwrap(), daily);
}

/// ADR-0012 item 365 (Q14, review 15 B9-1): the backup service setup writes
/// keeps the newest 14 (`db backup DIR --keep 14`). A setup run again over
/// the service an earlier setup wrote, byte for byte without `--keep`,
/// replaces exactly that text and says so; a service edited by hand is left
/// as it is; and the other unit files are untouched.
#[test]
fn setup_again_replaces_a_backup_service_that_kept_every_copy() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "the first setup");
    let service = w.units().join("tapectl-backup.service");
    let new = std::fs::read_to_string(&service).unwrap();
    assert!(new.contains(" --keep 14\n"), "{new}");
    let old = new.replace(" --keep 14\n", "\n");
    assert_ne!(old, new);
    std::fs::write(&service, &old).unwrap();
    let others: Vec<(PathBuf, Vec<u8>)> = [
        "tapectl-backup.timer",
        "tapectl-audit.service",
        "tapectl-audit.timer",
    ]
    .iter()
    .map(|f| {
        let p = w.units().join(f);
        let bytes = std::fs::read(&p).unwrap();
        (p, bytes)
    })
    .collect();

    let (stdout, _) = assert_ok(&w.setup(&[]), "setup over the old service");
    assert_eq!(std::fs::read_to_string(&service).unwrap(), new);
    assert!(
        stdout.contains(&format!(
            "replaced {}: the catalog backup kept every copy and now keeps the newest 14",
            service.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("systemctl --user daemon-reload"),
        "{stdout}"
    );
    for (p, bytes) in &others {
        assert_eq!(&std::fs::read(p).unwrap(), bytes, "{}", p.display());
    }

    // A service edited by hand is the operator's: left as it is.
    let edited = format!("{old}# mine\n");
    std::fs::write(&service, &edited).unwrap();
    let (again, _) = assert_ok(&w.setup(&[]), "setup over an edited service");
    assert_eq!(std::fs::read_to_string(&service).unwrap(), edited);
    assert!(
        again.contains("already done: tapectl-backup.timer"),
        "{again}"
    );
}

/// ADR-0012 item 365 (Q14): a weekly timer and a service without `--keep`,
/// both an earlier setup's, are both replaced by one run.
#[test]
fn setup_again_replaces_the_weekly_timer_and_the_old_service_together() {
    let w = World::new();
    assert_ok(&w.setup(&[]), "the first setup");
    let service = w.units().join("tapectl-backup.service");
    let timer = w.units().join("tapectl-backup.timer");
    let new_service = std::fs::read_to_string(&service).unwrap();
    let daily = std::fs::read_to_string(&timer).unwrap();
    std::fs::write(&service, new_service.replace(" --keep 14\n", "\n")).unwrap();
    std::fs::write(&timer, WEEKLY_BACKUP_TIMER).unwrap();
    let (stdout, _) = assert_ok(&w.setup(&[]), "setup over both");
    assert_eq!(std::fs::read_to_string(&service).unwrap(), new_service);
    assert_eq!(std::fs::read_to_string(&timer).unwrap(), daily);
    assert!(stdout.contains("now keeps the newest 14"), "{stdout}");
    assert!(stdout.contains("now runs daily"), "{stdout}");
}

/// #599 9-6: first-run step 12's eject hint is built from `OP_CMD`, which
/// names the home (`--home`) whenever TAPECTL_HOME_DIR is set (item 197), not
/// from literal text that does not.
#[test]
fn first_run_step_12s_eject_hint_names_the_home_through_op_cmd() {
    let script =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/first-run.sh"))
            .unwrap();
    let hint = script
        .lines()
        .find(|l| l.contains("Eject the test cartridge"))
        .expect("step 12's eject hint");
    assert!(
        hint.contains("$OP_CMD drive eject --device $DEVICE"),
        "{hint}"
    );
}

// ── the writer's tar floor (T5.4; ADR-0012 items 229, 274) ───────────────

/// A directory holding an executable `tar` that is a shell script.
fn stand_in_tar(w: &World, name: &str, body: &str) -> PathBuf {
    let dir = w.p(name);
    std::fs::create_dir_all(&dir).unwrap();
    let tar = dir.join("tar");
    stub::executable(&tar, &format!("#!/bin/sh\n{body}\n"));
    tar
}

/// `tapectl setup ...` with `first` at the front of `PATH`.
fn setup_with_path_front(w: &World, first: &Path, extra: &[&str]) -> Output {
    let mut args = w.setup_args();
    args.extend(extra.iter().map(|s| s.to_string()));
    let path = format!(
        "{}:{}",
        first.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--home")
        .arg(w.home())
        .args(&args)
        .env("HOME", w.p("user"))
        .env("USER", "friend")
        .env("PATH", path)
        .env_remove("TAPECTL_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env("TAPECTL_SETUP_UNIT_DIR", w.units())
        .env("TAPECTL_TEST_SETUP_GROUPS", "friend,users")
        .env("TAPECTL_TEST_SETUP_BY_ID_DIR", w.p("by-id"))
        .stdin(Stdio::null())
        .output()
        .expect("spawn tapectl")
}

const TAR_1_34: &str = "echo 'tar (GNU tar) 1.34'; exit 0";

fn assert_stopped_at_the_floor(out: &Output) {
    let (stdout, stderr) = text(out);
    assert!(
        !out.status.success(),
        "a tar below the floor must stop setup\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let all = format!("{stdout}{stderr}");
    assert!(all.contains("GNU tar 1.35"), "names the floor: {all}");
    assert!(all.contains("ACL support"), "names the floor: {all}");
    assert!(all.contains("1.34"), "names the tar it found: {all}");
    assert!(all.contains("quick-start.md"), "points at the way: {all}");
}

/// A host whose tar is GNU tar 1.34 (Debian 12, Ubuntu 22.04): setup names
/// the floor and the tar it found and stops before it makes a home, a key or
/// a config, in a dry run too. On the parent it went on and made all three.
#[test]
fn a_tar_below_the_floor_stops_setup_before_it_makes_a_home() {
    let w = World::new();
    let before = w.tree();
    let tar = stand_in_tar(&w, "old-tar", TAR_1_34);
    let dir = tar.parent().unwrap().to_path_buf();
    let before_with_tar = {
        let mut b = before;
        b.insert(dir.clone(), Vec::new());
        b.insert(tar.clone(), std::fs::read(&tar).unwrap());
        b
    };
    let out = setup_with_path_front(&w, &dir, &[]);
    assert_stopped_at_the_floor(&out);
    assert!(!w.home().exists(), "no home was made");
    assert!(!w.units().exists(), "no unit file was written");
    assert_eq!(before_with_tar, w.tree(), "setup left something behind");

    let out = setup_with_path_front(&w, &dir, &["--dry-run"]);
    assert_stopped_at_the_floor(&out);
    assert!(!w.home().exists());
}

/// The config's `[tar] binary` decides where one is in play: a bad one named
/// there stops setup although `tar` on `PATH` is fine.
#[test]
fn the_configs_tar_binary_is_the_one_checked() {
    let w = world_with_a_kept_config();
    let bad = stand_in_tar(&w, "named-tar", TAR_1_34);
    let config = std::fs::read_to_string(w.home().join("config.toml")).unwrap();
    assert!(config.contains("[tar]\nbinary = \"tar\""), "{config}");
    let config = config.replace(
        "[tar]\nbinary = \"tar\"",
        &format!("[tar]\nbinary = \"{}\"", bad.display()),
    );
    std::fs::write(w.home().join("config.toml"), &config).unwrap();
    let out = w.setup(&[]);
    assert_stopped_at_the_floor(&out);
    assert!(!w.home().join("tapectl.db").exists(), "no catalog was made");
    assert_eq!(
        std::fs::read_to_string(w.home().join("config.toml")).unwrap(),
        config,
        "the config is as it was"
    );
}

/// A tar that meets the floor, named by the config, gets past the step even
/// when the `tar` first on `PATH` is below it.
#[test]
fn a_config_naming_a_tar_at_the_floor_gets_past_it() {
    let w = world_with_a_kept_config();
    let good = stand_in_tar(&w, "good-tar", "exec /usr/bin/tar \"$@\"");
    let config = std::fs::read_to_string(w.home().join("config.toml")).unwrap();
    assert!(config.contains("[tar]\nbinary = \"tar\""), "{config}");
    let config = config.replace(
        "[tar]\nbinary = \"tar\"",
        &format!("[tar]\nbinary = \"{}\"", good.display()),
    );
    std::fs::write(w.home().join("config.toml"), &config).unwrap();
    let bad = stand_in_tar(&w, "old-tar", TAR_1_34);
    let out = setup_with_path_front(&w, bad.parent().unwrap(), &[]);
    assert_ok(&out, "setup with a good [tar] binary");
    assert!(w.home().join("tapectl.db").exists());
}

/// Item 356 Q73: the wizard does not take a deleted tenant as a collection's
/// tenant.
#[test]
fn setup_refuses_a_deleted_tenant_for_the_collection() {
    let w = World::new();
    // A first run that stops at the collection question leaves the home made
    // and no collection (as `yes_refuses_a_question_without_a_default...`).
    let mut args = w.setup_args();
    let at = args.iter().position(|a| a == "--collection-root").unwrap();
    args.drain(at..at + 2);
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_eq!(w.tapectl(&args_ref).status.code(), Some(2));
    let conn = rusqlite::Connection::open(w.home().join("tapectl.db")).unwrap();
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('gone', 0, 'deleted')",
        [],
    )
    .unwrap();
    drop(conn);
    let out = w.setup(&["--tenant", "gone"]);
    let (stdout, stderr) = text(&out);
    assert!(
        !out.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let all = format!("{stdout}\n{stderr}");
    assert!(all.contains("\"gone\" is deleted"), "{all}");
}
