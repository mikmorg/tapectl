//! The system config (`/etc/tapectl/config.toml`; 2.6.0, ADR-0012 item 372),
//! through the real binary. `startup`'s unit tests prove the rung, its rank
//! and its refusals on `resolve_from_host`; this proves the only thing they
//! cannot: that `resolve()` reads the file's location from
//! `TAPECTL_SYSTEM_CONFIG` and the euid from the process, and that the whole
//! binary then works on the archive that file's `[paths]` places.
//!
//! No test touches `/etc`: every invocation names its own system config in a
//! temp dir through the child's environment (the parent's is never changed).
//! The probe for "which archive did this resolve to" is `tests/home_pointer.rs`'s:
//! `tapectl init` refuses an initialized archive by name and, when it does
//! not, makes the home it resolved.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// A host in the system layout: `etc/config.toml`, whose `[paths]` puts the
/// state in `state/` and the logs in `log/`; an archive initialized there;
/// and an operator's `HOME` with no `~/.tapectl`.
struct Host {
    _tmp: TempDir,
    config: PathBuf,
    state: PathBuf,
    logs: PathBuf,
    op_home: PathBuf,
}

impl Host {
    fn new() -> Host {
        let tmp = TempDir::new().unwrap();
        let host = Host {
            config: tmp.path().join("etc/config.toml"),
            state: tmp.path().join("state"),
            logs: tmp.path().join("log"),
            op_home: tmp.path().join("op"),
            _tmp: tmp,
        };
        std::fs::create_dir_all(&host.op_home).unwrap();
        std::fs::create_dir_all(host.config.parent().unwrap()).unwrap();
        // The archive, made the way every test makes one (`--home`), in what
        // becomes the state folder. Its config then moves out to `etc/` and
        // gains the table: the by-hand move of the plan's section 7.3.
        let init = Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .arg("--home")
            .arg(&host.state)
            .args(["init", "--operator", "svc"])
            .env_remove("TAPECTL_HOME")
            .output()
            .expect("spawn tapectl");
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let made = host.state.join("config.toml");
        let text = std::fs::read_to_string(&made).unwrap();
        std::fs::remove_file(&made).unwrap();
        std::fs::write(
            &host.config,
            format!(
                "[paths]\nstate = \"{}\"\nlogs = \"{}\"\n\n{text}",
                host.state.display(),
                host.logs.display()
            ),
        )
        .unwrap();
        host
    }

    /// A command as the operator would run it: `HOME` is theirs, there is no
    /// `TAPECTL_HOME` and no pointer, and the system config is
    /// `system_config`.
    fn command(&self, system_config: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapectl"));
        cmd.env("HOME", &self.op_home)
            .env_remove("TAPECTL_HOME")
            .env("TAPECTL_HOME_POINTER", self.absent())
            .env("TAPECTL_SYSTEM_CONFIG", system_config);
        cmd
    }

    fn run(&self, system_config: &Path, args: &[&str]) -> Output {
        self.command(system_config)
            .args(args)
            .output()
            .expect("spawn tapectl")
    }

    /// A path with nothing at it: the rung switched off.
    fn absent(&self) -> PathBuf {
        self.config.with_file_name("no-such-file")
    }

