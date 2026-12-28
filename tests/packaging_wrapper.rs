//! `packaging/tree/usr/bin/tapectl-op`, the operator's wrapper as the package
//! installs it (docs/design/v2.6-install-plan.md 3.4, task T2.1).
//!
//! The real script runs under `sh` with stub `sudo`, `nice`, `ionice` and
//! `runuser` first on `PATH`. Each stub writes its own argument list to a log
//! and passes on to the next command of the chain; the two that would start
//! tapectl (`sudo -u` and `runuser`) only record it. So nothing here needs
//! root, a service user or a tapectl, and the test reads exactly what the
//! wrapper would have run, and as whom.
//!
//! What is held:
//!
//! - each command of the table is raised, and every other is not (the
//!   positive control of "raised": the same stubs, a different verdict);
//! - the scan and the table are `contrib/systemd/tapectl-op.in`'s, byte for
//!   byte, while that file exists, and each pair of the table is a command
//!   the program really has;
//! - `--config /etc/tapectl/config.toml` is given on every route, with the
//!   operator's words after it unchanged, and is not given beside a `--home`
//!   or `--config` of the operator's own, which names the archive alone;
//! - the two priority values come from the host's file (a missing file is the
//!   defaults), read as text; a value that breaks a rule of
//!   `scripts/lib/install-values.sh` is refused by name and reaches no
//!   command line, and the command runs at normal priority with a notice
//!   (the guarantees ledger's G6);
//! - the fallback notice when root's sudo is refused, and that the password
//!   is asked nowhere it was not asked before.
//!
//! `TAPECTL_OP_DEFAULTS`, the wrapper's test seam, names the host's file in
//! every run, so `/etc/default/tapectl` is never read. Ungated.

#[path = "common/stub.rs"]
mod stub;

use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;

const OP: &str = "packaging/tree/usr/bin/tapectl-op";
const OLD: &str = "contrib/systemd/tapectl-op.in";

/// What the service user is started with, before the operator's words, unless
/// they name an archive themselves.
const AS_SERVICE: [&str; 3] = ["/usr/bin/tapectl", "--config", "/etc/tapectl/config.toml"];

/// The tape commands (ADR-0012 item 58, extended by item 196): the first two
/// words that are not options.
const TABLE: &[(&str, &[&str])] = &[
    (
        "volume",
        &[
            "write",
            "resume",
            "verify",
            "read-slices",
            "compact-read",
            "init",
            "identify",
        ],
    ),
    ("restore", &["unit", "file", "volume", "raw-volume"]),
    ("cartridge", &["erase"]),
    ("collection", &["run"]),
    ("catalog", &["rebuild"]),
    ("drive", &["poll", "eject"]),
];

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

/// How root's sudo answers on the stub host.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Root {
    /// It needs no password: the probe passes.
    Open,
    /// The operator may act as the service user and as nobody else, as under
    /// the sudoers rule setup offers: `sudo -n` as root and `sudo -v` are
    /// refused.
    Closed,
    /// It asks once: `sudo -n` is refused until `sudo -v` has been answered.
    AfterPassword,
}

/// A host of stubs: `bin/` first on `PATH`, the log of every call, and the
/// place of the host's values file (not there until a test writes it).
struct Rig {
    dir: TempDir,
}

/// One run of the wrapper.
#[derive(Debug)]
struct Run {
    code: i32,
    /// stdout and stderr, apart. On a terminal both arrive in `stdout`.
    stdout: String,
    stderr: String,
    /// Every stub call in order: the tool's name, then its arguments.
    calls: Vec<Vec<String>>,
    /// What each `sudo` call found in `TAPECTL_HOME`, in order: `unset`, or
    /// `set:` and the value.
    homes: Vec<String>,
}

impl Run {
    /// The `sudo` calls, each without the word `sudo`.
    fn sudo(&self) -> Vec<Vec<&str>> {
        self.calls
            .iter()
            .filter(|c| c[0] == "sudo")
            .map(|c| c[1..].iter().map(String::as_str).collect())
            .collect()
    }

    /// The names of the tools called, in order.
    fn tools(&self) -> Vec<&str> {
        self.calls.iter().map(|c| c[0].as_str()).collect()
    }
}

impl Rig {
    fn new(root: Root) -> Rig {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = dir.path().join("calls");
        let asked = dir.path().join("password-given");
        let homes = dir.path().join("homes");
        // One line a call: the name, then each argument after a tab.
        let record = |name: &str| {
            format!(
                "#!/bin/sh\n{{ printf {name}; for a; do printf '\\t%s' \"$a\"; done; echo; }} >> '{}'\n",
                log.display()
            )
        };
        // `sudo -u USER -H CMD` is where tapectl would start: recorded only.
        // Anything else is root's sudo, open or not by the rig's kind.
        let (v, as_root) = match root {
            Root::Open => ("exit 0".to_string(), ":".to_string()),
            Root::Closed => ("exit 1".to_string(), "exit 1".to_string()),
            Root::AfterPassword => (
                format!(": > '{}'; exit 0", asked.display()),
                format!("[ -e '{}' ] || exit 1", asked.display()),
            ),
        };
        stub::executable(
            &bin.join("sudo"),
            &format!(
                "{}if [ \"${{TAPECTL_HOME+set}}\" ]; then echo \"set:$TAPECTL_HOME\"; else echo unset; fi >> '{}'\ncase \"$1\" in\n  -u) exit \"${{STUB_RC:-0}}\" ;;\n  -v) {v} ;;\nesac\n{as_root}\n[ \"$1\" = -n ] && shift\nexec \"$@\"\n",
                record("sudo"),
                homes.display()
            ),
        );
        stub::executable(
            &bin.join("nice"),
            &format!(
                "{}[ \"$1\" = -n ] && shift 2\nexec \"$@\"\n",
                record("nice")
            ),
        );
        stub::executable(
            &bin.join("ionice"),
            &format!(
                "{}while :; do case \"$1\" in -c | -n) shift 2 ;; -c? | -n?) shift ;; *) break ;; esac; done\nexec \"$@\"\n",
                record("ionice")
            ),
        );
        // `runuser -u USER -- CMD`: the probe's `true` passes; tapectl is
        // recorded only, and "exits" what the test asks.
        stub::executable(
            &bin.join("runuser"),
            &format!(
                "{}for a; do last=$a; done\n[ \"$last\" = true ] && exit 0\nexit \"${{STUB_RC:-0}}\"\n",
                record("runuser")
            ),
        );
        Rig { dir }
    }

