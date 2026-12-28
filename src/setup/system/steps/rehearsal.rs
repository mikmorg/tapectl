//! Step 12 of 13, `rehearsal`: rehearsal.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: offers `tapectl rehearse` (section 8); under `--yes` it is run only
//! > with `--rehearse-serial`; skipped it is named as owed by `status`
//! >
//! > Done when: a green record for this build
//! >
//! > Was: 12
//!
//! It erases a cartridge, so Enter is no. Which cartridge is `rehearse`'s own
//! question: it reads the chip, has the serial typed, and refuses a cartridge
//! the catalog knows. This step hands a serial on only when the command line
//! gave one (`--rehearse-serial`, which an answers file cannot carry). It is
//! run as the operator, whose sudo it needs, not as the service user.
//!
//! A no, or `--yes` without a serial, goes on: the rehearsal is owed, and
//! `status` says so. One that ran and did not pass stops the run.

use super::check::Operator;
use super::{Cx, Step, StepError, StepState};
use crate::setup::system::places::OPS_GROUP;
use crate::setup::system::values::CheckedPath;
use crate::setup::system::ServiceSide;
use crate::setup::Mode;

/// Why the step stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RehearsalRefusal {
    /// The rehearsal ran, or was refused, and did not pass.
    #[error(
        "the rehearsal did not pass (exit status {status}; why is above). Write no production \
         tape before that is understood. Then run this again: it offers the rehearsal again, and \
         answering no goes on without it"
    )]
    NotGreen {
        /// `tapectl rehearse`'s exit status.
        status: i32,
    },

    /// It said it passed and there is no record of this build on this host.
    #[error(
        "the rehearsal ended well and left no record for this build on this host, so it does not \
         count. Run it by hand and read what it says: `{line}`"
    )]
    NoRecord {
        /// The command line.
        line: String,
    },
}

/// The drive to rehearse on: the one the answers name, else the config's
/// first. `None`: no drive is configured.
pub(in crate::setup::system) fn drive(cx: &Cx) -> Result<Option<CheckedPath>, StepError> {
    if let Some(device) = &cx.answers.device {
        return Ok(Some(device.value.clone()));
    }
    let drives = cx.state.config.facts().map(|config| &config.drives);
    match drives.and_then(|drives| drives.first()) {
        Some(drive) => Ok(Some(CheckedPath::new(
            "the drive in config.toml",
            &drive.device,
        )?)),
        None => Ok(None),
    }
}

/// The command as an operator types it.
pub(in crate::setup::system) fn by_hand(device: &CheckedPath) -> String {
    format!("tapectl rehearse --device {device}")
}

/// `tapectl rehearse`'s arguments for this run.
fn arguments<'a>(cx: &'a Cx, device: &'a CheckedPath) -> Vec<&'a str> {
    let mut args = vec!["rehearse", "--device", device.as_str()];
    if let Some(serial) = &cx.answers.rehearse_serial {
        args.extend(["--serial", serial.as_str()]);
    }
    if cx.mode == Mode::Yes {
        args.push("--yes");
    }
    args
}

/// What it does and costs, before the question.
const WHAT: [&str; 3] = [
    "It ERASES one cartridge: a test cartridge in the drive, never a production tape. It asks for \
     its serial, and refuses one this archive knows",
    "It writes, verifies and restores a small archive on it with this program. That takes about \
     three minutes on an LTO-6",
    "Until it passes, `status` says that this build owes a rehearsal on this host",
];

const NO_DRIVE: &str = "no drive is configured, so there is nothing to rehearse on. The rehearsal \
                        is owed once there is one";

fn not_a_member(cx: &Cx, device: &CheckedPath) -> String {
    format!(
        "the rehearsal is owed. {} is not in {OPS_GROUP}, so {} runs it: `{}`",
        cx.facts.user,
        cx.answers.operator_login.value,
        by_hand(device)
    )
}

/// Step 12, `rehearsal`.
pub struct Rehearsal;

