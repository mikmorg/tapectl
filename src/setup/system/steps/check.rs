//! Step 11 of 13, `check`: check.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `config check`, `db fsck`, `status` as a member of `tapectl-ops`
//! > would run it
//! >
//! > Done when: never
//! >
//! > Was: 7
//!
//! What each command found is shown whole. `config check` has no advisory
//! exit status (its advice never changes it), so anything but 0 stops the
//! step. `db fsck` documents 1 as "problems found" with the database whole:
//! that is shown, with what mends it, and the step goes on. `status` is run
//! by the operator and not by the service user: it is what shows that a
//! member of the group can read the config and the session logs.
//!
//! An upgrade's finish ([`super::super::upgrade`]) asks the first two as
//! well, through [`config_check`] and [`db_fsck`].

use super::{Cx, Step, StepError, StepState};
use crate::error::{EXIT_CATALOG_BUSY, EXIT_ERROR, EXIT_WARNING};
use crate::setup::system::places::OPS_GROUP;
use crate::setup::system::values::Login;
use crate::setup::system::ServiceSide;

/// Why the check stopped. What the command itself printed is above it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckRefusal {
    /// `config check` says the config is invalid.
    #[error(
        "config.toml is not valid (what is wrong with it is above). Put it right with \
         `tapectl-op config set KEY VALUE` or `tapectl-op config remove KEY`"
    )]
    ConfigInvalid,

    /// `db fsck` says the catalog's integrity is broken.
    #[error(
        "the catalog did not pass its check (what is wrong with it is above). Put a good copy in \
         its place: `tapectl-op db import BACKUP`"
    )]
    CatalogBroken,

    /// Another tapectl command held the catalog.
    #[error("another tapectl command holds the catalog, so `{line}` could not look at it. Wait for that command to end")]
    Busy {
        /// The command line.
        line: String,
    },

    /// A command stopped in a way it documents no finding for.
    #[error("`{line}` stopped with exit status {status}. Put right what it says above")]
    Failed {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
    },
}

/// Run tapectl as the service user, show what it printed, and give its exit
/// status. (Its stderr is the terminal's already.)
pub(in crate::setup::system) fn shown(cx: &mut Cx, args: &[&str]) -> Result<i32, StepError> {
    let out = cx.host.service(args)?;
    for line in out.stdout.lines() {
        cx.say(&format!("    {line}"));
    }
    Ok(out.status)
}

/// `config check`: valid, or a refusal ([`CheckRefusal`]).
pub(in crate::setup::system) fn config_check(cx: &mut Cx) -> Result<(), StepError> {
    let args = ["config", "check"];
    match shown(cx, &args)? {
        0 => Ok(()),
        EXIT_ERROR => Err(StepError::refused(CheckRefusal::ConfigInvalid)),
        status => Err(stopped(cx, &args, status)),
    }
}

/// `db fsck`: whole, with what it found shown, or a refusal
/// ([`CheckRefusal`]).
pub(in crate::setup::system) fn db_fsck(cx: &mut Cx) -> Result<(), StepError> {
    let args = ["db", "fsck"];
    match shown(cx, &args)? {
        0 => Ok(()),
        EXIT_WARNING => {
            cx.say(
                "  the catalog is whole, and `db fsck` found the problems above. `tapectl-op db \
                 fsck --repair` mends what can be mended, and asks first",
            );
            Ok(())
        }
        EXIT_ERROR => Err(StepError::refused(CheckRefusal::CatalogBroken)),
        status => Err(stopped(cx, &args, status)),
    }
}

fn stopped(cx: &Cx, args: &[&str], status: i32) -> StepError {
    let line = cx.host.service_line(args);
    StepError::refused(match status {
        EXIT_CATALOG_BUSY => CheckRefusal::Busy { line },
        status => CheckRefusal::Failed { line, status },
    })
}

/// How this process may act as a member of the operators' group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::setup::system) enum Operator {
    /// It is one.
    Now,
    /// Its account is one by now and this process is not: it was started
    /// before step 1 added the login. sudo reads the groups again.
    NewLogin(Login),
    /// Its account is not one (`--operator-login` named another).
    NotAMember,
}

