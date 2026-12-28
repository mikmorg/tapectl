//! The command line of `setup --system` and of its hidden half,
//! `setup-service` (2.6.0, `docs/design/v2.6-install-plan.md` 5.3, 6.1 and
//! 15), through the real binary.
//!
//! Every invocation works under `TAPECTL_SYSTEM_ROOT`, a temp folder standing
//! in for `/`, and finds a `sudo` of its own first on `PATH`, which writes down
//! that it was called and fails: no test here runs the real one, and none
//! touches `/etc`, `/var` or a home of anyone's.

#[path = "common/stub.rs"]
mod stub;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

struct Host {
    tmp: TempDir,
}

impl Host {
    /// The package's folders, empty, and a state folder.
    fn new() -> Host {
        let host = Host {
            tmp: TempDir::new().unwrap(),
        };
        for dir in [
            "root/etc/tapectl",
            "root/var/log/tapectl",
            "root/var/lib/tapectl",
            "bin",
            "user",
        ] {
            std::fs::create_dir_all(host.p(dir)).unwrap();
        }
        stub::executable(
            &host.p("bin/sudo"),
            &format!(
                "#!/bin/sh\necho \"$@\" >> {}\nexit 1\n",
                host.p("sudo-was-called").display()
            ),
        );
        host
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    fn config_file(&self) -> PathBuf {
        self.p("root/etc/tapectl/config.toml")
    }

    fn state(&self) -> PathBuf {
        self.p("root/var/lib/tapectl")
    }

    fn write_config(&self) {
        std::fs::write(
            self.config_file(),
            format!("[paths]\nstate = {:?}\n", self.state()),
        )
        .unwrap();
    }

    fn command(&self) -> Command {
        let mut path = std::ffi::OsString::from(self.p("bin"));
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut command = Command::new(env!("CARGO_BIN_EXE_tapectl"));
        command
            .current_dir(self.p("user"))
            .env("HOME", self.p("user"))
            .env("USER", "friend")
            .env("PATH", path)
            .env("TAPECTL_SYSTEM_ROOT", self.p("root"))
            .env("TAPECTL_SYSTEM_CONFIG", self.config_file())
            .env("TAPECTL_HOME_POINTER", self.p("no-such-file"))
            .env("TAPECTL_TEST_SETUP_BY_ID_DIR", self.p("by-id"))
            .env_remove("TAPECTL_HOME")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("spawn tapectl")
    }

    /// `setup-service ARGS` as `Host::service` spells it.
    fn service(&self, args: &[&str]) -> Output {
        self.command()
            .arg("--config")
            .arg(self.config_file())
            .arg("setup-service")
            .args(args)
            .output()
            .expect("spawn tapectl")
    }

    /// Every path under the stand-in for `/` and the account's home.
    fn paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = ["root", "user"]
            .iter()
            .flat_map(|dir| walkdir::WalkDir::new(self.p(dir)))
            .map(|entry| entry.unwrap().into_path())
            .collect();
        paths.sort();
        paths
    }
}

fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