impl Step for Rehearsal {
    fn name(&self) -> &'static str {
        "rehearsal"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            return Ok(StepState::Todo(vec![
                "offer the rehearsal on a test cartridge: whether this build has passed one is \
                 not known until step 1 has run"
                    .to_string(),
            ]));
        }
        if let Some(record) = &cx.state.rehearsal {
            return Ok(StepState::Done(format!(
                "this build passed on this host at {}, on cartridge {}",
                record.at, record.serial
            )));
        }
        let Some(device) = drive(cx)? else {
            return Ok(StepState::Todo(vec![NO_DRIVE.to_string()]));
        };
        let operator = Operator::of(cx)?;
        if operator == Operator::NotAMember {
            return Ok(StepState::Todo(vec![not_a_member(cx, &device)]));
        }
        let line = cx
            .host
            .operator_line(&arguments(cx, &device), operator.new_login());
        let mut lines = vec![format!(
            "offer the rehearsal, and on a yes (under --yes, only with --rehearse-serial) run: \
             {line}"
        )];
        lines.extend(WHAT.map(String::from));
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let Some(device) = drive(cx)? else {
            cx.say(&format!("  {NO_DRIVE}"));
            return Ok(());
        };
        let operator = Operator::of(cx)?;
        if operator == Operator::NotAMember {
            cx.say(&format!("  {}", not_a_member(cx, &device)));
            return Ok(());
        }
        let owed = format!(
            "  not done: the rehearsal is owed before the first production tape. Load a test \
             cartridge and run `{}`",
            by_hand(&device)
        );
        for line in WHAT {
            cx.say(&format!("  {line}"));
        }
        // What `--yes` takes for granted never includes an erase.
        if cx.mode == Mode::Yes && cx.answers.rehearse_serial.is_none() {
            cx.say("  --yes erases no cartridge without --rehearse-serial SERIAL");
            cx.say(&owed);
            return Ok(());
        }
        if cx.mode == Mode::Ask {
            let question = match &cx.answers.rehearse_serial {
                Some(serial) => format!("Erase cartridge {serial} and rehearse on it now?"),
                None => "Is a test cartridge loaded, and may it be erased now?".to_string(),
            };
            if !cx.confirm(&question, false)? {
                cx.say(&owed);
                return Ok(());
            }
        }
        let args: Vec<String> = arguments(cx, &device)
            .into_iter()
            .map(String::from)
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let status = cx.host.operator_terminal(&args, operator.new_login())?;
        if status != 0 {
            return Err(StepError::refused(RehearsalRefusal::NotGreen { status }));
        }
        cx.read_state()?;
        match &cx.state.rehearsal {
            Some(record) => cx.say(&format!(
                "  passed on cartridge {}. Take it out before the first production tape: \
                 `tapectl-op drive eject`",
                record.serial
            )),
            None => {
                return Err(StepError::refused(RehearsalRefusal::NoRecord {
                    line: by_hand(&device),
                }))
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::check::bench::{set_up, Bench, DEVICE};
    use super::*;
    use crate::setup::system::host::Output;
    use crate::setup::system::state::{ArchiveState, ConfigState, RehearsalRecord};
    use crate::setup::system::STATE_ARGS;

    const PROGRAM: &str = "/usr/bin/tapectl --config /etc/tapectl/config.toml";
    const STATE_LINE: &str = "sudo -u tapectl -H /usr/bin/tapectl --config \
                              /etc/tapectl/config.toml setup-service state";

    fn rehearsed() -> ArchiveState {
        ArchiveState {
            rehearsal: Some(RehearsalRecord {
                at: "2026-12-28T01:02:03Z".into(),
                serial: "TEST01".into(),
                version: "tapectl 2.6.0".into(),
                host: "home2".into(),
            }),
            ..set_up()
        }
    }

    /// A bench whose archive has the record once the state is read again.
    fn bench() -> Bench {
        let mut bench = Bench::new();
        bench
            .host
            .script_service(&STATE_ARGS, Output::ok(rehearsed().to_json()));
        bench
    }

    #[test]
    fn a_yes_runs_it_as_the_operator_and_the_serial_is_its_own_question() {
        let mut bench = bench().typing("y\n");
        let line = format!("{PROGRAM} rehearse --device {DEVICE}");
        let StepState::Todo(lines) = bench.state_of(&Rehearsal) else {
            panic!("owed")
        };
        assert!(lines[0].ends_with(&line), "{lines:?}");
        assert!(bench.host.calls().is_empty(), "the state changes nothing");
        bench.run(&Rehearsal).unwrap();
        assert_eq!(bench.lines(), [line, STATE_LINE.to_string()]);
        let said = bench.said();
        for part in [
            "ERASES one cartridge",
            "never a production tape",
            "three minutes",
            "owes a rehearsal",
            "passed on cartridge TEST01",
        ] {
            assert!(said.contains(part), "{part} in {said}");
        }
    }

    #[test]
    fn enter_is_no_and_a_no_goes_on_and_says_what_is_owed() {
        for typed in ["\n", "n\n"] {
            let mut bench = bench().typing(typed);
            bench.run(&Rehearsal).unwrap();
            assert!(bench.host.calls().is_empty());
            let said = bench.said();
            assert!(
                said.contains(&format!("`tapectl rehearse --device {DEVICE}`")),
                "{said}"
            );
        }
    }

    #[test]
    fn yes_erases_nothing_without_the_serial_and_hands_a_given_one_on() {
        let mut b = bench().yes();
        b.run(&Rehearsal).unwrap();
        assert!(b.host.calls().is_empty());
        assert!(b.said().contains("without --rehearse-serial SERIAL"));

        let mut b = bench().yes();
        b.flags.rehearse_serial = Some("TEST01".into());
        b.run(&Rehearsal).unwrap();
        assert_eq!(
            b.lines()[0],
            format!("{PROGRAM} rehearse --device {DEVICE} --serial TEST01 --yes")
        );
        // Asked, the serial on the command line is in the question.
        let mut b = bench().typing("y\n");
        b.flags.rehearse_serial = Some("TEST01".into());
        b.run(&Rehearsal).unwrap();
        assert!(b.said().contains("Erase cartridge TEST01"));
        assert_eq!(
            b.lines()[0],
            format!("{PROGRAM} rehearse --device {DEVICE} --serial TEST01")
        );
    }

    #[test]
    fn a_login_step_1_just_added_has_its_groups_read_again() {
        let mut bench = bench().typing("y\n");
        bench.facts.groups = vec!["op".into()];
        bench.run(&Rehearsal).unwrap();
        assert!(bench.lines()[0].starts_with("sudo -u op -H /usr/bin/tapectl "));
    }

    #[test]
    fn it_is_done_once_this_build_has_its_record() {
        let mut bench = Bench::new();
        bench.state = rehearsed();
        let StepState::Done(note) = bench.state_of(&Rehearsal) else {
            panic!("done")
        };
        assert!(note.contains("TEST01"), "{note}");
        assert!(bench.host.calls().is_empty());
    }

    #[test]
    fn one_that_does_not_pass_or_leaves_no_record_stops() {
        let args = ["rehearse", "--device", DEVICE];
        let mut b = bench().typing("y\n");
        b.host.script_operator_terminal(&args, 2);
        let err = b.run(&Rehearsal).unwrap_err();
        assert_eq!(
            err.refusal(),
            Some(&RehearsalRefusal::NotGreen { status: 2 })
        );

        let mut b = Bench::new().typing("y\n");
        b.host
            .script_service(&STATE_ARGS, Output::ok(set_up().to_json()));
        let err = b.run(&Rehearsal).unwrap_err();
        assert!(matches!(
            err.refusal(),
            Some(RehearsalRefusal::NoRecord { .. })
        ));
    }

    #[test]
    fn a_host_with_no_drive_and_an_account_outside_the_group_are_told_it_is_owed() {
        let mut b = Bench::new().typing("y\n");
        let ConfigState::Loaded(config) = &mut b.state.config else {
            panic!("the bench has a config")
        };
        config.drives.clear();
        b.run(&Rehearsal).unwrap();
        assert!(b.said().contains("no drive is configured"));
        let mut b = Bench::new().typing("y\n");
        b.facts.user = "other".into();
        b.facts.groups = vec!["other".into()];
        b.flags.operator_login = Some("op".into());
        b.run(&Rehearsal).unwrap();
        assert!(b.said().contains("so op runs it"));
        assert!(b.host.calls().is_empty());
    }

    #[test]
    fn a_dry_run_before_step_1_says_what_is_not_known() {
        let mut bench = Bench::new().dry();
        bench.side = ServiceSide::NoAccount;
        bench.state = ArchiveState::default();
        let StepState::Todo(lines) = bench.state_of(&Rehearsal) else {
            panic!("not done")
        };
        assert!(lines[0].contains("not known until step 1 has run"));
        assert!(bench.host.calls().is_empty());
    }
}