impl Operator {
    /// What [`crate::setup::system::host::Host::operator_terminal`] is told.
    pub(in crate::setup::system) fn new_login(&self) -> Option<&Login> {
        match self {
            Operator::NewLogin(login) => Some(login),
            Operator::Now | Operator::NotAMember => None,
        }
    }

    /// Look at the calling account. Nothing is run.
    pub(in crate::setup::system) fn of(cx: &Cx) -> Result<Operator, StepError> {
        let facts = cx.facts;
        if facts.groups.iter().any(|group| group == OPS_GROUP) {
            return Ok(Operator::Now);
        }
        let member = cx.host.group(OPS_GROUP).is_some_and(|group| {
            group.members.contains(&facts.user)
                || cx
                    .host
                    .user(&facts.user)
                    .is_some_and(|account| account.gid == group.gid)
        });
        Ok(if member {
            Operator::NewLogin(Login::new("the calling account's login", &facts.user)?)
        } else {
            Operator::NotAMember
        })
    }
}

/// Step 11, `check`.
pub struct Check;

impl Step for Check {
    fn name(&self) -> &'static str {
        "check"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            return Ok(StepState::Todo(vec![
                "check the config, the catalog and `status`, once they are there: whether they \
                 are is not known until step 1 has run"
                    .to_string(),
            ]));
        }
        let mut lines: Vec<String> = [["config", "check"], ["db", "fsck"]]
            .iter()
            .map(|args| format!("run: {}", cx.host.service_line(args)))
            .collect();
        lines.push(match Operator::of(cx)? {
            Operator::NotAMember => not_shown(cx),
            operator => format!(
                "run: {}",
                cx.host.operator_line(&["status"], operator.new_login())
            ),
        });
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        config_check(cx)?;
        db_fsck(cx)?;
        let operator = Operator::of(cx)?;
        if operator == Operator::NotAMember {
            cx.say(&format!("  {}", not_shown(cx)));
            return Ok(());
        }
        cx.say(&format!(
            "  `status` as a member of {OPS_GROUP} sees it (`tapectl-op status` shows the whole):"
        ));
        let args = ["status"];
        match cx.host.operator_terminal(&args, operator.new_login())? {
            0 => Ok(()),
            status => {
                let line = cx.host.operator_line(&args, operator.new_login());
                Err(StepError::refused(match status {
                    EXIT_CATALOG_BUSY => CheckRefusal::Busy { line },
                    status => CheckRefusal::Failed { line, status },
                }))
            }
        }
    }
}

fn not_shown(cx: &Cx) -> String {
    format!(
        "`status` is not run as an operator sees it: {} is not in {OPS_GROUP} ({} is the \
         operator's login)",
        cx.facts.user, cx.answers.operator_login.value
    )
}

/// A host the package is on and an operator who has every group, for the
/// tests of steps 10 to 13 and of an upgrade's finish.
#[cfg(test)]
pub(in crate::setup::system) mod bench {
    use super::*;
    use crate::setup::system::answers::{OnHost, Resolved, SystemFlags};
    use crate::setup::system::host::{Account, Call, FakeHost, FileStat, GroupEntry, Host};
    use crate::setup::system::places::{SystemPlaces, Unit, SERVICE_USER};
    use crate::setup::system::state::{
        ArchiveState, CatalogFacts, CatalogState, ConfigFacts, ConfigState, DriveFacts,
        LocationFacts, PathsFacts,
    };
    use crate::setup::system::transcript::Transcript;
    use crate::setup::{Ask, Facts, Mode};

    pub const DEVICE: &str = "/dev/tape/by-id/scsi-HU1-nst";

