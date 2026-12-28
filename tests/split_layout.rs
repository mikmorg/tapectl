//! The split layout end to end (2.6.0, ADR-0012 item 372;
//! `docs/design/v2.6-install-plan.md` 3.1 to 3.3, tasks T1.2 and T1.3), through
//! the real binary: a config with `[paths]` in `etc/`, the catalog and the
//! keys in `state/`, the session logs in `logs/`, and nothing anywhere else.
//! `tests/system_config.rs` holds how the host's config is found; here every
//! command is given `--config`, as the wrapper and the units give it.
//!
//! No test touches `/etc` or a real home: `HOME` is a temp folder, and the
//! system config and the pointer are paths with nothing at them.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

struct Host {
    tmp: TempDir,
    config: PathBuf,
    state: PathBuf,
    logs: PathBuf,
}

impl Host {
    /// `etc/config.toml` with `[paths]`, then `rest`; `state/` and `logs/`
    /// made and empty, as the package makes them.
    fn new(rest: &str) -> Host {
        let tmp = TempDir::new().unwrap();
        let host = Host {
            config: tmp.path().join("etc/config.toml"),
            state: tmp.path().join("state"),
            logs: tmp.path().join("logs"),
            tmp,
        };
        for dir in ["etc", "state", "logs", "user", "staging", "backup"] {
            std::fs::create_dir(host.path(dir)).unwrap();
        }
        std::fs::write(
            &host.config,
            format!(
                "[paths]\nstate = {:?}\nlogs = {:?}\n\n[staging]\ndirectory = {:?}\n{rest}",
                host.state.to_str().unwrap(),
                host.logs.to_str().unwrap(),
                host.path("staging").to_str().unwrap()
            ),
        )
        .unwrap();
        host
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .env("HOME", self.path("user"))
            .env_remove("TAPECTL_HOME")
            .env("TAPECTL_HOME_POINTER", self.path("no-such-file"))
            .env("TAPECTL_SYSTEM_CONFIG", self.path("no-such-file"))
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .output()
            .expect("spawn tapectl")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut args = args.to_vec();
        args.push("--json");
        let out = self.run(&args);
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", stderr(&out)))
    }

    fn init(&self) {
        self.ok(&["init", "--operator", "op", "--no-escrow"]);
    }

    /// Nothing of the archive is anywhere but in its own places.
    fn nothing_strayed(&self) {
        assert_eq!(names(&self.path("etc")), ["config.toml"]);
        assert_eq!(names(&self.path("user")), [""; 0], "no ~/.tapectl");
        for not_here in ["logs", "config.toml", "staging"] {
            assert!(!self.state.join(not_here).exists(), "state/{not_here}");
        }
    }
}