    fn own_home(&self) -> PathBuf {
        self.op_home.join(".tapectl")
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn first_line(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// The whole point: a plain command, with no `--home` and no `--config`,
/// reaches the archive the system config places, and `status` says where it
/// found it and why.
#[test]
fn status_names_the_archive_the_system_config_places() {
    if is_root() {
        eprintln!("skipped: as root beside a system config tapectl refuses (see the root test)");
        return;
    }
    let host = Host::new();

    let status = host.run(&host.config, &["status"]);
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(
        first_line(&status),
        format!(
            "home: {} (named by the system config {})",
            host.state.display(),
            host.config.display()
        )
    );

    let json: serde_json::Value =
        serde_json::from_slice(&host.run(&host.config, &["status", "--json"]).stdout).unwrap();
    assert_eq!(json["home"], host.state.display().to_string());
    assert_eq!(json["home_source"], "system_config");
    assert_eq!(json["home_pointer"], serde_json::Value::Null);
    // The logs are where `[paths] logs` says, not under the state folder.
    assert_eq!(json["logs_dir"], host.logs.display().to_string());
    // The catalog was read: it is the archive `init` made in the state folder.
    assert!(json["units"]["active"].is_number(), "{json}");

    // `init` is the probe: it names the archive it found initialized.
    let init = host.run(&host.config, &["init", "--operator", "x"]);
    assert!(!init.status.success());
    assert!(
        stderr(&init).contains(&format!("already initialized at {}", host.state.display())),
        "{}",
        stderr(&init)
    );
    assert!(!host.own_home().exists(), "the operator got no ~/.tapectl");
    assert!(
        !host.config.with_file_name("tapectl.db").exists(),
        "nothing made a catalog beside the config"
    );

    // The same archive named on purpose, by the flag and by the variable,
    // each with the config that is no longer beside the catalog.
    let (state, config) = (host.state.to_str().unwrap(), host.config.to_str().unwrap());
    let named = host.run(
        &host.config,
        &["--home", state, "--config", config, "unit", "list"],
    );
    assert!(named.status.success(), "{}", stderr(&named));
    let env = host
        .command(&host.config)
        .env("TAPECTL_HOME", &host.state)
        .args(["--config", config, "unit", "list"])
        .output()
        .unwrap();
    assert!(env.status.success(), "{}", stderr(&env));
}

/// Positive control for the above: with no system config file the same
/// command makes the operator's own fresh `~/.tapectl`, as before 2.6.0.
#[test]
fn without_a_system_config_file_nothing_changes() {
    let host = Host::new();
    let status = host.run(&host.absent(), &["status"]);
    assert_eq!(status.status.code(), Some(2), "{}", stderr(&status));
    assert_eq!(
        first_line(&status),
        format!(
            "home: {} (~/.tapectl, the default: nothing named another home)",
            host.own_home().display()
        )
    );
    let init = host.run(&host.absent(), &["init", "--operator", "x"]);
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(host.own_home().join("tapectl.db").exists());
}

/// G18 of `docs/design/v2.6-guarantees.md`: plain `setup` is for an account's
/// own archive, and refuses the one the system config chose, before anything
/// is made, naming the three ways on. A system config that does not parse
/// gets the same answer: it is still the host's. Positive control: the same
/// account with `--home` is past that refusal.
#[test]
fn plain_setup_refuses_the_archive_the_system_config_chose() {
    if is_root() {
        eprintln!("skipped: as root beside a system config tapectl refuses (see the root test)");
        return;
    }
    let host = Host::new();
    let listing = |dir: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let broken = host.config.with_file_name("broken.toml");
    std::fs::write(&broken, "[paths\n").unwrap();
    let before = listing(&host.state);
    for system_config in [&host.config, &broken] {
        for args in [&["setup", "--yes"][..], &["setup", "--dry-run"]] {
            let out = host.run(system_config, args);
            let said = stderr(&out);
            assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
            for needed in [
                "named by the system config",
                "tapectl setup --system",
                "tapectl-op",
                "tapectl --home DIR setup",
                &system_config.display().to_string(),
            ] {
                assert!(said.contains(needed), "{args:?}: {needed:?} in {said}");
            }
        }
    }
    assert_eq!(listing(&host.state), before, "nothing was made there");
    assert!(!host.own_home().exists(), "nor in the account's own home");

    let own = host.own_home();
    let out = host.run(
        &host.config,
        &["--home", own.to_str().unwrap(), "setup", "--dry-run"],
    );
    assert!(
        !stderr(&out).contains("named by the system config"),
        "{}",
        stderr(&out)
    );
}

/// A system config that cannot be read at all leaves `config check` nothing
/// to check: the refusal that names the file, not a bare I/O error. And one
/// that is not TOML, named by `--config` as the wrapper names it, is refused
/// to `init` too, with no word of moving this host's config aside.
#[test]
fn a_system_config_nobody_can_read_is_refused_by_name() {
    if is_root() {
        eprintln!("skipped: as root beside a system config tapectl refuses (see the root test)");
        return;
    }
    let host = Host::new();
    let link = host.config.with_file_name("link.toml");
    std::os::unix::fs::symlink(host.absent(), &link).unwrap();
    let closed = host.config.with_file_name("closed.toml");
    std::fs::write(&closed, "").unwrap();
    std::fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    for file in [&link, &closed] {
        for args in [&["config", "check"][..], &["status"], &["init"]] {
            let out = host.run(file, args);
            let said = stderr(&out);
            assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
            let named = format!("the config file {} cannot be read", file.display());
            assert!(said.contains(&named), "{args:?}: {said}");
        }
    }

    std::fs::write(&host.config, "[paths\n").unwrap();
    let config = host.config.to_str().unwrap();
    let out = host.run(
        &host.config,
        &["--config", config, "init", "--operator", "x"],
    );
    let said = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.contains("is not valid TOML"), "{said}");
    assert!(!said.contains("move it aside"), "{said}");
    assert!(!host.own_home().exists());
}

/// The account that owns the state folder and also has a `~/.tapectl` has
/// two archives: a plain command is refused by name, and each archive is
/// still reached by naming it. (Every folder here is this test's own, so
/// the operator's account is also the state folder's owner.)
#[test]
fn the_state_folder_s_owner_is_refused_a_second_archive() {
    if is_root() {
        eprintln!("skipped: as root the system config is not read (see the root test)");
        return;
    }
    let host = Host::new();
    let made = host.run(&host.absent(), &["init", "--operator", "x"]);
    assert!(made.status.success(), "{}", stderr(&made));

    for args in [&["status"][..], &["unit", "list"], &["config", "check"]] {
        let out = host.run(&host.config, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        let said = stderr(&out);
        assert!(said.contains("two archives answer"), "{args:?}: {said}");
        for named in [&host.own_home(), &host.config, &host.state] {
            assert!(
                said.contains(&named.display().to_string()),
                "{args:?}: {said}"
            );
        }
    }

    // Named, each is reached: the host's through its config, as the wrapper
    // and the units reach it, and the other through --home.
    let by_config = host.run(
        &host.config,
        &["--config", host.config.to_str().unwrap(), "status"],
    );
    assert!(by_config.status.success(), "{}", stderr(&by_config));
    assert_eq!(
        first_line(&by_config),
        format!(
            "home: {} (placed by [paths] in {})",
            host.state.display(),
            host.config.display()
        )
    );
    assert!(
        !stderr(&by_config).contains("--config given without --home"),
        "the file's [paths] named the state folder, so nothing is ambiguous: {}",
        stderr(&by_config)
    );
    let by_home = host.run(
        &host.config,
        &["--home", host.own_home().to_str().unwrap(), "status"],
    );
    assert!(by_home.status.success(), "{}", stderr(&by_home));
    assert_eq!(
        first_line(&by_home),
        format!("home: {} (named by --home)", host.own_home().display())
    );
}

/// ADR-0012 items 62 and 213, for the system config: as root only a home
/// that is named runs.
#[test]
fn as_root_beside_a_system_config_only_a_named_home_runs() {
    if !is_root() {
        eprintln!(
            "skipped: needs euid 0 (unit test `root_is_refused_beside_a_system_config_unless_the_home_is_named` covers the rule)"
        );
        return;
    }
    let host = Host::new();
    for args in [
        &["status"][..],
        &["init", "--operator", "x"],
        &["unit", "list"],
    ] {
        let out = host.run(&host.config, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("tapectl-op"),
            "{args:?}: {}",
            stderr(&out)
        );
        assert!(!host.own_home().exists(), "{args:?}: made /root's home");
    }
    // The host's archive named on purpose, by the flag and by the variable:
    // the commands the non-root test above shows working.
    let (state, config) = (host.state.to_str().unwrap(), host.config.to_str().unwrap());
    let named = host.run(
        &host.config,
        &["--home", state, "--config", config, "unit", "list"],
    );
    assert!(named.status.success(), "{}", stderr(&named));
    let env = host
        .command(&host.config)
        .env("TAPECTL_HOME", &host.state)
        .args(["--config", config, "unit", "list"])
        .output()
        .unwrap();
    assert!(env.status.success(), "{}", stderr(&env));
    for args in [
        &["host", "check"][..],
        &["completions", "bash"],
        &["--version"],
        &["--help"],
    ] {
        let out = host.run(&host.config, args);
        assert!(
            !stderr(&out).contains("refusing to run as root"),
            "{args:?} is exempt: {}",
            stderr(&out)
        );
    }
}

/// `.cargo/config.toml` switches the system config's rung off for every test
/// binary, so a HOME-isolated test can never resolve to a real archive on a
/// host that has `/etc/tapectl/config.toml`. If this fails, the suite is no
/// longer isolated.
#[test]
fn the_suite_runs_with_the_system_config_switched_off() {
    let p = std::env::var_os("TAPECTL_SYSTEM_CONFIG")
        .expect("TAPECTL_SYSTEM_CONFIG is unset: .cargo/config.toml [env] is not in force");
    assert!(
        !std::path::Path::new(&p).exists(),
        "TAPECTL_SYSTEM_CONFIG names {p:?}, which exists: the suite could read a real archive"
    );
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    names
}

/// The wrapper and the units name the system config with `--config`, so the
/// rung's own rule holds there too: a file nobody can read, or a link to
/// nothing, is refused by name, and nothing is made beside it. The same for
/// another spelling of the path and for `--home` on the config's folder.
/// Positive control: the file as it was, by the same words.
#[test]
fn a_system_config_named_by_the_flag_and_not_readable_is_refused_too() {
    if is_root() {
        eprintln!("skipped: root reads a file of any mode");
        return;
    }
    let host = Host::new();
    let config = host.config.to_str().unwrap();
    let etc = host.config.parent().unwrap();
    let backups = etc.with_file_name("backups");
    std::fs::create_dir(&backups).unwrap();
    let made = host.run(
        &host.config,
        &[
            "--config",
            config,
            "db",
            "backup",
            backups.to_str().unwrap(),
        ],
    );
    assert!(made.status.success(), "{}", stderr(&made));
    let copy = backups.join(&names(&backups)[0]);
    let copy = copy.to_str().unwrap();
    let other_spelling = etc.join("../etc/config.toml");
    let commands = [
        &["status"][..],
        &["unit", "list"],
        &["init", "--operator", "x", "--no-escrow"],
        &["db", "import", copy, "--yes"],
        &["config", "check"],
    ];
    let status = host.run(&host.config, &["--config", config, "status"]);
    assert!(status.status.success(), "{}", stderr(&status));

    let kept = host.config.with_file_name("kept.toml");
    std::fs::rename(&host.config, &kept).unwrap();
    for case in ["a link to nothing", "mode 000"] {
        if case == "mode 000" {
            std::fs::remove_file(&host.config).unwrap();
            std::fs::copy(&kept, &host.config).unwrap();
            std::fs::set_permissions(
                &host.config,
                std::os::unix::fs::PermissionsExt::from_mode(0o000),
            )
            .unwrap();
        } else {
            std::os::unix::fs::symlink(host.absent(), &host.config).unwrap();
        }
        let before = (names(etc), names(&host.state));
        for named in [
            ["--config", config],
            ["--config", other_spelling.to_str().unwrap()],
            ["--home", etc.to_str().unwrap()],
        ] {
            for args in commands {
                let args = [&named[..], args].concat();
                let out = host.run(&host.config, &args);
                let said = stderr(&out);
                assert_eq!(out.status.code(), Some(2), "{case}, {args:?}: {said}");
                assert!(said.contains("cannot be read"), "{case}, {args:?}: {said}");
                assert_eq!(
                    (names(etc), names(&host.state)),
                    before,
                    "{case}, {args:?}: nothing is made"
                );
            }
        }
    }
}

/// `--config` on the system config's path with no file there (the package
/// installed and setup not run, or the config lost): every command that
/// would work on an archive is refused and sent to `setup --system`, and the
/// config's folder is neither filled nor closed. `host check` opens none.
/// Positive control: a `--config` anywhere else still makes an archive.
#[test]
fn a_system_config_that_is_not_there_is_refused_by_name() {
    use std::os::unix::fs::PermissionsExt;
    let host = Host::new();
    let config = host.config.to_str().unwrap();
    let etc = host.config.parent().unwrap();
    let copy = etc.with_file_name("copy.db");
    std::fs::copy(host.state.join("tapectl.db"), &copy).unwrap();
    std::fs::remove_file(&host.config).unwrap();
    std::fs::set_permissions(etc, std::fs::Permissions::from_mode(0o750)).unwrap();
    for args in [
        &["init", "--operator", "op", "--no-escrow"][..],
        &["init", "--operator", "op", "--no-escrow", "--dry-run"],
        &["db", "import", copy.to_str().unwrap(), "--yes"],
        &["status"],
        &["unit", "list"],
        &["config", "check"],
    ] {
        let args = [&["--config", config][..], args].concat();
        let out = host.run(&host.config, &args);
        let said = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
        for needed in [config, "is not there", "tapectl setup --system"] {
            assert!(said.contains(needed), "{args:?}: {needed:?} in {said}");
        }
        assert!(names(etc).is_empty(), "{args:?}: nothing is made");
        let mode = std::fs::metadata(etc).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750, "{args:?}: the folder keeps its mode");
    }
    let quiet = host.run(&host.config, &["--config", config, "host", "check"]);
    assert!(
        !stderr(&quiet).contains("setup --system"),
        "{}",
        stderr(&quiet)
    );

    let elsewhere = etc.with_file_name("elsewhere").join("config.toml");
    let made = host.run(
        &host.config,
        &[
            "--config",
            elsewhere.to_str().unwrap(),
            "init",
            "--operator",
            "op",
            "--no-escrow",
        ],
    );
    assert!(made.status.success(), "{}", stderr(&made));
    assert!(elsewhere.with_file_name("tapectl.db").is_file());
}

/// The same refusal for the system config named with `--config`, which is
/// how `tapectl-op setup` arrives: with the file there, broken, and gone.
/// Nothing is made in the state folder or beside the config.
#[test]
fn plain_setup_refuses_the_system_config_named_by_the_flag() {
    let host = Host::new();
    let config = host.config.to_str().unwrap();
    let etc = host.config.parent().unwrap();
    for case in ["as it is", "broken", "gone"] {
        match case {
            "broken" => std::fs::write(&host.config, "[paths\n").unwrap(),
            "gone" => std::fs::remove_file(&host.config).unwrap(),
            _ => {}
        }
        let before = (names(etc), names(&host.state));
        for args in [["setup", "--yes"], ["setup", "--dry-run"]] {
            let out = host.run(&host.config, &[&["--config", config], &args[..]].concat());
            let said = stderr(&out);
            assert_eq!(out.status.code(), Some(2), "{case}, {args:?}: {said}");
            for needed in ["tapectl setup --system", "tapectl --home DIR setup", config] {
                assert!(
                    said.contains(needed),
                    "{case}, {args:?}: {needed:?} in {said}"
                );
            }
            assert_eq!((names(etc), names(&host.state)), before, "{case}, {args:?}");
        }
    }
}