    /// An archive every step before the timers has finished.
    pub fn set_up() -> ArchiveState {
        let place = |name: &str| LocationFacts {
            name: name.into(),
            kind: "shelf".into(),
        };
        ArchiveState {
            program_version: "2.6.0".into(),
            config: ConfigState::Loaded(Box::new(ConfigFacts {
                staging_dir: "/srv/staging".into(),
                drives: vec![DriveFacts {
                    name: "lto6".into(),
                    device: DEVICE.into(),
                    generation: "LTO-6".into(),
                    post_warning_bytes: None,
                }],
                ..ConfigFacts::default()
            })),
            paths: Some(PathsFacts {
                state: Some("/var/lib/tapectl".into()),
                logs: Some("/var/log/tapectl".into()),
            }),
            state_dir_exists: true,
            catalog: CatalogState::Current { schema: 40 },
            archive: Some(CatalogFacts {
                operator: Some("op".into()),
                escrow_key: true,
                locations: vec![place("home"), place("offsite")],
                tenants: vec!["op".into()],
                volumes: 0,
                heir_kit_made_at: None,
            }),
            ..ArchiveState::default()
        }
    }

    pub struct Bench {
        pub host: FakeHost,
        pub transcript: Transcript,
        pub facts: Facts,
        pub flags: SystemFlags,
        pub mode: Mode,
        /// What is typed at the questions.
        pub input: String,
        pub state: ArchiveState,
        pub side: ServiceSide,
    }

    impl Bench {
        pub fn new() -> Bench {
            let transcript = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(transcript.clone());
            for (name, uid) in [(SERVICE_USER, 990), ("op", 1000)] {
                host.with_user(Account {
                    name: name.into(),
                    uid,
                    gid: uid,
                    home: "/nonexistent".into(),
                    shell: "/bin/sh".into(),
                });
            }
            host.with_group(GroupEntry {
                name: OPS_GROUP.into(),
                gid: 989,
                members: vec!["op".into()],
            });
            host.with_stat("/usr/bin/tapectl", FileStat::file(0, 0, 0o755));
            host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            host.with_stat("/run/systemd/system", FileStat::dir(0, 0, 0o755));
            for unit in Unit::ALL {
                host.with_stat(
                    host.places().packaged_timer(unit),
                    FileStat::file(0, 0, 0o644),
                );
            }
            Bench {
                host,
                transcript,
                facts: Facts {
                    user: "op".into(),
                    euid: 1000,
                    user_home: "/home/op".into(),
                    groups: vec!["op".into(), OPS_GROUP.into()],
                    path_var: "".into(),
                    unit_dir: "/nonexistent".into(),
                    by_id_dir: "/nonexistent".into(),
                    tapectl_exe: "/usr/bin/tapectl".into(),
                    stdin_is_terminal: true,
                    linger: false,
                },
                flags: SystemFlags::default(),
                mode: Mode::Ask,
                input: String::new(),
                state: set_up(),
                side: ServiceSide::Ready,
            }
        }

        /// As under `--yes`.
        pub fn yes(mut self) -> Bench {
            self.mode = Mode::Yes;
            self.host.set_non_interactive(true);
            self
        }

        pub fn dry(mut self) -> Bench {
            self.mode = Mode::DryRun;
            self
        }

        pub fn typing(mut self, input: &str) -> Bench {
            self.input = input.into();
            self
        }