fn names(dir: &Path) -> Vec<String> {
    let set: BTreeSet<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    set.into_iter().collect()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The acceptance run: `init` keeps the config and makes the catalog and the
/// keys in the state folder; the everyday commands work there; a long
/// command's session log goes in the logs folder; the config's folder gains
/// nothing and keeps its mode; and no `~/.tapectl` appears.
#[test]
fn an_archive_lives_in_the_places_its_config_names() {
    let host = Host::new("");
    let before = std::fs::read(&host.config).unwrap();
    chmod(&host.path("etc"), 0o2750);
    chmod(&host.config, 0o640);

    let dry = host.json(&["init", "--operator", "op", "--no-escrow", "--dry-run"]);
    assert_eq!(dry["config_kept"], true, "{dry}");
    assert_eq!(names(&host.state), [""; 0], "a dry run makes nothing");

    let said = host.ok(&["init", "--operator", "op", "--no-escrow"]);
    assert!(
        said.contains(&format!("tapectl initialized at {}", host.state.display())),
        "{said}"
    );
    assert_eq!(std::fs::read(&host.config).unwrap(), before, "config kept");
    assert!(host.state.join("tapectl.db").is_file());
    assert!(host.state.join("keys/op-primary.age.key").is_file());
    host.nothing_strayed();

    let status = host.json(&["status"]);
    assert_eq!(status["home"], host.state.to_str().unwrap());
    assert_eq!(status["logs_dir"], host.logs.to_str().unwrap());
    assert!(status["units"]["active"].is_number(), "{status}");

    let check = host.ok(&["config", "check"]);
    assert!(check.starts_with("config: valid\nhome: "), "{check}");
    let want = format!(
        "layout: split by [paths]\n  config: {} (mode 2750)\n  state: {} (mode 0700)\n  logs: {} \
         (mode 0700)\n",
        host.path("etc").display(),
        host.state.display(),
        host.logs.display()
    );
    assert!(check.contains(&want), "{want}\nin {check}");
    let layout = &host.json(&["config", "check"])["layout"];
    assert_eq!(layout["kind"], "split");
    assert_eq!(layout["state"]["path"], host.state.to_str().unwrap());
    assert_eq!(layout["state"]["mode"], "0700");
    assert_eq!(layout["problem"], serde_json::Value::Null);

    host.ok(&["db", "backup", host.path("backup").to_str().unwrap()]);
    assert_eq!(names(&host.path("backup")).len(), 1);
    host.ok(&["db", "fsck"]);

    // None of those opens a session. A stage does, before it finds there is
    // no such unit.
    assert_eq!(names(&host.logs), [""; 0]);
    assert!(!host.run(&["stage", "create", "nothing"]).status.success());
    let logs = names(&host.logs);
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(logs[0].contains("stage-create-nothing"), "{logs:?}");
    let sessions = &host.json(&["status"])["sessions"];
    assert_eq!(sessions.as_array().unwrap().len(), 1, "{sessions}");

    assert_eq!(mode(&host.state), 0o700);
    assert_eq!(mode(&host.path("etc")), 0o2750, "the config's folder");
    assert_eq!(mode(&host.config), 0o640);
    host.nothing_strayed();
}

/// Plan 3.3: a state folder that is not there is "is its filesystem
/// mounted?" from every command that would act, its dry run too, and none
/// makes it. `config check` runs, names it and exits 2. Positive control:
/// the folder back, `init` makes the archive.
#[test]
fn a_state_folder_that_is_not_there_is_refused_and_never_made() {
    let host = Host::new("");
    std::fs::remove_dir(&host.state).unwrap();
    let copy = host.path("copy.db");
    std::fs::write(&copy, "x").unwrap();
    for args in [
        &["init", "--operator", "op", "--no-escrow"][..],
        &["init", "--operator", "op", "--no-escrow", "--dry-run"],
        &["db", "import", copy.to_str().unwrap(), "--yes"],
        &["setup", "--yes"],
        &["setup", "--dry-run"],
        &["status"],
        &["unit", "list"],
        &["config", "set", "staging.jobs", "2"],
        &["config", "check"],
    ] {
        let out = host.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        let said = format!("{}{}", stderr(&out), String::from_utf8_lossy(&out.stdout));
        assert!(
            said.contains("is its filesystem mounted?"),
            "{args:?}: {said}"
        );
        assert!(
            said.contains(host.state.to_str().unwrap()),
            "{args:?}: {said}"
        );
        assert!(!host.state.exists(), "{args:?} made the state folder");
        host.nothing_strayed();
    }
    let check = host.json(&["config", "check"]);
    assert_eq!(check["valid"], true, "the file itself loads");
    assert!(check["layout"]["problem"].is_string(), "{check}");
    // `host check` opens no archive.
    let said = stderr(&host.run(&["host", "check"]));
    assert!(!said.contains("mounted"), "{said}");

    std::fs::create_dir(&host.state).unwrap();
    host.init();
    assert!(host.state.join("tapectl.db").is_file());
}

/// A config whose `[paths]` cannot be read says nothing of where the archive
/// is: refused, and nothing is made beside it. `config check` names the fault.
#[test]
fn a_config_that_cannot_place_the_archive_stops_everything_but_config_check() {
    let host = Host::new("");
    host.init();
    for bad in [
        "[paths\n",
        "[paths]\nstat = \"/x\"\n",
        "[paths]\nstate = \"x\"\n",
    ] {
        std::fs::write(&host.config, bad).unwrap();
        for args in [
            &["status"][..],
            &["init", "--operator", "op", "--no-escrow"],
            &["unit", "list"],
        ] {
            let out = host.run(args);
            assert_eq!(out.status.code(), Some(2), "{bad:?} {args:?}");
            let said = stderr(&out);
            assert!(said.contains(host.config.to_str().unwrap()), "{said}");
            assert!(
                !said.contains("not initialized"),
                "{bad:?} {args:?}: {said}"
            );
        }
        let out = host.run(&["config", "check"]);
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(said.starts_with("config: INVALID"), "{bad:?}: {said}");
        assert!(said.contains("\nlayout: unknown"), "{bad:?}: {said}");
        let layout = &host.json(&["config", "check"])["layout"];
        assert_eq!(layout["kind"], serde_json::Value::Null, "{layout}");
        assert!(layout["problem"].is_string(), "{layout}");
        host.nothing_strayed();
    }
}

/// The keys left in the state folder with no catalog: `init` refuses, and
/// names the folder they are in.
#[test]
fn init_refuses_a_state_folder_whose_catalog_is_lost() {
    let host = Host::new("");
    host.init();
    std::fs::remove_file(host.state.join("tapectl.db")).unwrap();
    let out = host.run(&["init", "--operator", "op", "--no-escrow"]);
    assert!(!out.status.success());
    let said = stderr(&out);
    assert!(said.contains("refused, nothing was made"), "{said}");
    assert!(
        said.contains(&format!("keys ({}/)", host.state.join("keys").display())),
        "{said}"
    );
    assert!(!host.state.join("tapectl.db").exists());
}

/// `[ops] group`: the logs folder is the group's from `init` on, each new
/// log 0640, and the state folder stays 0700. `config check` says so, and
/// warns of a config the group cannot read and of logs it cannot reach.
#[test]
fn an_ops_group_gets_the_logs_folder_and_not_the_state() {
    let group = nix::unistd::Group::from_gid(nix::unistd::getegid())
        .unwrap()
        .unwrap()
        .name;
    let host = Host::new(&format!("\n[ops]\ngroup = \"{group}\"\n"));
    host.init();
    assert_eq!(mode(&host.logs), 0o2750);
    assert_eq!(mode(&host.state), 0o700);
    host.run(&["stage", "create", "nothing"]);
    let log = host.logs.join(&names(&host.logs)[0]);
    assert_eq!(mode(&log), 0o640);

    chmod(&host.path("etc"), 0o750);
    chmod(&host.config, 0o640);
    let ops = |host: &Host| -> Vec<String> {
        serde_json::from_value(host.json(&["config", "check"])["ops"].clone()).unwrap()
    };
    let lines = ops(&host);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(host.logs.to_str().unwrap()), "{lines:?}");
    assert!(!lines[0].contains("--home"), "{lines:?}");

    chmod(&host.config, 0o600);
    let lines = ops(&host);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].contains("cannot read"), "{lines:?}");
    chmod(&host.config, 0o640);

    let text = std::fs::read_to_string(&host.config).unwrap();
    let inside = text.replace(&format!("logs = {:?}\n", host.logs.to_str().unwrap()), "");
    assert_ne!(inside, text);
    std::fs::write(&host.config, inside).unwrap();
    let lines = ops(&host);
    assert!(lines[1].contains("in the state folder"), "{lines:?}");
    assert_eq!(mode(&host.state), 0o700);
}