    fn defaults(&self) -> PathBuf {
        self.dir.path().join("default-tapectl")
    }

    /// Write the host's values file.
    fn host_values(&self, text: &str) -> &Rig {
        std::fs::write(self.defaults(), text).unwrap();
        self
    }

    /// `program`, in the rig's own folder (a value that were ever run as a
    /// command would leave its mark there), with the stubs first on `PATH`.
    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.current_dir(self.dir.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.dir.path().join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("TAPECTL_OP_DEFAULTS", self.defaults())
            .env_remove("STUB_RC");
        c
    }

    fn finish(&self, mut c: Command) -> Run {
        let log = self.dir.path().join("calls");
        let homes = self.dir.path().join("homes");
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(&homes);
        let out = c.output().expect("the command starts");
        let calls = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|l| l.split('\t').map(str::to_owned).collect())
            .collect();
        Run {
            code: out.status.code().expect("exited"),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            calls,
            homes: std::fs::read_to_string(&homes)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The wrapper under `shell` (its words, such as `["busybox", "sh"]`),
    /// with NO terminal: `setsid` leaves the test's own, if it has one.
    fn run_under(&self, shell: &[&str], words: &[&str], rc: Option<i32>) -> Run {
        let mut c = self.command("setsid");
        c.arg("-w").args(shell).arg(repo().join(OP)).args(words);
        if let Some(rc) = rc {
            c.env("STUB_RC", rc.to_string());
        }
        self.finish(c)
    }

    /// The wrapper under `sh`, with no terminal.
    fn run(&self, words: &[&str]) -> Run {
        self.run_under(&["sh"], words, None)
    }

    /// The wrapper under `sh` on a terminal of its own, or `None` (with a
    /// line saying so) on a host without python3.
    fn run_on_a_terminal(&self, words: &[&str]) -> Option<Run> {
        if on_path("python3").is_none() {
            eprintln!("SKIPPED: `python3` is not installed on this host (the terminal cases)");
            return None;
        }
        let mut c = self.command("python3");
        c.arg(repo().join("tests/common/first_run_tty.py"))
            .arg("[]")
            .arg("sh")
            .arg(repo().join(OP))
            .args(words);
        Some(self.finish(c))
    }
}

fn words(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

/// Whether the operator's `words` name an archive: a `--home` or `--config`
/// before any `--`.
fn names_an_archive(words: &[&str]) -> bool {
    words.iter().take_while(|w| **w != "--").any(|w| {
        ["--home", "--config"]
            .iter()
            .any(|o| w == o || w.starts_with(&format!("{o}=")))
    })
}

/// The service user's command for the operator's `words`.
fn service_command<'a>(words: &[&'a str]) -> Vec<&'a str> {
    let given = if names_an_archive(words) { 1 } else { 3 };
    AS_SERVICE[..given]
        .iter()
        .copied()
        .chain(words.iter().copied())
        .collect()
}

/// The two root calls of a raised command: the probe on `true`, then the
/// command itself, both through `priority` (`nice`'s and `ionice`'s words).
fn raised<'a>(priority: &[&'a str], words: &[&'a str]) -> Vec<Vec<&'a str>> {
    let chain = |tail: Vec<&'a str>| -> Vec<&'a str> {
        priority
            .iter()
            .copied()
            .chain(["runuser", "-u", "tapectl", "--"])
            .chain(tail)
            .collect()
    };
    let mut probe = vec!["-n"];
    probe.extend(chain(vec!["true"]));
    let mut command = vec!["env", "-u", "TAPECTL_HOME"];
    command.extend(service_command(words));
    vec![probe, chain(command)]
}

/// The one call of a plain command: as the service user, at the caller's own
/// priority. sudo's command is the program itself, with no `env` before it: the
/// sudoers rule setup offers (the plan's 3.4) names `/usr/bin/tapectl` alone,
/// and any other command there would ask for a password.
fn plain<'a>(words: &[&'a str]) -> Vec<Vec<&'a str>> {
    let mut call = vec!["-u", "tapectl", "-H"];
    call.extend(service_command(words));
    vec![call]
}

/// The defaults: what a host without `/etc/default/tapectl` gets.
const DEFAULT_PRIORITY: [&str; 6] = ["nice", "-n", "-10", "ionice", "-c2", "-n0"];

/// Every pair of the table is raised, at the default priority, with the
/// operator's words unchanged after `--config`; and the same first words with
/// every second word the table does NOT pair them with are plain. One loop
/// makes both, so "raised" cannot pass by raising everything.
#[test]
fn each_command_of_the_table_is_raised_and_every_other_is_not() {
    let rig = Rig::new(Root::Open);
    let mut seconds: Vec<&str> = TABLE.iter().flat_map(|(_, s)| s.iter().copied()).collect();
    seconds.extend(["list", "info", "status", "add", "help"]);
    seconds.sort_unstable();
    seconds.dedup();
    let (mut n_raised, mut n_plain) = (0, 0);
    for (first, tape) in TABLE {
        for second in &seconds {
            let w = [*first, *second, "L1", "--yes"];
            let r = rig.run(&w);
            assert_eq!(r.code, 0, "{w:?}: {r:?}");
            if tape.contains(second) {
                assert_eq!(r.sudo(), raised(&DEFAULT_PRIORITY, &w), "{w:?}");
                assert_eq!(
                    r.tools(),
                    [
                        "sudo", "nice", "ionice", "runuser", // the probe
                        "sudo", "nice", "ionice", "runuser", // the command
                    ],
                    "{w:?}"
                );
                n_raised += 1;
            } else {
                assert_eq!(r.sudo(), plain(&w), "{w:?}");
                assert_eq!(r.tools(), ["sudo"], "{w:?}: nothing as root");
                n_plain += 1;
            }
            assert_eq!(r.stderr, "", "{w:?}");
        }
    }
    assert_eq!(n_raised, 16, "the table's sixteen pairs");
    assert_eq!(n_plain, TABLE.len() * seconds.len() - 16);
}

