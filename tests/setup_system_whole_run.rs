//! `tapectl setup --system`, the thirteen steps as one run: every real step,
//! through the driver, on a host that behaves like one
//! (`common/system_host.rs`; the plan's 5 and 14).
//!
//! Each step has its own tests against a scripted host. These hold the steps
//! to each other and the operator's half to the service user's: what one step
//! writes, the next reads, and a second run finds everything done.

use clap::Parser;
use tapectl::cli::{Cli, Commands};
use tapectl::setup::system::places::Unit;
use tapectl::setup::system::transcript::Transcript;
use tapectl::setup::system::{self, Invocation, SetupError};
use tapectl::setup::{Facts, Mode};
use tapectl::startup::HomeSource;

#[path = "common/system_host.rs"]
#[allow(dead_code)]
mod system_host;

use system_host::{Node, SimHost, OPERATOR};

/// What a run on a finished host still runs: step 11's checks, which are never
/// "already done", and which change nothing.
const LOOKS_BY_COMMANDS: [&str; 3] = [
    "tapectl config check",
    "tapectl db fsck",
    "operator: tapectl status",
];

/// The service user's half refuses root, whoever's folder it is.
fn is_root() -> bool {
    let root = nix::unistd::geteuid().is_root();
    if root {
        eprintln!("skipped: setup-service refuses root");
    }
    root
}

/// A host, in a folder that goes with it.
struct World {
    host: SimHost,
    _dir: tempfile::TempDir,
}

/// What one run came to.
struct Run {
    result: Result<(), SetupError>,
    said: Vec<String>,
    changes: Vec<String>,
}

impl Run {
    fn ok(self) -> Run {
        if let Err(e) = &self.result {
            panic!("{e}");
        }
        self
    }

    /// The steps that did not say "already done", by name.
    fn not_done(&self) -> Vec<String> {
        let mut steps = Vec::new();
        for line in &self.said {
            if let Some((_, name)) = line
                .strip_prefix("step ")
                .and_then(|rest| rest.split_once(": "))
            {
                steps.push(name.to_string());
            } else if line.starts_with("  already done: ") {
                steps.pop();
            }
        }
        steps
    }
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        World {
            host: SimHost::new(dir.path()),
            _dir: dir,
        }
    }

    fn p(&self, path: &str) -> String {
        self.host.root.join(path).display().to_string()
    }

    /// `tapectl setup --system ARGS`, a person's answers in `input`.
    fn run_with(&mut self, args: &[&str], input: &str) -> Run {
        let line = ["tapectl", "setup", "--system"];
        let cli = Cli::try_parse_from(line.iter().chain(args)).unwrap_or_else(|e| panic!("{e}"));
        let mode = Mode::choose(cli.dry_run, cli.yes);
        let Commands::Setup(setup) = cli.command else {
            unreachable!()
        };
        let flags = setup.system_flags().unwrap();
        let facts = Facts {
            user: "op".into(),
            euid: OPERATOR,
            user_home: self.host.root.join("home/op"),
            groups: self
                .host
                .groups
                .values()
                .filter(|g| self.host.login_groups.contains(&g.gid))
                .map(|g| g.name.clone())
                .collect(),
            path_var: "".into(),
            unit_dir: self.host.root.join("home/op/units"),
            by_id_dir: self.host.by_id_dir(),
            tapectl_exe: self.host.places.program(),
            stdin_is_terminal: true,
            linger: false,
        };
        let transcript = Transcript::new();
        self.host.transcript = transcript.clone();
        self.host.yes = mode == Mode::Yes;
        self.host.dry_run = mode == Mode::DryRun;
        self.host.ran.clear();
        let arguments: Vec<String> = line[1..]
            .iter()
            .chain(args)
            .map(|w| w.to_string())
            .collect();
        let places = self.host.places.clone();
        let cwd = self.host.root.join("home/op");
        let result = system::run(
            &flags,
            Invocation {
                arguments: &arguments,
                cwd: &cwd,
                home_source: &HomeSource::Default,
                build: "the test's build",
                version: tapectl::build_info::PKG_VERSION,
            },
            &places,
            &facts,
            mode,
            &mut self.host,
            &transcript,
            &mut input.as_bytes(),
        );
        printed_commands_parse(&transcript.lines());
        Run {
            result,
            said: transcript.lines(),
            changes: self.host.changes(),
        }
    }

    fn run(&mut self, args: &[&str]) -> Run {
        self.run_with(args, "")
    }
}