/// A config that breaks after its archive was moved out from beside it: the
/// old catalog and keys still there are not this archive, whatever they look
/// like. Every command is refused, `config check` names the fault, and the
/// old folder is left exactly as it is.
#[test]
fn an_old_catalog_beside_a_broken_split_config_is_not_used() {
    let host = Host::new("");
    host.init();
    host.ok(&["db", "backup", host.path("backup").to_str().unwrap()]);
    let copy = host.path("backup").join(&names(&host.path("backup"))[0]);
    let old = host.path("etc/tapectl.db");
    std::fs::copy(host.state.join("tapectl.db"), &old).unwrap();
    std::fs::create_dir(host.path("etc/keys")).unwrap();
    std::fs::write(host.path("etc/keys/op-primary.age.key"), "x").unwrap();
    let good = std::fs::read_to_string(&host.config).unwrap();
    let etc = names(&host.path("etc"));
    let bytes = std::fs::read(&old).unwrap();
    for bad in [
        format!("{good}x = [\n"),
        "[paths\nstate = \"/q\"\n".to_string(),
        "x = [\n  [ \"paths\" ]\n".to_string(),
        "paths.state = /q\n".to_string(),
        "paths = {\n".to_string(),
        "[paths]\nstat = \"/q\"\n".to_string(),
    ] {
        std::fs::write(&host.config, &bad).unwrap();
        for args in [
            &["status"][..],
            &["db", "import", copy.to_str().unwrap(), "--yes"],
            &["db", "import", copy.to_str().unwrap(), "--dry-run"],
            &["unit", "list"],
        ] {
            let out = host.run(args);
            let said = stderr(&out);
            assert_eq!(out.status.code(), Some(2), "{bad:?} {args:?}: {said}");
            assert!(
                said.contains("cannot tell where this archive is"),
                "{bad:?} {args:?}: {said}"
            );
        }
        let out = host.run(&["config", "check"]);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {}", stderr(&out));
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(said.starts_with("config: INVALID"), "{bad:?}: {said}");
        assert!(said.contains("\nlayout: unknown"), "{bad:?}: {said}");
        assert_eq!(names(&host.path("etc")), etc, "{bad:?}: nothing is made");
        assert_eq!(std::fs::read(&old).unwrap(), bytes, "{bad:?}");
    }
}

