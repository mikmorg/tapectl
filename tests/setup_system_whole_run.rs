//! `tapectl setup --system`, the thirteen steps as one run: every real step,
//! through the driver, on a host that behaves like one
//! (`common/system_host.rs`; the plan's 5 and 14).
//!
//! Each step has its own tests against a scripted host. These hold the steps
//! to each other and the operator's half to the service user's: what one step
//! writes, the next reads, and a second run finds everything done.

use clap::Parser;
use tapectl::cli::{Cli, Commands};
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
    let mut world = stock_world();
    let args = stock(&world, &key());
    world.run(&strs(&args)).ok();
    let after = world.host.whole();
    let second = world.run(&strs(&args)).ok();
    assert_eq!(second.not_done(), ["check", "next"]);
    assert_eq!(second.changes, LOOKS_BY_COMMANDS);
    assert_eq!(world.host.whole(), after);
}