/// The scan, as `scripts/check-tapectl-op.sh` proved it on a real sudo: global
/// options may stand anywhere before the two words, `--config` and `--home`
/// take the next word with them, and a label that equals a tape subcommand's
/// name is a third word, which the scan never reads.
#[test]
fn options_and_labels_do_not_move_the_verdict() {
    let rig = Rig::new(Root::Open);
    for line in [
        "volume write L1 --device /dev/x --yes",
        "volume verify L1 --full --json",
        "volume read-slices u --from L1",
        "volume init write",
        "restore raw-volume L1 /out",
        "catalog rebuild --from-volume --key /k --device /dev/x",
        "--home /x --quiet volume write L1",
        "--home=/x volume write L1",
        "-qy volume write L1",
        "--json --home /x -v volume verify L1",
        "--config /c/config.toml volume resume L1",
        "volume --json write L1",
        "volume -q verify L1",
        "--dry-run collection run c",
    ] {
        let w = words(line);
        let r = rig.run(&w);
        assert_eq!(r.sudo(), raised(&DEFAULT_PRIORITY, &w), "{line}");
    }
    for line in [
        "status",
        "unit list",
        "stage list --owing",
        "drive add",
        "catalog list u",
        "collection add c /x",
        "audit",
        "volume info write",
        "volume info resume",
        "volume abort verify",
        "volume retire write",
        "volume move run",
        "drive status",
        "catalog locate eject",
        "cartridge info erase",
        "restore --help",
        "stage create write",
        "snapshot create volume",
        "tenant add run",
        "catalog search volume write",
        "location add poll",
        "db backup",
        "--home write status",
        "--home volume --quiet status",
        "--config volume volume list",
        "-q volume info write",
        "help volume write",
        "volume --help",
        "--version",
        "write",
        "run",
        "quick-archive vol /some/path",
    ] {
        let w = words(line);
        let r = rig.run(&w);
        assert_eq!(r.sudo(), plain(&w), "{line}");
        assert_eq!(r.tools(), ["sudo"], "{line}");
    }
    // No word at all: bare tapectl, as the service user.
    let r = rig.run(&[]);
    assert_eq!(r.sudo(), plain(&[]));
}

/// The lines of `text` from the scan's first to the `esac` that closes the
/// table: everything that decides "is this a tape command".
fn scan_and_table(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.starts_with("tape=0 skip=0 n=0"))
        .expect("the scan's first line");
    let table = lines
        .iter()
        .position(|l| *l == "case \"$first\" in")
        .expect("the table");
    let end = table
        + lines[table..]
            .iter()
            .position(|l| *l == "esac")
            .expect("the table's end");
    lines[start..=end].join("\n")
}

/// The scan and the table are the old wrapper's, byte for byte, while the old
/// one exists (it is retired with `contrib/systemd/`), and so is the fallback
/// notice. The block read here is the one the behaviour tests above run: it
/// names every pair of [`TABLE`].
#[test]
fn the_scan_the_table_and_the_notice_are_the_old_wrappers() {
    let new = read(OP);
    let block = scan_and_table(&new);
    for (first, seconds) in TABLE {
        assert!(block.contains(&format!("\n  {first})")), "{first}: {block}");
        for second in *seconds {
            assert!(block.contains(second), "{first} {second}: {block}");
        }
    }
    let notice = |text: &str| -> String {
        // The raise refused; a bad value of the host's file has its own notice.
        let mut lines = text
            .lines()
            .filter(|l| l.contains("NORMAL priority: raising it"));
        let line = lines.next().expect("the notice").to_string();
        assert!(lines.next().is_none(), "one notice");
        line
    };
    assert!(notice(&new).contains(">&2"), "the notice goes to stderr");
    if !repo().join(OLD).exists() {
        eprintln!("{OLD} is retired: nothing to compare with");
        return;
    }
    let old = read(OLD);
    assert_eq!(block, scan_and_table(&old), "the scan and the table");
    assert_eq!(notice(&new), notice(&old), "the fallback notice");
}

/// The table names commands the program has, and the scan's one assumption
/// holds: `--config` and `--home` are the only global options that take a
/// value (`scripts/check-tapectl-op.sh`'s "names", against the command tree
/// this build parses). A new one has to be added beside them in the wrapper.
#[test]
fn the_table_and_the_scan_fit_the_command_line_this_build_parses() {
    use clap::CommandFactory;
    let root = tapectl::cli::Cli::command();
    for (first, seconds) in TABLE {
        let group = root
            .find_subcommand(first)
            .unwrap_or_else(|| panic!("tapectl has no `{first}` command"));
        for second in *seconds {
            assert!(
                group.find_subcommand(second).is_some(),
                "tapectl has no `{first} {second}` command"
            );
        }
    }
    assert!(
        root.find_subcommand("quick-archive").is_none(),
        "quick-archive was removed (ADR-0012 item 365), and the table has no row for it"
    );
    let mut valued: Vec<String> = root
        .get_arguments()
        .filter(|a| a.is_global_set() && a.get_action().takes_values())
        .map(|a| a.get_id().to_string())
        .collect();
    valued.sort();
    assert_eq!(
        valued,
        ["config", "home"],
        "the wrapper skips the value of --config and --home only"
    );
    // Positive control: the walk sees the global options that take none.
    assert!(
        root.get_arguments()
            .any(|a| a.is_global_set() && !a.get_action().takes_values()),
        "no global flag found: the walk read nothing"
    );
}

