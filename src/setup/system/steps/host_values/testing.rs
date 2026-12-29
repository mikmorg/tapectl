//! What the tests of steps 6 to 9 share: a host the first five steps were
//! run on, and the calls a step made on it as short lines.

use std::path::Path;

use super::super::super::answers::{Answers, OnHost, Resolved, SystemFlags};
use super::super::super::host::{display_line, Account, Call, FakeHost, FileStat, Output};
use super::super::super::places::{SystemPlaces, SERVICE_USER};
use super::super::super::state::{
    ArchiveState, CatalogFacts, CatalogState, ConfigFacts, ConfigState, LocationFacts, PathsFacts,
};
use super::super::super::transcript::Transcript;
use super::super::super::values::CheckedPath;
use super::super::super::ServiceSide;
use super::super::{Cx, Step, StepError, StepState};
use crate::setup::{Ask, Facts, Mode};

/// The service user's uid here.
pub(in super::super) const SERVICE_UID: u32 = 990;

const SERVICE_PREFIX: &str =
    "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml ";

pub(in super::super) struct World {
    pub host: FakeHost,
    pub state: ArchiveState,
    pub side: ServiceSide,
    pub flags: SystemFlags,
    pub mode: Mode,
    /// What the person types: yes twice, unless a test says otherwise.
    pub input: String,
    file: Option<String>,
    transcript: Transcript,
    facts: Facts,
}

impl World {
    /// The package is there and step 1 has run; nothing else has.
    pub fn bare() -> World {
        let transcript = Transcript::new();
        let mut host = FakeHost::new(SystemPlaces::host());
        host.with_stat("/run/systemd/system", FileStat::dir(0, 0, 0o755));
        host.set_transcript(transcript.clone());
        host.with_user(Account {
            name: SERVICE_USER.into(),
            uid: SERVICE_UID,
            gid: SERVICE_UID,
            home: "/var/lib/tapectl".into(),
            shell: "/usr/sbin/nologin".into(),
        });
        World {
            host,
            state: ArchiveState::default(),
            side: ServiceSide::Ready,
            flags: SystemFlags::default(),
            mode: Mode::Ask,
            input: "y\ny\n".into(),
            file: None,
            transcript,
            facts: Facts {
                user: "op".into(),
                euid: 1000,
                user_home: "/home/op".into(),
                groups: vec!["op".into()],
                path_var: "".into(),
                unit_dir: "/nonexistent".into(),
                by_id_dir: "/nonexistent".into(),
                tapectl_exe: "/usr/bin/tapectl".into(),
                stdin_is_terminal: true,
                linger: false,
            },
        }
    }

    /// Steps 1 to 5 were run: a config with every value at the program's
    /// default, and a catalog with the operator `op` and an escrow key.
    pub fn made() -> World {
        let mut world = World::bare();
        world.state.config = ConfigState::Loaded(Box::new(ConfigFacts {
            staging_dir: "/var/lib/tapectl/staging".into(),
            ..super::program_defaults()
        }));
        world.state.paths = Some(PathsFacts {
            state: Some("/var/lib/tapectl".into()),
            logs: Some("/var/log/tapectl".into()),
        });
        world.state.state_dir_exists = true;
        world.state.catalog = CatalogState::Current { schema: 40 };
        world.state.archive = Some(CatalogFacts {
            operator: Some("op".into()),
            escrow_key: true,
            tenants: vec!["op".into()],
            heir_kit_made_at: Some("2027-01-02 03:04:05".into()),
            ..CatalogFacts::default()
        });
        world
    }

    /// A dry run of a host the package is not on: no one could be asked.
    pub fn not_ready() -> World {
        let mut world = World::bare();
        world.side = ServiceSide::NoConfigFolder;
        world.mode = Mode::DryRun;
        world
    }

    /// The answers file's text.
    pub fn file(&mut self, text: &str) {
        self.file = Some(text.to_string());
    }

    pub fn config(&mut self) -> &mut ConfigFacts {
        match &mut self.state.config {
            ConfigState::Loaded(facts) => facts,
            other => panic!("no config: {other:?}"),
        }
    }

    pub fn catalog(&mut self) -> &mut CatalogFacts {
        self.state.archive.as_mut().expect("a catalog")
    }

    pub fn locations(&mut self, names: &[&str]) {
        self.catalog().locations = names
            .iter()
            .map(|name| LocationFacts {
                name: name.to_string(),
                kind: "shelf".into(),
            })
            .collect();
    }