/// A broken config that says nothing of `[paths]` is a single folder's, as
/// before 2.6.0, with nothing beside it too: `db import` puts the catalog
/// back there, since it needs no config.
#[test]
fn a_broken_config_without_paths_still_takes_an_import() {
    let host = Host::new("");
    host.init();
    host.ok(&["db", "backup", host.path("backup").to_str().unwrap()]);
    let copy = host.path("backup").join(&names(&host.path("backup"))[0]);
    let etc = host.path("etc");
    std::fs::write(&host.config, "# [paths] is not used here\nx = [\n").unwrap();
    let said = stderr(&host.run(&["unit", "list"]));
    assert!(said.contains("not initialized"), "{said}");
    host.ok(&["db", "import", copy.to_str().unwrap(), "--yes"]);
    assert!(etc.join("tapectl.db").is_file());
}

/// `--home DIR --config FILE`, the one shape where the home is not the
/// config's folder: a file that does not name a staging folder gets
/// `DIR/staging`, from the loaded config as from the paths, and so does the
/// file `config check` reads when it does not load. A file that names one
/// keeps it.
#[test]
fn the_staging_default_is_the_homes_wherever_the_config_is() {
    let host = Host::new("");
    let home = host.path("d");
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapectl"));
        cmd.env("HOME", host.path("user"))
            .env_remove("TAPECTL_HOME")
            .env("TAPECTL_HOME_POINTER", host.path("no-such-file"))
            .env("TAPECTL_SYSTEM_CONFIG", host.path("no-such-file"))
            .arg("--home")
            .arg(&home)
            .arg("--config")
            .arg(&host.config)
            .args(args);
        cmd.output().unwrap()
    };
    let out_of = |out: &Output| String::from_utf8_lossy(&out.stdout).into_owned();
    std::fs::write(&host.config, "").unwrap();
    let made = run(&["init", "--operator", "op", "--no-escrow"]);
    assert!(made.status.success(), "{}", stderr(&made));
    let (homes, beside) = (home.join("staging"), host.path("etc/staging"));

    let got = run(&["config", "get", "staging.directory"]);
    assert!(
        out_of(&got).contains(homes.to_str().unwrap()),
        "{}{}",
        out_of(&got),
        stderr(&got)
    );
    for body in ["", "[defaults]\nbogus = 1\n"] {
        std::fs::write(&host.config, body).unwrap();
        let said = out_of(&run(&["config", "check"]));
        assert!(said.contains(homes.to_str().unwrap()), "{body:?}: {said}");
        assert!(!said.contains(beside.to_str().unwrap()), "{body:?}: {said}");
    }
    let named = host.path("staging");
    std::fs::write(
        &host.config,
        format!("[staging]\ndirectory = {:?}\n", named.to_str().unwrap()),
    )
    .unwrap();
    let got = out_of(&run(&["config", "get", "staging.directory"]));
    assert!(got.contains(named.to_str().unwrap()), "{got}");
}