/// `--config /etc/tapectl/config.toml` stands on every route, right after the
/// program, and the operator's words follow it one for one: a word with a
/// space or a pattern character arrives whole and unexpanded.
#[test]
fn the_config_is_given_on_every_route_and_the_words_are_unchanged() {
    // Behind `--` a word is no option, whatever it is spelled like.
    let odd = [
        "--note",
        "two words",
        "*",
        "$HOME",
        "a'b",
        "--configs=x",
        "--",
        "--config=x",
        "--home",
    ];
    let tape: Vec<&str> = ["volume", "write", "L1"].into_iter().chain(odd).collect();
    let other: Vec<&str> = ["unit", "add"].into_iter().chain(odd).collect();

    let open = Rig::new(Root::Open);
    assert_eq!(open.run(&tape).sudo(), raised(&DEFAULT_PRIORITY, &tape));
    assert_eq!(open.run(&other).sudo(), plain(&other));

    // The raise refused: the plain route, the same words.
    let closed = Rig::new(Root::Closed);
    let r = closed.run(&tape);
    assert_eq!(r.sudo().last().unwrap(), &plain(&tape)[0], "{r:?}");

    // The raise switched off: the plain route, the same words.
    let off = Rig::new(Root::Open);
    off.host_values("TAPECTL_TAPE_NICE=\n");
    assert_eq!(off.run(&tape).sudo(), plain(&tape));

    // The wrapper names the three fixed things once each, and no other home.
    let text = read(OP);
    for line in [
        "SVC_USER=tapectl",
        "TAPECTL=/usr/bin/tapectl",
        "CONFIG=/etc/tapectl/config.toml",
        "set -- \"$TAPECTL\" --config \"$CONFIG\" \"$@\"",
    ] {
        assert_eq!(
            text.lines().filter(|l| l.trim_start() == line).count(),
            1,
            "{line}"
        );
    }
    assert!(
        !text.contains("TAPECTL_HOME="),
        "no home is baked or passed"
    );
}

/// An operator who names an archive gets that one: the host's config is not
/// given beside a `--home` (its `[paths]` would put the production archive in
/// that home's place) nor beside a `--config` (the program takes one). Held on
/// each route, and by the program itself, which is asked which home it chose.
#[test]
fn an_archive_the_operator_names_is_the_one_worked_on() {
    let dir = TempDir::new().unwrap();
    let old = dir.path().join("old");
    std::fs::create_dir(&old).unwrap();
    let home = old.to_str().unwrap();
    let config = old.join("config.toml");
    let config = config.to_str().unwrap();
    let (home_is, config_is) = (format!("--home={home}"), format!("--config={config}"));
    for named in [
        vec!["--home", home],
        vec![home_is.as_str()],
        vec!["--config", config],
        vec![config_is.as_str()],
    ] {
        for root in [Root::Open, Root::Closed] {
            let rig = Rig::new(root);
            for command in [&["volume", "retire", "L1"][..], &["volume", "verify", "L1"]] {
                for w in [
                    [&named[..], command].concat(),
                    [command, &named[..]].concat(),
                ] {
                    let r = rig.run(&w);
                    let ran = r.calls.last().unwrap();
                    assert!(
                        !ran.iter().any(|a| a == AS_SERVICE[2]),
                        "the host's archive beside {named:?}: {r:?}"
                    );
                    assert!(ran.ends_with(&w.iter().map(|a| a.to_string()).collect::<Vec<_>>()));
                }
            }
        }
        // The command it ran, by the real program.
        let w = [&named[..], &["status", "--json"]].concat();
        let r = Rig::new(Root::Open).run(&w);
        let sudo = r.sudo();
        assert_eq!(sudo, plain(&w));
        assert!(!sudo[0].contains(&AS_SERVICE[2]), "{sudo:?}");
        let o = Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .args(&sudo[0][4..])
            .env_remove("TAPECTL_HOME")
            .env("HOME", dir.path())
            .env("TAPECTL_HOME_POINTER", dir.path().join("none"))
            .env("TAPECTL_SYSTEM_CONFIG", dir.path().join("none"))
            .output()
            .unwrap();
        let said: serde_json::Value =
            serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {o:?}"));
        assert_eq!(said["home"], home, "{named:?}");
    }
}

/// tapectl's exit status is the wrapper's, raised or plain (`exec`): 75 is
/// "busy, retry" to whatever called it.
#[test]
fn the_exit_status_is_tapectls() {
    let rig = Rig::new(Root::Open);
    for rc in [0, 1, 2, 70, 75] {
        assert_eq!(
            rig.run_under(&["sh"], &["drive", "poll"], Some(rc)).code,
            rc
        );
        assert_eq!(rig.run_under(&["sh"], &["status"], Some(rc)).code, rc);
    }
}