/// The words of a shell line, single quotes taken off.
fn words(line: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '\'' => quoted = !quoted,
            ' ' if !quoted => words.push(String::new()),
            c => words.last_mut().unwrap().push(c),
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// The notes of every release, as the package has them: name and text.
fn release_notes() -> Vec<(String, String)> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/releases");
    let all = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    all.filter(|p| p.extension().is_some_and(|e| e == "md"))
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

/// Each `tapectl` and `tapectl-op` command a run printed for a person, in
/// backticks or on a line of its own, is one the program takes. A release's
/// notes, which an upgrade shows, are not setup's words: they name commands
/// in passing.
fn printed_commands_parse(said: &[String]) {
    let notes = release_notes();
    let of_the_notes = |line: &str| {
        let mut lines = notes.iter().flat_map(|(_, text)| text.lines());
        lines.any(|l| l.trim() == line.trim())
    };
    for line in said {
        if of_the_notes(line) {
            continue;
        }
        let spans = line.split('`').skip(1).step_by(2);
        // What is to be typed is set in; a sentence is not, or less.
        let alone = line.strip_prefix("    ").map(str::trim);
        for command in spans.chain(alone) {
            // A remark may follow a line of its own after two spaces.
            let command = command.split("  ").next().unwrap();
            if command.starts_with("tapectl ") || command.starts_with("tapectl-op ") {
                if let Err(e) = Cli::try_parse_from(words(command)) {
                    assert_eq!(e.exit_code(), 0, "`{command}`: {e}");
                }
            }
        }
    }
}

/// A stock host's flags under `--yes`: all it has to be told.
fn stock(world: &World, key: &str) -> Vec<String> {
    let photos = world.p("srv/photos");
    [
        "--yes",
        "--operator-sudo",
        "--generation",
        "LTO-6",
        "--escrow-public-key",
        key,
        "--location",
        "home",
        "--location",
        "bank",
        "--tenant",
        "family",
        "--collection",
        "photos",
        "--collection-root",
        &photos,
        "--rehearse-serial",
        "TEST01",
    ]
    .map(String::from)
    .to_vec()
}

fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

fn stock_world() -> World {
    let mut world = World::new();
    let closed = Node::new(OPERATOR, OPERATOR, 0o750);
    let photos = world.host.root.join("srv/photos");
    world.host.put(&photos, closed.clone(), None);
    world.host.put(photos.join("2024"), closed, None);
    let picture = Node::new(OPERATOR, OPERATOR, 0o640);
    world
        .host
        .put(photos.join("2024/a.jpg"), picture, Some("a"));
    world
}

fn key() -> String {
    tapectl::crypto::keys::generate_keypair().public_key
}

#[test]
fn a_stock_host_under_yes_is_set_up_and_a_second_run_changes_nothing() {
    if is_root() {
        return;
    }
    let mut world = stock_world();
    let args = stock(&world, &key());
    world.run(&strs(&args)).ok();
    // `status` finds the record of the rehearsal the run made, as the next
    // run does.
    let status = world.host.tapectl(&["--json", "status"]).output().unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["rehearsed"], serde_json::json!(true));
    let after = world.host.whole();
    let second = world.run(&strs(&args)).ok();
    assert_eq!(second.not_done(), ["check", "next"]);
    assert_eq!(second.changes, LOOKS_BY_COMMANDS);
    assert_eq!(world.host.whole(), after);
}