fn out(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_flag_of_the_other_mode_is_refused_by_name_and_nothing_is_made() {
    let host = Host::new();
    let before = host.paths();
    let (_, said) = {
        let refused = host.run(&["setup", "--yes", "--through", "keys"]);
        assert_eq!(refused.status.code(), Some(2));
        out(&refused)
    };
    // A system config is there to be found on such a host, and what is wrong
    // is still the flag.
    assert!(said.contains("--through is for"), "{said}");
    assert!(said.contains("add --system"), "{said}");
    let refused = host.run(&["setup", "--system", "--yes", "--json"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(out(&refused).1.contains("--json"));
    assert_eq!(host.paths(), before);
    assert!(!host.p("sudo-was-called").exists());
}

/// Another archive named, on the line or in the environment, is refused; a
/// pointer an older install left broken stops nothing here.
#[test]
fn the_system_setup_takes_no_other_archive_and_no_pointer() {
    if is_root() {
        eprintln!("skipped: root is refused first");
        return;
    }
    let host = Host::new();
    let elsewhere = host.p("elsewhere");
    let elsewhere = elsewhere.to_str().unwrap();
    for (named, mut command) in [
        ("--home", {
            let mut command = host.command();
            command.args(["--home", elsewhere]);
            command
        }),
        ("--config", {
            let mut command = host.command();
            command.args(["--config", elsewhere]);
            command
        }),
        ("TAPECTL_HOME", {
            let mut command = host.command();
            command.env("TAPECTL_HOME", elsewhere);
            command
        }),
    ] {
        let refused = command
            .args(["setup", "--system", "--yes"])
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(2), "{named}");
        let (_, said) = out(&refused);
        assert!(said.contains(&format!("{named} names another")), "{said}");
    }

    let pointer = host.p("pointer");
    std::fs::write(&pointer, "/no/such/folder/of/an/older/install\n").unwrap();
    let run = |args: &[&str]| {
        host.command()
            .env("TAPECTL_HOME_POINTER", &pointer)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(
        out(&run(&["unit", "list"])).1.contains("pointer"),
        "control: it is broken"
    );
    let before = host.paths();
    let (printed, said) = out(&run(&["setup", "--system", "--dry-run"]));
    assert!(printed.contains("step 1 of 13"), "{printed}{said}");
    assert_eq!(host.paths(), before, "a dry run makes nothing");
    assert!(!host.p("sudo-was-called").exists());
}

/// The guarantees ledger's G5, on the whole command: a secret key given where
/// a path or a key belongs is refused and is in no output.
#[test]
fn the_system_setup_never_repeats_a_secret() {
    if is_root() {
        eprintln!("skipped: root is refused first");
        return;
    }
    let host = Host::new();
    let secret = tapectl::crypto::keys::generate_keypair().secret_key.clone();
    let secret: &str = secret.as_str();
    let answers = host.p("answers.toml");
    std::fs::write(&answers, format!("adopt-keys-from = {secret:?}\n")).unwrap();
    let answers = answers.to_str().unwrap();
    // Every flag that takes a value, as clap has them, and the file.
    let cli = <tapectl::cli::Cli as clap::CommandFactory>::command();
    let mut flags: Vec<(String, &str)> = cli
        .find_subcommand("setup")
        .unwrap()
        .get_arguments()
        .filter(|arg| arg.get_action().takes_values())
        .map(|arg| (format!("--{}", arg.get_long().unwrap()), secret))
        .collect();
    assert!(flags.len() > 25, "{flags:?}");
    flags.push(("--answers".to_string(), answers));
    let body = secret.rsplit("PQ-1").next().unwrap().to_ascii_uppercase();
    for (flag, value) in &flags {
        for mode in ["--dry-run", "--yes"] {
            let refused = host.run(&["setup", "--system", mode, flag, value]);
            let (printed, said) = out(&refused);
            let all = format!("{printed}{said}").to_ascii_uppercase();
            assert!(!all.contains(&body), "{flag} {mode} repeats it");
            assert_eq!(refused.status.code(), Some(2), "{flag} {mode}: {said}");
        }
    }
    assert!(!host.p("sudo-was-called").exists());
}

/// Run as anyone but the owner of `/etc/tapectl`, or on a host without the
/// package, the hidden command does nothing.
#[test]
fn the_hidden_command_runs_only_on_an_installed_host() {
    let host = Host::new();
    std::fs::remove_dir(host.p("root/etc/tapectl")).unwrap();
    let before = host.paths();
    for action in [
        &["state"][..],
        &["sessions"],
        &["escrow-mark", "set"],
        &["log"],
    ] {
        let refused = host.service(action);
        assert_eq!(refused.status.code(), Some(2), "{action:?}");
        let (printed, said) = out(&refused);
        assert_eq!(printed, "");
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(said.contains("package is installed"), "{said}");
    }
    assert_eq!(host.paths(), before);
}

/// Each action answers, says nothing else on either stream (the notice of a
/// `--config` given alone among it), and being called makes nothing.
#[test]
fn every_action_answers_on_a_host_with_no_archive_yet() {
    if is_root() {
        eprintln!("skipped: the command refuses root");
        return;
    }
    let host = Host::new();
    let before = host.paths();
    let state = host.state();
    let state = state.to_str().unwrap();
    let answer = |args: &[&str]| -> serde_json::Value {
        let asked = host.service(args);
        let (printed, said) = out(&asked);
        assert!(asked.status.success(), "{args:?}: {said}");
        assert_eq!(said, "", "{args:?}");
        serde_json::from_str(&printed).unwrap_or_else(|e| panic!("{args:?}: {e}: {printed}"))
    };
    let document = answer(&["state"]);
    assert_eq!(document["config"]["is"], "absent");
    assert_eq!(
        document["program_version"],
        tapectl::build_info::PKG_VERSION
    );
    assert_eq!(answer(&["probe-dir", state])["is"], "writable");
    assert_eq!(answer(&["probe-device", "/dev/null"])["is"], "usable");
    assert_eq!(answer(&["probe-tar", "tar"])["is"], "found");
    assert!(answer(&["probe-kit", state]).is_null());

    // No config: which archive is asked about is not known.
    let unknown = host.service(&["sessions"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(out(&unknown).1.lines().count(), 1);
    assert_eq!(host.paths(), before, "nothing was made by asking");

    host.write_config();
    let before = host.paths();
    let asked = host.service(&["sessions"]);
    assert_eq!(
        out(&asked),
        ("{\"interrupted\":[]}\n".to_string(), String::new())
    );
    assert_eq!(host.paths(), before);

    assert!(host.service(&["escrow-mark", "set"]).status.success());
    assert_eq!(answer(&["state"])["escrow_not_confirmed"], true);
    assert!(host.service(&["escrow-mark", "clear"]).status.success());
    assert_eq!(host.paths(), before);

    let mut log = host
        .command()
        .args(["setup-service", "log"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut log.stdin.take().unwrap(), b"a line\n").unwrap();
    assert!(log.wait().unwrap().success());
    assert_eq!(
        std::fs::read_to_string(host.p("root/var/log/tapectl/setup.log")).unwrap(),
        "a line\n"
    );
}

/// `sessions` as the package's preinst asks it, on a real archive whose write
/// stopped: named, and neither swept nor changed.
#[test]
fn the_preinst_is_told_of_an_unfinished_write() {
    if is_root() {
        eprintln!("skipped: the command refuses root");
        return;
    }
    let host = Host::new();
    host.write_config();
    let init = host
        .command()
        .arg("--config")
        .arg(host.config_file())
        .args(["init", "--operator", "op", "--no-escrow"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", out(&init).1);
    let db = host.state().join("tapectl.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                  VALUES ('L6-0009', 'lto', 'd', 1, 'initialized');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                  VALUES (1, 1, 1, 'in_progress');",
        )
        .unwrap();
    }
    let before = (std::fs::read(&db).unwrap(), host.paths());
    let asked = host.service(&["sessions"]);
    assert_eq!(
        out(&asked),
        (
            "{\"interrupted\":[\"L6-0009\"]}\n".to_string(),
            String::new()
        )
    );
    assert!(asked.status.success());
    assert_eq!((std::fs::read(&db).unwrap(), host.paths()), before);

    std::fs::rename(host.state(), host.p("root/var/lib/away")).unwrap();
    let unmounted = host.service(&["sessions"]);
    assert_eq!(unmounted.status.code(), Some(2));
    let (printed, said) = out(&unmounted);
    assert_eq!(printed, "");
    assert!(said.contains("is its filesystem mounted?"), "{said}");
    assert_eq!(said.lines().count(), 1, "{said}");
}

/// The hidden command is in no help, no man page, no page of the CLI
/// reference and no completion script. The control: `setup` is in each, but
/// for `-h`, which lists only the commands of every session.
#[test]
fn the_hidden_command_is_in_nothing_a_person_reads() {
    let host = Host::new();
    let mut texts: Vec<(String, String)> = Vec::new();
    for args in [
        &["-h"][..],
        &["--help"],
        &["help"],
        &["completions", "bash"],
        &["completions", "zsh"],
        &["completions", "fish"],
    ] {
        texts.push((args.join(" "), out(&host.run(args)).0));
    }
    for dir in ["docs/man", "docs/cli"] {
        let mut pages = String::new();
        for page in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)).unwrap() {
            let page = page.unwrap().path();
            pages.push_str(&page.display().to_string());
            pages.push_str(&std::fs::read_to_string(&page).unwrap());
        }
        texts.push((dir.to_string(), pages));
    }
    for (what, text) in texts {
        let plain = text.replace('\\', "");
        let control = if what == "-h" { "status" } else { "setup" };
        assert!(plain.contains(control), "control: {what}");
        assert!(!plain.contains("setup-service"), "{what}");
    }
}

/// The plan's section 15 through the binary: `--home` and a `--config` that
/// places its archive elsewhere are two archives, for every command; and a
/// config that names no staging folder gets the named home's.
#[test]
fn home_and_config_name_one_archive() {
    let host = Host::new();
    host.write_config();
    let other = host.p("other");
    let other = other.to_str().unwrap();
    let config = host.config_file();
    let config = config.to_str().unwrap();
    for args in [
        &["status"][..],
        &["config", "check"],
        &["init", "--no-escrow"],
    ] {
        let refused = host.run(&[&["--home", other, "--config", config][..], args].concat());
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        let (_, said) = out(&refused);
        assert!(said.contains("names two archives"), "{args:?}: {said}");
    }
    assert!(!Path::new(other).exists());

    let plain = host.p("user/plain.toml");
    std::fs::write(&plain, "[logging]\nlevel = \"warn\"\n").unwrap();
    let plain = plain.to_str().unwrap();
    let run = |args: &[&str]| {
        let done = host.run(&[&["--home", other, "--config", plain][..], args].concat());
        assert!(done.status.success(), "{args:?}: {}", out(&done).1);
        out(&done).0
    };
    run(&["init", "--operator", "op", "--no-escrow"]);
    let staging = format!("{other}/staging");
    let got = run(&["config", "get", "staging.directory"]);
    assert!(got.contains(&staging), "{got}");
    let checked = out(&host.run(&["--home", other, "--config", plain, "config", "check"])).0;
    assert!(checked.contains(&staging), "{checked}");
    assert!(!host.p("user/staging").exists());
}