/// The host's values: a missing file is the defaults; a line that is not
/// there leaves its default; the last line of a name wins; blanks and one
/// pair of quotes around a value are dropped, as systemd drops them when the
/// units read the same file; an empty nice never raises; with no ionice only
/// nice is used. Lines of other names are passed over.
#[test]
fn the_priority_is_the_hosts_and_a_missing_file_is_the_defaults() {
    let w = ["volume", "write", "L1"];
    let rig = Rig::new(Root::Open);
    assert!(!rig.defaults().exists());
    assert_eq!(rig.run(&w).sudo(), raised(&DEFAULT_PRIORITY, &w));

    let cases: &[(&str, &[&str])] = &[
        // The file setup writes (plan 3.5), values unquoted.
        (
            "TAPECTL_BACKUP_DIR=/var/backups/tapectl\nTAPECTL_BACKUP_KEEP=14\nTAPECTL_TAPE_NICE=-10\nTAPECTL_TAPE_IONICE=-c2 -n0\nTAPECTL_SETUP_ANSWERS=/etc/tapectl/home2.toml\n",
            &["nice", "-n", "-10", "ionice", "-c2", "-n0"],
        ),
        ("TAPECTL_TAPE_NICE=-5\n", &["nice", "-n", "-5", "ionice", "-c2", "-n0"]),
        ("TAPECTL_TAPE_IONICE=-c1 -n7\n", &["nice", "-n", "-10", "ionice", "-c1", "-n7"]),
        ("TAPECTL_TAPE_NICE=-20\nTAPECTL_TAPE_IONICE=-c 1 -n 0\n", &["nice", "-n", "-20", "ionice", "-c1", "-n0"]),
        ("TAPECTL_TAPE_NICE=19\nTAPECTL_TAPE_IONICE=-n 3 -c 2\n", &["nice", "-n", "19", "ionice", "-c2", "-n3"]),
        ("TAPECTL_TAPE_NICE=-10\nTAPECTL_TAPE_IONICE=-c3\n", &["nice", "-n", "-10", "ionice", "-c3"]),
        ("TAPECTL_TAPE_NICE=0\nTAPECTL_TAPE_IONICE=\n", &["nice", "-n", "0"]),
        ("TAPECTL_TAPE_NICE=-3\nTAPECTL_TAPE_NICE=-4\n", &["nice", "-n", "-4", "ionice", "-c2", "-n0"]),
        ("TAPECTL_TAPE_NICE=\"-7\"\nTAPECTL_TAPE_IONICE='-c2 -n1'\n", &["nice", "-n", "-7", "ionice", "-c2", "-n1"]),
        ("  TAPECTL_TAPE_NICE= -8 \t\r\nTAPECTL_TAPE_IONICE=\t-c2  -n2\r\n", &["nice", "-n", "-8", "ionice", "-c2", "-n2"]),
        // No newline at the end of the last line.
        ("# tapectl\n\nTAPECTL_TAPE_NICE=-6", &["nice", "-n", "-6", "ionice", "-c2", "-n0"]),
        // Another variable's name ending in ours, and ours as a value, are not ours.
        ("XTAPECTL_TAPE_NICE=5\n#TAPECTL_TAPE_NICE=6\nOTHER=TAPECTL_TAPE_NICE=7\n", &["nice", "-n", "-10", "ionice", "-c2", "-n0"]),
    ];
    for (text, priority) in cases {
        rig.host_values(text);
        let r = rig.run(&w);
        assert_eq!(r.sudo(), raised(priority, &w), "{text:?}: {r:?}");
        assert_eq!(r.stderr, "", "{text:?}");
    }

    // An empty nice: never raised, and nothing said. The ionice beside it is
    // not read, as the installer did not read it (`("", "-c9")` rendered).
    for text in [
        "TAPECTL_TAPE_NICE=\n",
        "TAPECTL_TAPE_NICE=\nTAPECTL_TAPE_IONICE=-c9\n",
        "TAPECTL_TAPE_NICE=\"\"\n",
    ] {
        rig.host_values(text);
        let r = rig.run(&w);
        assert_eq!(r.sudo(), plain(&w), "{text:?}");
        assert_eq!(r.tools(), ["sudo"], "{text:?}");
        assert_eq!(r.stderr, "", "{text:?}");
    }
}