/// home2's mounts and its two closed filesystems, and `contrib/hosts/home2.toml`
/// with each path under this test's folder. The answers file's name.
fn home2_world() -> (World, String) {
    let mut world = World::new();
    let root = world.host.root.clone();
    let at = |path: &str| root.join(path);
    for (n, (dir, source, disks, mode)) in [
        ("srv/archive_meta", "/dev/mapper/meta", "sda", 0o750),
        ("srv/acache", "/dev/md5", "sdb sdc", 0o710),
        ("srv/local_backup", "/dev/mapper/backup", "sdc sdd", 0o755),
    ]
    .into_iter()
    .enumerate()
    {
        world.host.put(at(dir), Node::new(0, 0, mode), None);
        let number = format!("253:{n}");
        world.host.mounts.push((at(dir), source.into(), number));
        let disks = disks.split(' ').map(String::from).collect();
        world.host.disks.insert(source.into(), disks);
    }
    world.host.add_drive("scsi-HUJ808A5L4-nst", 98);
    // The tar home2 built for itself.
    world.host.folders_above(&at("usr/local/bin/tar"));
    let tar = at("bin/tar").canonicalize().unwrap();
    std::os::unix::fs::symlink(tar, at("usr/local/bin/tar")).unwrap();
    let mut text = include_str!("../contrib/hosts/home2.toml").to_string();
    for path in ["/srv/", "/usr/local/bin/tar", "/dev/tape/by-id/"] {
        assert!(text.contains(&format!("\"{path}")), "{path}");
        text = text.replace(&format!("\"{path}"), &format!("\"{}{path}", root.display()));
    }
    let file = at("usr/share/tapectl/hosts/home2.toml");
    world.host.put(&file, Node::new(0, 0, 0o644), Some(&text));
    (world, file.display().to_string())
}

fn home2_args<'a>(file: &'a str, key: &'a str) -> Vec<&'a str> {
    vec![
        "--answers",
        file,
        "--operator-sudo",
        "--generation",
        "LTO-6",
        "--escrow-public-key",
        key,
        "--rehearse-serial",
        "TEST01",
    ]
}

#[test]
fn home2s_answers_file_sets_it_up_and_a_second_run_changes_nothing() {
    if is_root() {
        return;
    }
    let (mut world, file) = home2_world();
    let key = key();
    let mut args = home2_args(&file, &key);
    args.push("--yes");
    world.run(&args).ok();
    let after = world.host.whole();
    let second = world.run(&args).ok();
    assert_eq!(second.not_done(), ["check", "next"]);
    assert_eq!(second.changes, LOOKS_BY_COMMANDS);
    assert_eq!(world.host.whole(), after);
    // After the next login, and with nothing but the file the host records.
    world.host.new_login();
    let third = world.run(&["--yes", "--answers", &file]).ok();
    assert_eq!(third.not_done(), ["check", "next"]);
    assert_eq!(third.changes, LOOKS_BY_COMMANDS);
    assert_eq!(world.host.whole(), after);
}

#[test]
fn home2_under_a_persons_answers() {
    if is_root() {
        return;
    }
    let (mut world, file) = home2_world();
    let key = key();
    let args = home2_args(&file, &key);
    world.run_with(&args, &"y\n".repeat(60)).ok();
    let after = world.host.whole();
    let second = world.run_with(&args, "").ok();
    assert_eq!(second.not_done(), ["check", "next"]);
    assert_eq!(second.changes, LOOKS_BY_COMMANDS);
    assert_eq!(world.host.whole(), after);
}

#[test]
fn a_dry_run_changes_nothing_on_the_empty_host_and_on_the_finished_one() {
    if is_root() {
        return;
    }
    let (mut world, file) = home2_world();
    let key = key();
    let mut args = home2_args(&file, &key);
    let empty = world.host.whole();
    args.push("--dry-run");
    let dry = world.run(&args).ok();
    assert_eq!(dry.changes, [""; 0]);
    assert_eq!(world.host.whole(), empty);
    args.pop();
    args.push("--yes");
    world.run(&args).ok();
    let after = world.host.whole();
    args.pop();
    args.push("--dry-run");
    let dry = world.run(&args).ok();
    assert_eq!(dry.not_done(), ["check", "next"]);
    assert_eq!(dry.changes, [""; 0]);
    assert_eq!(world.host.whole(), after);
}

/// What two hosts set up with the same answers have alike: everything but the
/// content of what holds a time, a key made there, or the folder's own name.
fn alike(world: &World) -> Vec<String> {
    let root = world.host.root.display().to_string();
    let mut all = Vec::new();
    for (name, what) in world.host.whole() {
        let path = world.host.root.join(&name);
        let text = std::fs::read_to_string(&path).ok();
        let ours = name.starts_with("etc/").then_some(text).flatten();
        let what = match ours {
            Some(text) => format!("{}\n{text}", what.lines().next().unwrap()),
            None => what
                .lines()
                .filter(|l| l.len() < 60)
                .collect::<Vec<_>>()
                .join("\n"),
        };
        all.push(format!("{name}: {what}").replace(&root, ""));
    }
    let mut state = world.host.tapectl(&["setup-service", "state"]);
    let state = String::from_utf8(state.output().unwrap().stdout).unwrap();
    let times = |l: &&str| !l.contains("\"at\"") && !l.contains("made_at");
    let state: Vec<&str> = state.lines().filter(times).collect();
    all.push(state.join("\n").replace(&root, ""));
    all
}