    /// `/etc/default/tapectl`.
    pub fn defaults_file(&mut self, text: &str) {
        self.host.with_file("/etc/default/tapectl", text);
    }

    pub fn service_ok(&mut self, args: &[&str]) {
        self.host.script_service(args, Output::ok(""));
    }

    pub fn root_ok(&mut self, argv: &[&str]) {
        self.host.script_root(argv, Output::ok(""));
    }

    fn with_cx<T>(&mut self, call: impl FnOnce(&mut Cx) -> T) -> T {
        let places = SystemPlaces::host();
        self.host.set_non_interactive(self.mode == Mode::Yes);
        let path = CheckedPath::new("--answers", "/etc/tapectl/answers.toml").unwrap();
        let file = self
            .file
            .as_deref()
            .map(|text| Answers::from_text(text, Path::new("/etc/tapectl/answers.toml")).unwrap());
        let defaults = {
            use super::super::super::host::Host;
            self.host.read(&places.defaults_file())
        };
        let answers = Resolved::resolve(
            &self.flags,
            file.as_ref().map(|answers| (&path, answers)),
            &OnHost::read(&self.state, defaults.as_deref()),
            &places,
            &self.facts.user,
        )
        .unwrap();
        let mut input = self.input.as_bytes();
        let mut cx = Cx {
            mode: self.mode,
            answers,
            host: &mut self.host,
            ask: Ask {
                mode: self.mode,
                input: &mut input,
            },
            places,
            facts: &self.facts,
            state: self.state.clone(),
            service_side: self.side,
            transcript: self.transcript.clone(),
            version: "2.6.0".into(),
        };
        call(&mut cx)
    }

    pub fn state_of(&mut self, step: &dyn Step) -> Result<StepState, StepError> {
        self.with_cx(|cx| step.state(cx))
    }

    /// The step's lines; it must have something to do.
    pub fn todo(&mut self, step: &dyn Step) -> Vec<String> {
        match self.state_of(step).unwrap() {
            StepState::Todo(lines) => lines,
            StepState::Done(note) => panic!("already done: {note}"),
        }
    }

    /// The note of a step that is done.
    pub fn done(&mut self, step: &dyn Step) -> String {
        match self.state_of(step).unwrap() {
            StepState::Done(note) => note,
            StepState::Todo(lines) => panic!("not done: {lines:?}"),
        }
    }

    pub fn run(&mut self, step: &dyn Step) -> Result<(), StepError> {
        self.with_cx(|cx| step.run(cx))
    }

    /// Every call through sudo so far, in order: tapectl's arguments as they
    /// are; root's as `root ...`, `look ...` and `install DEST`.
    pub fn commands(&self) -> Vec<String> {
        self.host
            .calls()
            .iter()
            // The calling account's own looks change nothing and ask nothing.
            .filter(|call| !matches!(call, Call::Look { .. }))
            .map(|call| match call {
                Call::Service { args } | Call::ServiceTerminal { args } => display_line(args),
                Call::Root { argv, .. } => format!("root {}", display_line(argv)),
                Call::RootLook { argv, .. } => format!("look {}", display_line(argv)),
                Call::RootInstall { dest, .. } => format!("install {}", dest.display()),
                other => panic!("no step here makes this call: {other:?}"),
            })
            .collect()
    }

    /// The calls that change something: neither a look nor a probe.
    pub fn changes(&self) -> Vec<String> {
        self.commands()
            .into_iter()
            .filter(|line| !line.starts_with("look ") && !line.starts_with("setup-service probe"))
            .collect()
    }

    /// A step's lines, with what every service line begins with cut off.
    pub fn short(&self, lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.strip_prefix(SERVICE_PREFIX).unwrap_or(line).into())
            .collect()
    }

    /// The run's record.
    pub fn said(&self) -> String {
        self.transcript.text()
    }

    /// Hold every command the steps ran to the program's own command line,
    /// so that no argument list here is one tapectl would not take. (The
    /// hidden `setup-service` is not a public command.)
    pub fn every_command_parses(&self) {
        use clap::Parser;
        for call in self.host.calls() {
            let (Call::Service { args } | Call::ServiceTerminal { args }) = call else {
                continue;
            };
            let line = std::iter::once("tapectl".to_string()).chain(args.iter().cloned());
            if let Err(e) = crate::cli::Cli::try_parse_from(line) {
                panic!("`{}`: {e}", display_line(args));
            }
        }
    }
}

/// The folder the fakes give a drop-in.
pub(in super::super) fn root_dir() -> FileStat {
    FileStat::dir(0, 0, 0o755)
}