/// A value the rules of `scripts/lib/install-values.sh` refuse is refused
/// here, for a tape command: the file, the variable and the value are named in
/// one line, the value reaches no command line, and the command runs as the
/// service user at normal priority (the guarantees ledger's G6: the priority
/// is never a reason to fail a write). Nothing is run as root, not even the
/// probe. The reasons are the installer's own
/// (`the_tape_priority_shapes_are_refused_by_reason`), then the words a
/// sourced file would have run.
#[test]
fn a_bad_value_is_refused_by_name_and_reaches_no_command_line() {
    let rig = Rig::new(Root::Open);
    let cases = [
        (
            "-21",
            "-c2 -n0",
            "TAPECTL_TAPE_NICE",
            "must be an integer from -20 to 19",
        ),
        (
            "20",
            "-c2 -n0",
            "TAPECTL_TAPE_NICE",
            "must be an integer from -20 to 19",
        ),
        ("-10", "-c2", "TAPECTL_TAPE_IONICE", "needs -n LEVEL"),
        ("-10", "-c3 -n7", "TAPECTL_TAPE_IONICE", "takes no -n level"),
        ("-10", "-c0", "TAPECTL_TAPE_IONICE", "needs -c 1 (realtime)"),
        ("-10", "-n4", "TAPECTL_TAPE_IONICE", "needs -c 1 (realtime)"),
        ("-10", "-c2 -n9", "TAPECTL_TAPE_IONICE", "-n must be 0-7"),
        (
            "-10",
            "-x",
            "TAPECTL_TAPE_IONICE",
            "takes only -c CLASS and -n LEVEL",
        ),
        ("-10", "-c", "TAPECTL_TAPE_IONICE", "-c needs a class"),
        ("-10", "-c2 -n", "TAPECTL_TAPE_IONICE", "-n needs a level"),
        (
            "-10",
            "-c 22 -n 0",
            "TAPECTL_TAPE_IONICE",
            "needs -c 1 (realtime)",
        ),
        (
            "-10",
            "-c2 -n0 -t",
            "TAPECTL_TAPE_IONICE",
            "takes only -c CLASS and -n LEVEL",
        ),
        // What a sourced file would run, or a command line would carry.
        (
            "$(touch INJECTED)",
            "-c2 -n0",
            "TAPECTL_TAPE_NICE",
            "must be an integer",
        ),
        (
            "`touch INJECTED`",
            "-c2 -n0",
            "TAPECTL_TAPE_NICE",
            "must be an integer",
        ),
        (
            "-10; touch INJECTED",
            "-c2 -n0",
            "TAPECTL_TAPE_NICE",
            "must be an integer",
        ),
        (
            "-10 -n 5",
            "-c2 -n0",
            "TAPECTL_TAPE_NICE",
            "must be an integer",
        ),
        ("--10", "-c2 -n0", "TAPECTL_TAPE_NICE", "must be an integer"),
        ("+5", "-c2 -n0", "TAPECTL_TAPE_NICE", "must be an integer"),
        ("1e1", "-c2 -n0", "TAPECTL_TAPE_NICE", "must be an integer"),
        ("*", "-c2 -n0", "TAPECTL_TAPE_NICE", "must be an integer"),
        (
            "-10",
            "-c2 -n0; touch INJECTED",
            "TAPECTL_TAPE_IONICE",
            "takes only -c CLASS and -n LEVEL",
        ),
        (
            "-10",
            "$(touch INJECTED)",
            "TAPECTL_TAPE_IONICE",
            "takes only -c CLASS and -n LEVEL",
        ),
        (
            "-10",
            "-c2 -n0 runuser -u root --",
            "TAPECTL_TAPE_IONICE",
            "takes only -c CLASS and -n LEVEL",
        ),
        (
            "-10",
            "-c *",
            "TAPECTL_TAPE_IONICE",
            "needs -c 1 (realtime)",
        ),
    ];
    let injected = rig.dir.path().join("INJECTED");
    for (nice, ionice, variable, why) in cases {
        rig.host_values(&format!(
            "TAPECTL_TAPE_NICE={nice}\nTAPECTL_TAPE_IONICE={ionice}\n"
        ));
        let bad = if variable == "TAPECTL_TAPE_NICE" {
            nice
        } else {
            ionice
        };
        for w in [&["volume", "write", "L1"][..], &["drive", "poll"]] {
            let r = rig.run(w);
            let at = format!("{nice:?} {ionice:?} {w:?}: {r:?}");
            assert_eq!(r.code, 0, "{at}");
            assert_eq!(r.sudo(), plain(w), "the plain form alone: {at}");
            assert_eq!(r.tools(), ["sudo"], "nothing as root: {at}");
            assert!(r.stderr.contains(variable), "names the variable: {at}");
            assert!(r.stderr.contains(why), "{why}: {at}");
            assert!(
                r.stderr.contains(&format!("'{bad}'")),
                "names the value: {at}"
            );
            assert!(
                r.stderr.contains(rig.defaults().to_str().unwrap()),
                "names the file: {at}"
            );
            assert!(
                r.stderr
                    .starts_with("tapectl-op: this tape command runs at NORMAL priority: "),
                "{at}"
            );
            assert_eq!(r.stderr.lines().count(), 1, "one notice: {at}");
            assert_eq!(r.stdout, "", "{at}");
        }
        assert!(
            !injected.exists(),
            "{nice:?} {ionice:?} was run as a command"
        );

        // A command that is not a tape command uses neither value, reads
        // neither, and runs as ever: the positive control of the refusal.
        let r = rig.run(&["status"]);
        assert_eq!(r.sudo(), plain(&["status"]), "{nice:?} {ionice:?}");
        assert_eq!((r.code, r.stderr.as_str()), (0, ""), "{nice:?} {ionice:?}");
    }
}

/// A value of another variable that a shell would run (the ledger's G6: a
/// backup folder named with `$(...)`) is text too: it is never run, and the
/// good priority values beside it still raise.
#[test]
fn a_command_in_another_value_of_the_file_is_never_run() {
    let rig = Rig::new(Root::Open);
    let w = ["volume", "write", "L1"];
    for bad in [
        "$(touch INJECTED)",
        "`touch INJECTED`",
        "/b; touch INJECTED",
    ] {
        rig.host_values(&format!(
            "TAPECTL_BACKUP_DIR={bad}\nTAPECTL_TAPE_NICE=-5\nTAPECTL_TAPE_IONICE=-c2 -n0\n"
        ));
        let r = rig.run(&w);
        assert_eq!(
            r.sudo(),
            raised(&["nice", "-n", "-5", "ionice", "-c2", "-n0"], &w),
            "{bad}"
        );
        assert_eq!(r.stderr, "", "{bad}");
        assert!(!rig.dir.path().join("INJECTED").exists(), "{bad} was run");
    }
}

/// A host's file that is there and cannot be read is not "no file": the
/// priority the host chose is not known, so a tape command is not raised to
/// the defaults; it runs at normal priority, and the notice names the file. A
/// directory in its place is the case no account can read, root included.
#[test]
fn a_file_that_cannot_be_read_is_not_a_missing_file() {
    let rig = Rig::new(Root::Open);
    std::fs::create_dir(rig.defaults()).unwrap();
    let w = ["volume", "verify", "L1"];
    let r = rig.run(&w);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(r.sudo(), plain(&w), "{r:?}");
    assert!(r.stderr.contains("NORMAL priority"), "{r:?}");
    assert!(
        r.stderr.contains(rig.defaults().to_str().unwrap()) && r.stderr.contains("can read"),
        "{r:?}"
    );
    let r = rig.run(&["status"]);
    assert_eq!(r.sudo(), plain(&["status"]));
}

/// Root's sudo refused (the sudoers rule setup offers gives the operator the
/// service user, never root): a tape command still RUNS, as the service user
/// at the caller's own priority, and says so on stderr; a command that is not
/// a tape command says nothing. With no terminal the password is not asked.
#[test]
fn the_raise_refused_falls_back_and_says_so() {
    let rig = Rig::new(Root::Closed);
    let w = ["volume", "write", "L1", "--yes"];
    let r = rig.run(&w);
    assert_eq!(r.code, 0, "{r:?}");
    let mut probe = vec!["-n"];
    probe.extend(DEFAULT_PRIORITY);
    probe.extend(["runuser", "-u", "tapectl", "--", "true"]);
    assert_eq!(
        r.sudo(),
        [probe, plain(&w).remove(0)],
        "the probe, refused, then the plain form: no `sudo -v` without a terminal"
    );
    assert_eq!(r.tools(), ["sudo", "sudo"], "nothing ran as root");
    assert!(
        r.stderr
            .starts_with("tapectl-op: this tape command runs at NORMAL priority"),
        "{r:?}"
    );
    assert_eq!(r.stderr.lines().count(), 1, "{r:?}");

    let r = rig.run(&["status"]);
    assert_eq!(r.sudo(), plain(&["status"]));
    assert_eq!(r.stderr, "");
}