#[test]
fn a_run_stopped_after_each_step_ends_in_the_same_host() {
    if is_root() {
        return;
    }
    let key = key();
    let mut whole = stock_world();
    let args = stock(&whole, &key);
    whole.run(&strs(&args)).ok();
    let mut parts = stock_world();
    let args = stock(&parts, &key);
    for step in system::steps::all() {
        let mut args = strs(&args);
        args.extend(["--through", step.name()]);
        let run = parts.run(&args).ok();
        // What the runs before did is done: only this one step had to run.
        let not_done: Vec<String> = run.not_done();
        let left: Vec<&String> = not_done.iter().filter(|name| *name != "check").collect();
        assert!(left.len() <= 1, "{left:?}");
    }
    assert_eq!(alike(&parts), alike(&whole));
}

#[test]
fn a_run_stopped_after_each_change_ends_in_the_same_host() {
    if is_root() {
        return;
    }
    let key = key();
    let (mut whole, file) = home2_world();
    let mut args = home2_args(&file, &key);
    args.push("--yes");
    whole.run(&args).ok();
    let (mut parts, file) = home2_world();
    let mut args = home2_args(&file, &key);
    args.push("--yes");
    let mut budget = 1;
    let mut runs = 0;
    loop {
        let before = parts.host.whole();
        parts.host.changes_left = Some(budget);
        let run = parts.run(&args);
        parts.host.changes_left = None;
        runs += 1;
        match run.result {
            Ok(()) => break,
            Err(e) => assert!(e.to_string().contains("the machine stopped"), "{e}"),
        }
        // Lines that are given all over again after a stop need the more room.
        budget = if parts.host.whole() == before {
            budget + 1
        } else {
            1
        };
        assert!(
            budget < 12 && runs < 120,
            "no way on after {:?}",
            run.changes
        );
    }
    assert_eq!(alike(&parts), alike(&whole));
}

/// The finished host of `args` with the mark an upgrade's package leaves.
fn upgraded(args: &[String], world: &mut World) {
    world.run(&strs(args)).ok();
    let version = tapectl::build_info::PKG_VERSION;
    let mark = format!("2.4.0 {version} 2026-12-27T10:00:00Z\n");
    let place = world.host.places.upgrade_pending();
    world.host.put(place, Node::new(0, 0, 0o644), Some(&mark));
    let dir = world.host.places.release_notes_dir();
    for (name, text) in release_notes() {
        let node = Node::new(0, 0, 0o644);
        world.host.put(dir.join(name), node, Some(&text));
    }
    // The kit is the old program's.
    let kit = world.host.places.heir_kit_dir();
    if kit.exists() {
        let name = |version: &str| kit.join(format!("tapectl-{version}"));
        std::fs::rename(name(version), name("2.4.0")).unwrap();
    }
    // The new program has not been rehearsed here.
    let state = world.host.state_dir().join("rehearsals");
    std::fs::remove_dir_all(state).unwrap();
}

/// Which of [`PARTS`] a run did, in order.
fn asks(run: &Run) -> Vec<&'static str> {
    let part = |line: &String| PARTS.into_iter().find(|part| line.contains(part));
    run.changes.iter().filter_map(part).collect()
}

/// What the finish of an upgrade has the archive do, in order.
const PARTS: [&str; 3] = [
    "rehearse --device",
    "tapectl key escrow-kit",
    "tapectl db backup",
];

#[test]
fn an_upgrade_is_finished_with_the_real_steps() {
    if is_root() {
        return;
    }
    let mut world = stock_world();
    let args = stock(&world, &key());
    upgraded(&args, &mut world);
    let run = world.run(&["--yes", "--rehearse-serial", "TEST02"]).ok();
    assert!(!world.host.places.upgrade_pending().exists());
    assert_eq!(asks(&run), PARTS);
    let after = world.host.whole();
    let next = world.run(&strs(&args)).ok();
    assert_eq!(next.not_done(), ["check", "next"]);
    assert_eq!(world.host.whole(), after);
}