        pub fn with<T>(&mut self, act: impl FnOnce(&mut Cx) -> T) -> T {
            let places = SystemPlaces::host();
            let defaults = self.host.read(&places.defaults_file());
            let answers = Resolved::resolve(
                &self.flags,
                None,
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
            act(&mut cx)
        }

        pub fn state_of(&mut self, step: &dyn Step) -> StepState {
            self.with(|cx| step.state(cx)).unwrap()
        }

        pub fn run(&mut self, step: &dyn Step) -> Result<(), StepError> {
            self.with(|cx| step.run(cx))
        }

        /// The command lines, the looks left out.
        pub fn lines(&self) -> Vec<String> {
            self.host
                .calls()
                .iter()
                .zip(self.host.lines())
                .filter(|(call, _)| !matches!(call, Call::Look { .. } | Call::RootLook { .. }))
                .map(|(_, line)| line)
                .collect()
        }

        pub fn said(&self) -> String {
            self.transcript.text()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::bench::Bench;
    use super::*;
    use crate::setup::system::host::Output;

    const SERVICE: &str = "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml";

    fn bench(config: Output, fsck: Output) -> Bench {
        let mut bench = Bench::new();
        bench.host.script_service(&["config", "check"], config);
        bench.host.script_service(&["db", "fsck"], fsck);
        bench
    }

    #[test]
    fn it_runs_the_two_checks_as_the_service_user_and_status_as_the_operator() {
        let mut bench = bench(Output::ok("config: valid\n"), Output::ok("ok\n"));
        let lines = [
            format!("{SERVICE} config check"),
            format!("{SERVICE} db fsck"),
            "/usr/bin/tapectl --config /etc/tapectl/config.toml status".to_string(),
        ];
        // It is never done, and its state runs nothing.
        assert_eq!(
            bench.state_of(&Check),
            StepState::Todo(lines.iter().map(|l| format!("run: {l}")).collect())
        );
        assert!(bench.host.calls().is_empty());
        bench.run(&Check).unwrap();
        assert_eq!(bench.lines(), lines);
        assert!(bench.said().contains("    config: valid\n"));
    }

    #[test]
    fn a_login_step_1_just_added_has_its_groups_read_again() {
        let mut bench = bench(Output::ok(""), Output::ok(""));
        bench.facts.groups = vec!["op".into()];
        bench.run(&Check).unwrap();
        assert_eq!(
            bench.lines()[2],
            "sudo -u op -H /usr/bin/tapectl --config /etc/tapectl/config.toml status"
        );
    }

    #[test]
    fn an_account_outside_the_group_is_told_so_and_status_is_not_run() {
        let mut bench = bench(Output::ok(""), Output::ok(""));
        bench.facts.user = "other".into();
        bench.facts.groups = vec!["other".into()];
        bench.flags.operator_login = Some("op".into());
        bench.run(&Check).unwrap();
        assert_eq!(bench.lines().len(), 2);
        assert!(bench.said().contains("other is not in tapectl-ops"));
    }

    #[test]
    fn an_advisory_finding_is_shown_and_is_no_stop() {
        let mut bench = bench(Output::ok(""), Output::exited(1, "2 orphan rows\n"));
        bench.run(&Check).unwrap();
        assert_eq!(bench.lines().len(), 3);
        let said = bench.said();
        assert!(said.contains("    2 orphan rows\n"), "{said}");
        assert!(said.contains("db fsck --repair"), "{said}");
    }

    #[test]
    fn a_failure_stops_with_what_was_printed_shown() {
        let refusal = |bench: &mut Bench| {
            let err = bench.run(&Check).unwrap_err();
            err.refusal::<CheckRefusal>().cloned().expect("typed")
        };
        let mut b = bench(Output::exited(2, "config: INVALID\n"), Output::ok(""));
        assert_eq!(refusal(&mut b), CheckRefusal::ConfigInvalid);
        assert!(b.said().contains("    config: INVALID\n"));
        assert_eq!(b.lines().len(), 1, "nothing after it ran");

        let mut b = bench(Output::ok(""), Output::exited(2, "malformed\n"));
        assert_eq!(refusal(&mut b), CheckRefusal::CatalogBroken);
        let mut b = bench(Output::ok(""), Output::exited(75, ""));
        assert_eq!(
            refusal(&mut b),
            CheckRefusal::Busy {
                line: format!("{SERVICE} db fsck")
            }
        );
        let mut b = bench(Output::exited(1, ""), Output::ok(""));
        assert_eq!(
            refusal(&mut b),
            CheckRefusal::Failed {
                line: format!("{SERVICE} config check"),
                status: 1
            }
        );
        let mut b = bench(Output::ok(""), Output::ok(""));
        b.host.script_operator_terminal(&["status"], 2);
        assert!(matches!(
            refusal(&mut b),
            CheckRefusal::Failed { status: 2, .. }
        ));
    }

    #[test]
    fn a_dry_run_before_step_1_says_what_is_not_known() {
        let mut bench = Bench::new().dry();
        bench.side = ServiceSide::NoAccount;
        let StepState::Todo(lines) = bench.state_of(&Check) else {
            panic!("never done")
        };
        assert!(lines[0].contains("not known until step 1 has run"));
        assert!(bench.host.calls().is_empty());
    }
}