/// Where the password may be asked, and nowhere else. On a terminal, a tape
/// command whose probe is refused asks root's sudo once (`sudo -v`), probes
/// again and is raised: the old wrapper's one question. A command that is not
/// a tape command never reaches `sudo -v`, on a terminal or off it, and a
/// refused question falls back with the notice.
#[test]
fn the_password_is_asked_once_on_a_terminal_for_a_tape_command_only() {
    let w = ["volume", "write", "L1"];
    let mut probe = vec!["-n"];
    probe.extend(DEFAULT_PRIORITY);
    probe.extend(["runuser", "-u", "tapectl", "--", "true"]);

    let rig = Rig::new(Root::AfterPassword);
    // Off a terminal the question cannot be asked: the fallback.
    let r = rig.run(&w);
    assert_eq!(r.sudo(), [probe.clone(), plain(&w).remove(0)], "{r:?}");

    let Some(r) = rig.run_on_a_terminal(&w) else {
        return;
    };
    assert_eq!(r.code, 0, "{r:?}");
    let mut want = vec![probe.clone(), vec!["-v"]];
    want.extend(raised(&DEFAULT_PRIORITY, &w));
    assert_eq!(
        r.sudo(),
        want,
        "probe, the one question, probe, the command"
    );
    assert!(!r.stdout.contains("NORMAL priority"), "{r:?}");

    // Not a tape command: one call, no question, whatever root's sudo is.
    let r = Rig::new(Root::AfterPassword)
        .run_on_a_terminal(&["status"])
        .unwrap();
    assert_eq!(r.sudo(), plain(&["status"]), "{r:?}");

    // The question refused: the fallback, and the notice on the terminal.
    let r = Rig::new(Root::Closed).run_on_a_terminal(&w).unwrap();
    assert_eq!(r.sudo(), [probe, vec!["-v"], plain(&w).remove(0)], "{r:?}");
    assert!(r.stdout.contains("NORMAL priority"), "{r:?}");
}

/// The shells this host has that can run a POSIX script.
fn shells() -> Vec<Vec<&'static str>> {
    let mut all = vec![vec!["sh"]];
    for name in ["dash", "bash"] {
        if on_path(name).is_some() {
            all.push(vec![name]);
        }
    }
    if on_path("busybox").is_some() {
        all.push(vec!["busybox", "sh"]);
    }
    all
}

/// POSIX sh, not one shell's dialect: under every shell this host has, the
/// wrapper makes the same calls and the same refusals.
#[test]
fn every_shell_reads_it_alike() {
    let values = [
        None,
        Some("TAPECTL_TAPE_NICE=-5\nTAPECTL_TAPE_IONICE= \"-c 1 -n 4\" \r\n"),
        Some("TAPECTL_TAPE_NICE=\n"),
        Some("TAPECTL_TAPE_NICE=-10\nTAPECTL_TAPE_IONICE=-c2 -n0 *\n"),
        Some("TAPECTL_TAPE_NICE=1 2\n"),
    ];
    let commands = [
        "volume write L1 --yes",
        "--home /x volume --json verify L1",
        "restore raw-volume L1 /out",
        "volume info write",
        "status",
    ];
    let all = shells();
    assert_eq!(all[0], ["sh"]);
    let mut seen: Vec<(i32, Vec<Vec<String>>, String)> = Vec::new();
    for (i, shell) in all.iter().enumerate() {
        let mut at = 0;
        for root in [Root::Open, Root::Closed] {
            let rig = Rig::new(root);
            for v in values {
                match v {
                    Some(text) => {
                        rig.host_values(text);
                    }
                    None => assert!(!rig.defaults().exists()),
                }
                for line in commands {
                    let r = rig.run_under(shell, &words(line), None);
                    // The file's path is the rig's own; its name is enough.
                    let said = r.stderr.replace(rig.dir.path().to_str().unwrap(), "RIG");
                    let got = (r.code, r.calls, said);
                    if i == 0 {
                        seen.push(got);
                    } else {
                        assert_eq!(got, seen[at], "{shell:?} against sh: {line} with {v:?}");
                    }
                    at += 1;
                }
            }
        }
    }
    // Positive control: the cases really differ, so "alike" is not "all empty".
    assert!(seen
        .iter()
        .any(|(_, calls, said)| calls.len() == 1 && said.contains("TAPECTL_TAPE_IONICE")));
    assert!(seen.iter().any(|(_, calls, _)| calls.len() == 8));
    assert!(seen
        .iter()
        .any(|(_, _, said)| said.contains("NORMAL priority")));
}

/// The seam is one variable, named as a seam where it is read, and without it
/// the file is `/etc/default/tapectl`. The file is read, never sourced.
#[test]
fn the_hosts_file_is_etc_default_tapectl_and_is_never_sourced() {
    let text = read(OP);
    let code: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .collect();
    assert!(
        code.contains(&"DEFAULTS=${TAPECTL_OP_DEFAULTS:-/etc/default/tapectl}"),
        "{code:?}"
    );
    let seam = text
        .lines()
        .position(|l| l.starts_with("DEFAULTS="))
        .unwrap();
    assert!(
        text.lines().collect::<Vec<_>>()[..seam]
            .iter()
            .rev()
            .take_while(|l| l.starts_with('#'))
            .any(|l| l.contains("TAPECTL_OP_DEFAULTS") && l.contains("TEST SEAM")),
        "the seam is named in the comment above it"
    );
    for l in &code {
        assert!(
            !l.starts_with(". ") && !l.starts_with("source ") && !l.contains("eval "),
            "the file is read as text: {l}"
        );
    }
    assert!(
        code.contains(&"done <\"$DEFAULTS\""),
        "read by a loop: {code:?}"
    );
}