#[test]
fn an_upgrade_of_an_archive_with_no_escrow_key_is_finished_too() {
    if is_root() {
        return;
    }
    let mut world = stock_world();
    let mut args = stock(&world, "");
    let at = args
        .iter()
        .position(|w| w == "--escrow-public-key")
        .unwrap();
    args.drain(at..at + 2);
    args.push("--no-escrow".into());
    upgraded(&args, &mut world);
    let run = world.run(&["--yes", "--rehearse-serial", "TEST02"]).ok();
    assert!(!world.host.places.upgrade_pending().exists());
    assert_eq!(asks(&run), [PARTS[0], PARTS[2]]);
    let after = world.host.whole();
    let next = world.run(&strs(&args)).ok();
    assert_eq!(next.not_done(), ["check", "next"]);
    assert_eq!(world.host.whole(), after);
}

/// Steps 3 and 6 both write `/etc/default/tapectl` and the drive poll's
/// drop-in: a value given for one of them is written once and stays.
#[test]
fn a_changed_priority_is_written_once() {
    if is_root() {
        return;
    }
    let mut world = stock_world();
    let args = stock(&world, &key());
    let args = strs(&args);
    world.run(&args).ok();
    let files = [
        world.host.places.defaults_file(),
        world.host.places.unit_dropin(Unit::DrivePoll),
    ];
    let mut wanted: Vec<String> = files
        .iter()
        .map(|file| format!("install {}", file.display()))
        .collect();
    wanted.push("systemctl daemon-reload".into());
    wanted.extend(LOOKS_BY_COMMANDS.map(String::from));
    for nice in ["-5", ""] {
        let mut with = args.clone();
        with.extend(["--tape-nice", nice]);
        assert_eq!(world.run(&with).ok().changes, wanted, "{nice:?}");
        let after = world.host.whole();
        assert_eq!(world.run(&with).ok().changes, LOOKS_BY_COMMANDS);
        assert_eq!(world.run(&args).ok().changes, LOOKS_BY_COMMANDS);
        assert_eq!(world.host.whole(), after);
    }
}

/// `/etc/tapectl` is root's and holds the old pointer, so no one can be asked
/// what the archive is before step 1 has put that right.
#[test]
fn a_host_an_older_install_left_is_put_right_and_set_up() {
    if is_root() {
        return;
    }
    let mut world = stock_world();
    let folder = world.host.places.config_dir();
    world.host.put(&folder, Node::new(0, 0, 0o755), None);
    let old = world.p("srv/old");
    world.host.put(&old, Node::new(0, 0, 0o755), None);
    let pointer = world.host.places.old_pointer();
    let text = format!("{old}\n");
    world
        .host
        .put(&pointer, Node::new(0, 0, 0o644), Some(&text));
    let args = stock(&world, &key());
    let args = strs(&args);
    let before = world.host.whole();
    let mut dry = args.clone();
    dry[0] = "--dry-run";
    world.run(&dry).ok();
    assert_eq!(world.host.whole(), before);
    world.run_with(&args[1..], &"\n".repeat(60)).ok();
    assert!(!pointer.exists());
    // Return is no answer to what erases a cartridge.
    let second = world.run(&args).ok();
    assert_eq!(second.not_done(), ["check", "rehearsal", "next"]);
    let after = world.host.whole();
    let third = world.run(&args).ok();
    assert_eq!(third.not_done(), ["check", "next"]);
    assert_eq!(world.host.whole(), after);
}

/// Nothing on the command line: each question is asked, and the answers of one
/// run are what the next one finds.
#[test]
fn a_person_with_no_flags_is_asked() {
    if is_root() {
        return;
    }
    let mut world = stock_world();
    let answers = "\n".repeat(9) + "LTO-6\n\n\n\ny\n" + &key() + &"\n".repeat(80);
    world.run_with(&[], &answers).ok();
    let after = world.host.whole();
    let second = world.run_with(&[], &"\n".repeat(80)).ok();
    assert_eq!(second.not_done(), ["check", "rehearsal", "next"]);
    assert_eq!(second.changes, LOOKS_BY_COMMANDS);
    assert_eq!(world.host.whole(), after);
}