/// The seam is the only thing the environment chooses. The wrapper's own
/// variable names, the names of the host's file and a tapectl home, all set
/// in the caller's environment, change no call. Positive control: the seam
/// does.
#[test]
fn the_callers_environment_chooses_nothing_but_through_the_seam() {
    let rig = Rig::new(Root::Open);
    let hostile = [
        ("SVC_USER", "root"),
        ("TAPECTL", "/bin/false"),
        ("CONFIG", "/tmp/other.toml"),
        ("DEFAULTS", "/tmp/other-defaults"),
        ("TAPE_NICE", "-20"),
        ("TAPE_IONICE", "-c1 -n0"),
        ("IO_C", "-c1"),
        ("IO_N", "-n7"),
        ("TAPECTL_TAPE_NICE", "5"),
        ("TAPECTL_TAPE_IONICE", "-c3"),
        ("TAPECTL_HOME", "/tmp/other-home"),
        ("TAPECTL_BIN", "/bin/false"),
        ("tape", "1"),
        ("first", "volume"),
        ("second", "write"),
    ];
    for line in ["volume write L1", "status", "unit list"] {
        let w = words(line);
        let clean = rig.run(&w);
        let mut c = rig.command("setsid");
        c.arg("-w").arg("sh").arg(repo().join(OP)).args(&w);
        for (k, v) in hostile {
            c.env(k, v);
        }
        let r = rig.finish(c);
        assert_eq!(r.calls, clean.calls, "{line}");
        assert_eq!((r.code, r.stderr), (0, String::new()), "{line}");
    }
    let w = ["volume", "write", "L1"];
    assert_eq!(rig.run(&w).sudo(), raised(&DEFAULT_PRIORITY, &w));
    rig.host_values("TAPECTL_TAPE_NICE=-3\n");
    assert_eq!(
        rig.run(&w).sudo(),
        raised(&["nice", "-n", "-3", "ionice", "-c2", "-n0"], &w),
        "the seam's file is the one read"
    );
}

/// `TAPECTL_HOME` outranks `--config` (the guarantees ledger's G19), so the
/// caller's never reaches a `sudo`, whatever that sudo's rules would keep: on
/// the raised route, the plain one, and the fallback. The raised route drops
/// it again beside the program (`raised`, above). Positive control: the same
/// stub, called without the wrapper, sees the variable.
#[test]
fn the_callers_tapectl_home_reaches_no_sudo() {
    let mut routes = 0;
    for (root, line, calls) in [
        (Root::Open, "volume write L1", 2),
        (Root::Open, "status", 1),
        (Root::Closed, "volume write L1", 2),
    ] {
        let rig = Rig::new(root);
        let mut c = rig.command("setsid");
        c.arg("-w").arg("sh").arg(repo().join(OP)).args(words(line));
        c.env("TAPECTL_HOME", "/tmp/other-home");
        let r = rig.finish(c);
        assert_eq!(r.code, 0, "{r:?}");
        assert_eq!(r.homes, vec!["unset"; calls], "{root:?} {line}: {r:?}");
        routes += 1;
    }
    assert_eq!(routes, 3);

    let rig = Rig::new(Root::Open);
    let stub = rig.dir.path().join("bin").join("sudo");
    let mut c = rig.command(stub.to_str().unwrap());
    c.args(["-u", "tapectl", "-H", "true"])
        .env("TAPECTL_HOME", "/tmp/other-home");
    assert_eq!(rig.finish(c).homes, ["set:/tmp/other-home"]);
}

/// `sh -n` under every shell, and shellcheck with nothing to say where it is
/// installed (as `tests/heir_restore.rs` lints RESTORE.sh).
#[test]
fn lint_the_wrapper_parses_and_shellcheck_is_clean() {
    let text = read(OP);
    assert!(text.starts_with("#!/bin/sh\n"), "a POSIX sh script");
    for shell in shells() {
        let o = Command::new(shell[0])
            .args(&shell[1..])
            .arg("-n")
            .arg(repo().join(OP))
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{shell:?} -n: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let Some(shellcheck) = on_path("shellcheck") else {
        eprintln!("SKIPPED: `shellcheck` is not installed on this host");
        return;
    };
    let o = Command::new(shellcheck)
        .args(["-s", "sh"])
        .arg(repo().join(OP))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
}

/// The stubs are what the tests read through, so they are shown to work: a
/// rig of each kind answers `sudo` the way its name says.
#[test]
fn the_rig_answers_as_its_kind_says() {
    // The stub by its own path: this is the one place a test starts `sudo`
    // itself, and it must never be the host's.
    let probe = |rig: &Rig, args: &[&str]| -> i32 {
        let stub = rig.dir.path().join("bin").join("sudo");
        let mut c = rig.command(stub.to_str().unwrap());
        c.args(args);
        rig.finish(c).code
    };
    let open = Rig::new(Root::Open);
    assert_eq!(probe(&open, &["-n", "true"]), 0);
    assert_eq!(
        probe(&open, &["-n", "false"]),
        1,
        "root's command really runs"
    );
    let closed = Rig::new(Root::Closed);
    assert_eq!(probe(&closed, &["-n", "true"]), 1);
    assert_eq!(probe(&closed, &["-v"]), 1);
    assert_eq!(
        probe(&closed, &["-u", "tapectl", "-H", "false"]),
        0,
        "recorded, not run"
    );
    let asks = Rig::new(Root::AfterPassword);
    assert_eq!(probe(&asks, &["-n", "true"]), 1);
    assert_eq!(probe(&asks, &["-v"]), 0);
    assert_eq!(probe(&asks, &["-n", "true"]), 0);
}
