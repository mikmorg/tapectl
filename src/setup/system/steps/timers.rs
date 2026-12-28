//! Step 10 of 13, `timers`: timers.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: enables and starts the three timers; says what each does and when
//! >
//! > Done when: enabled
//! >
//! > Was: 14
//!
//! Three rules decide what is asked:
//!
//! - **None is enabled**: a host setup has not finished (the package enables
//!   none, and a removed package leaves none). All three are enabled and
//!   started after one yes.
//! - **At least one is enabled**: the step was done once, so one that is
//!   disabled is somebody's choice. It is named, with the command that turns
//!   it on, and left. A masked one is left in every case.
//! - **An enabled one that does not run** is started after a yes: a stopped
//!   `enable --now`, or a rehearsal that was killed.
//!
//! While `/etc/tapectl/upgrade-pending` is there nothing is enabled or
//! started ([`TimersRefusal::UpgradePending`]).

use super::{Cx, Step, StepError, StepState};
use crate::setup::system::places::Unit;
use crate::setup::system::ServiceSide;

/// Why the step stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimersRefusal {
    /// An upgrade is not finished: no scheduled job may be the first to open
    /// the catalog with the new program.
    #[error(
        "an upgrade is not finished, and no timer is started before it is. Run `tapectl setup \
         --system` again: it finishes the upgrade first"
    )]
    UpgradePending,

    /// A timer's unit file is not on the host.
    #[error(
        "{timer} is not installed, though it is the package's. Install the tapectl package again"
    )]
    NotInstalled {
        /// The timer.
        timer: String,
    },

    /// systemd did not say whether a timer is enabled.
    #[error(
        "systemd did not say whether {timer} is enabled (it said \"{said}\"). See what \
         `systemctl status {timer}` says"
    )]
    CannotTell {
        /// The timer.
        timer: String,
        /// `systemctl is-enabled`'s word.
        said: String,
    },
}

/// What a timer is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::setup::system) enum TimerState {
    /// Enabled and running.
    On,
    /// Enabled, and not running.
    Stopped,
    /// Not enabled.
    Off,
    /// Masked: it cannot be started.
    Masked,
}

/// The three timers as they are now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::setup::system) struct Survey(pub Vec<(Unit, TimerState)>);

impl Survey {
    /// The timers in `state`, by unit name.
    pub(in crate::setup::system) fn all(&self, state: TimerState) -> Vec<String> {
        self.0
            .iter()
            .filter(|(_, s)| *s == state)
            .map(|(unit, _)| unit.timer())
            .collect()
    }

    /// Whether any is enabled, running or not.
    pub(in crate::setup::system) fn any_enabled(&self) -> bool {
        self.0
            .iter()
            .any(|(_, s)| matches!(s, TimerState::On | TimerState::Stopped))
    }
}

/// Look at the three timers. `None`: systemd does not run here. Nothing is
/// changed.
pub(in crate::setup::system) fn survey(cx: &mut Cx) -> Result<Option<Survey>, StepError> {
    let runs = cx.places.root().join("run/systemd/system");
    if cx.host.stat(&runs)?.is_none() {
        return Ok(None);
    }
    let mut each = Vec::new();
    for unit in Unit::ALL {
        let timer = unit.timer();
        // The words, not the status: every state but "enabled" exits 1.
        let said = cx.host.look(&["systemctl", "is-enabled", &timer])?.stdout;
        let state = match said.trim() {
            "enabled" | "enabled-runtime" => {
                let active = cx.host.look(&["systemctl", "is-active", &timer])?.stdout;
                match active.trim() {
                    "active" | "activating" | "reloading" => TimerState::On,
                    _ => TimerState::Stopped,
                }
            }
            "disabled" => TimerState::Off,
            "masked" | "masked-runtime" => TimerState::Masked,
            _ if cx.host.stat(&cx.places.packaged_timer(unit))?.is_none() => {
                return Err(StepError::refused(TimersRefusal::NotInstalled { timer }))
            }
            other => {
                return Err(StepError::refused(TimersRefusal::CannotTell {
                    timer,
                    said: other.to_string(),
                }))
            }
        };
        each.push((unit, state));
    }
    Ok(Some(Survey(each)))
}

/// When `unit`'s packaged timer starts it, in words
/// (`the_times_said_are_the_packaged_timers` holds them to the files).
const fn when(unit: Unit) -> &'static str {
    match unit {
        Unit::Audit => "every Monday at 09:00",
        Unit::Backup => "every day at 03:00",
        Unit::DrivePoll => "every day at 06:30",
    }
}

fn what(unit: Unit, cx: &Cx) -> String {
    match unit {
        Unit::Audit => "compares the catalog with your policy; it reads no tape".to_string(),
        Unit::Backup => format!("copies the catalog to {}", cx.answers.backup_dir.value),
        Unit::DrivePoll => "reads the drive's health; it never moves a tape".to_string(),
    }
}

/// What the step has to do, from what the timers are.
enum Plan {
    /// Nothing; why, in a few words.
    Nothing(String),
    /// None is enabled: enable and start these.
    Enable(Vec<String>),
    /// Start these, which are enabled.
    Start(Vec<String>),
}

fn plan(survey: &Survey) -> Plan {
    let off = survey.all(TimerState::Off);
    let stopped = survey.all(TimerState::Stopped);
    if !survey.any_enabled() && !off.is_empty() {
        Plan::Enable(off)
    } else if !stopped.is_empty() {
        Plan::Start(stopped)
    } else {
        Plan::Nothing(match survey.all(TimerState::On).len() {
            0 => format!("no timer runs.{}", left_alone(survey)),
            on => format!(
                "{on} of {} timers run.{}",
                survey.0.len(),
                left_alone(survey)
            ),
        })
    }
}

/// The timers someone turned off, and how each is turned on; empty when there
/// is none.
fn left_alone(survey: &Survey) -> String {
    let mut text = String::new();
    let off = survey.all(TimerState::Off);
    if survey.any_enabled() && !off.is_empty() {
        text.push_str(&format!(
            " {} was turned off on this host and is left so (`{}` turns it on)",
            off.join(" and "),
            by_hand(&off)
        ));
    }
    let masked = survey.all(TimerState::Masked);
    if !masked.is_empty() {
        text.push_str(&format!(
            " {} is masked on this host and is left so (`sudo systemctl unmask {}` undoes that)",
            masked.join(" and "),
            masked.join(" ")
        ));
    }
    text
}

fn argv<'a>(verb: &[&'a str], timers: &'a [String]) -> Vec<&'a str> {
    let mut argv = vec!["systemctl"];
    argv.extend(verb);
    argv.extend(timers.iter().map(String::as_str));
    argv
}

/// The line that enables `timers`, for a person to run later.
pub(in crate::setup::system) fn by_hand(timers: &[String]) -> String {
    format!("sudo {}", argv(&["enable", "--now"], timers).join(" "))
}

fn all_timers() -> Vec<String> {
    Unit::ALL.map(Unit::timer).to_vec()
}

const NO_SYSTEMD: &str = "systemd does not run on this system, so nothing is scheduled. The \
                          package's units are there for a boot with systemd: run this again then";

fn not_asked_for() -> String {
    format!(
        "--no-timers: the timers are left as they are. `{}` enables them",
        by_hand(&all_timers())
    )
}

/// Step 10, `timers`.
pub struct Timers;

impl Step for Timers {
    fn name(&self) -> &'static str {
        "timers"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.answers.no_timers {
            return Ok(StepState::Todo(vec![not_asked_for()]));
        }
        if cx.service_side != ServiceSide::Ready {
            return Ok(StepState::Todo(vec![format!(
                "enable and start {}, those that are not already: which are is not known until \
                 step 1 has run",
                all_timers().join(", ")
            )]));
        }
        if cx.state.upgrade_pending.is_some() {
            return Ok(StepState::Todo(vec![
                "start no timer: an upgrade is not finished".to_string(),
            ]));
        }
        let Some(survey) = survey(cx)? else {
            return Ok(StepState::Todo(vec![NO_SYSTEMD.to_string()]));
        };
        let lines = |verb: &[&str], timers: &[String]| {
            let mut lines = vec![cx.host.root_line(&argv(verb, timers))];
            lines.extend(Some(left_alone(&survey)).filter(|text| !text.is_empty()));
            StepState::Todo(lines)
        };
        Ok(match plan(&survey) {
            Plan::Nothing(note) => StepState::Done(note),
            Plan::Enable(timers) => lines(&["enable", "--now"], &timers),
            Plan::Start(timers) => lines(&["start"], &timers),
        })
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        if cx.answers.no_timers {
            cx.say(&format!("  {}", not_asked_for()));
            return Ok(());
        }
        if cx.state.upgrade_pending.is_some() {
            return Err(StepError::refused(TimersRefusal::UpgradePending));
        }
        let Some(survey) = survey(cx)? else {
            cx.say(&format!("  {NO_SYSTEMD}"));
            return Ok(());
        };
        let (timers, verb, question, undone): (_, &[&str], _, _) = match plan(&survey) {
            Plan::Nothing(_) => return Ok(()),
            Plan::Enable(timers) => (
                timers,
                &["enable", "--now"],
                "Enable and start them, as root?",
                "nothing audits the archive, copies its catalog or reads the drive's health",
            ),
            Plan::Start(timers) => (
                timers,
                &["start"],
                "Start what is enabled and does not run, as root?",
                "what they do is not done",
            ),
        };
        for unit in Unit::ALL {
            if timers.contains(&unit.timer()) {
                let line = format!("  {}, {}: {}", unit.timer(), when(unit), what(unit, cx));
                cx.say(&line);
            }
        }
        let left = left_alone(&survey);
        if !left.is_empty() {
            cx.say(&format!(" {left}"));
        }
        let argv = argv(verb, &timers);
        let line = cx.host.root_line(&argv);
        if !cx.consent(&[line], question)? {
            cx.say(&format!(
                "  not done: until they run, {undone}. `{}` does it",
                by_hand(&timers)
            ));
            return Ok(());
        }
        cx.root_ok(&argv, "the scheduled jobs")?;
        cx.say("  running. `systemctl list-timers 'tapectl-*'` shows when each is next");
        Ok(())
    }
}

/// What the three timers answer, for the tests of this step, of the closing
/// one and of an upgrade's finish.
#[cfg(test)]
pub(in crate::setup::system) fn script_timers(
    host: &mut crate::setup::system::host::FakeHost,
    states: [TimerState; 3],
) {
    use crate::setup::system::host::Output;
    for (unit, state) in Unit::ALL.into_iter().zip(states) {
        let timer = unit.timer();
        let (enabled, active) = match state {
            TimerState::On => ("enabled", "active"),
            TimerState::Stopped => ("enabled", "inactive"),
            TimerState::Off => ("disabled", "inactive"),
            TimerState::Masked => ("masked", "inactive"),
        };
        let answer = |word: &str, good: bool| Output::exited(i32::from(!good), format!("{word}\n"));
        host.script_look(
            &["systemctl", "is-enabled", &timer],
            answer(enabled, enabled == "enabled"),
        );
        host.script_look(
            &["systemctl", "is-active", &timer],
            answer(active, active == "active"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::check::bench::Bench;
    use super::TimerState::{Masked, Off, On, Stopped};
    use super::*;
    use crate::setup::system::host::Output;

    const AUDIT: &str = "tapectl-audit.timer";
    const BACKUP: &str = "tapectl-backup.timer";
    const POLL: &str = "tapectl-drive-poll.timer";
    const ENABLE: [&str; 6] = ["systemctl", "enable", "--now", AUDIT, BACKUP, POLL];
    const ENABLE_LINE: &str = "sudo systemctl enable --now tapectl-audit.timer \
                               tapectl-backup.timer tapectl-drive-poll.timer";

    fn bench(states: [TimerState; 3]) -> Bench {
        let mut bench = Bench::new();
        script_timers(&mut bench.host, states);
        bench
    }

    fn todo(bench: &mut Bench) -> Vec<String> {
        match bench.state_of(&Timers) {
            StepState::Todo(lines) => lines,
            done => panic!("{done:?}"),
        }
    }

    fn done(bench: &mut Bench) -> String {
        match bench.state_of(&Timers) {
            StepState::Done(note) => note,
            todo => panic!("{todo:?}"),
        }
    }

    #[test]
    fn a_fresh_host_gets_all_three_after_one_yes() {
        for (mut bench, line) in [
            (bench([Off; 3]).typing("\n"), ENABLE_LINE.to_string()),
            (
                bench([Off; 3]).yes(),
                ENABLE_LINE.replace("sudo", "sudo -n"),
            ),
        ] {
            assert_eq!(todo(&mut bench), [line.as_str()]);
            assert!(bench.lines().is_empty(), "the state changes nothing");
            bench.host.script_root(&ENABLE, Output::ok(""));
            bench.run(&Timers).unwrap();
            assert_eq!(bench.lines(), [line.as_str()]);
            let said = bench.said();
            assert!(said.contains(&format!("    {line}\n")), "{said}");
            for part in [
                "tapectl-audit.timer, every Monday at 09:00: ",
                "tapectl-backup.timer, every day at 03:00: copies the catalog to \
                 /var/backups/tapectl\n",
                "tapectl-drive-poll.timer, every day at 06:30: ",
            ] {
                assert!(said.contains(part), "{part} in {said}");
            }
        }
    }

    #[test]
    fn a_no_goes_on_and_says_what_is_left_undone() {
        let mut bench = bench([Off; 3]).typing("n\n");
        bench.run(&Timers).unwrap();
        assert!(bench.lines().is_empty());
        let said = bench.said();
        assert!(said.contains("not done: until they run"), "{said}");
        assert!(said.contains(&format!("`{ENABLE_LINE}`")), "{said}");
    }

    #[test]
    fn a_finished_host_is_done_and_a_disabled_timer_stays_off() {
        assert_eq!(done(&mut bench([On; 3])), "3 of 3 timers run.");
        for mut bench in [bench([Off, On, On]), bench([Off, On, On]).yes()] {
            let note = done(&mut bench);
            assert!(
                note.contains("tapectl-audit.timer was turned off"),
                "{note}"
            );
            assert!(
                note.contains("`sudo systemctl enable --now tapectl-audit.timer`"),
                "{note}"
            );
            assert!(bench.lines().is_empty());
        }
        let note = done(&mut bench([On, Masked, On]));
        assert!(note.contains("tapectl-backup.timer is masked"), "{note}");
        assert!(done(&mut bench([Masked; 3])).starts_with("no timer runs."));
    }

    #[test]
    fn an_enabled_timer_that_does_not_run_is_started_and_a_disabled_one_is_not() {
        let mut bench = bench([Off, On, Stopped]).typing("y\n");
        let lines = todo(&mut bench);
        assert_eq!(lines[0], "sudo systemctl start tapectl-drive-poll.timer");
        assert!(lines[1].contains("tapectl-audit.timer was turned off"));
        bench
            .host
            .script_root(&["systemctl", "start", POLL], Output::ok(""));
        bench.run(&Timers).unwrap();
        assert_eq!(
            bench.lines(),
            ["sudo systemctl start tapectl-drive-poll.timer"]
        );
    }

    #[test]
    fn a_masked_timer_is_never_among_those_enabled() {
        let mut bench = bench([Off, Masked, Off]).yes();
        let argv = ["systemctl", "enable", "--now", AUDIT, POLL];
        bench.host.script_root(&argv, Output::ok(""));
        bench.run(&Timers).unwrap();
        assert_eq!(bench.lines().len(), 1);
        assert!(bench.said().contains("tapectl-backup.timer is masked"));
    }

    #[test]
    fn no_timers_leaves_them_and_says_how() {
        let mut bench = Bench::new();
        bench.flags.no_timers = true;
        assert!(todo(&mut bench)[0].contains(ENABLE_LINE));
        bench.run(&Timers).unwrap();
        assert!(bench.host.calls().is_empty());
        assert!(bench.said().contains(ENABLE_LINE));
    }

    #[test]
    fn a_system_without_systemd_says_so_and_goes_on() {
        let mut bench = Bench::new();
        bench.host.remove("/run/systemd/system".as_ref());
        assert_eq!(todo(&mut bench), [NO_SYSTEMD]);
        bench.run(&Timers).unwrap();
        assert!(bench.host.calls().is_empty());
        assert!(bench.said().contains("systemd does not run"));
    }

    #[test]
    fn nothing_is_started_while_an_upgrade_is_not_finished() {
        let mut bench = bench([Off; 3]).yes();
        bench.state.upgrade_pending = Some(String::new());
        assert!(todo(&mut bench)[0].contains("an upgrade is not finished"));
        let err = bench.run(&Timers).unwrap_err();
        assert_eq!(err.refusal(), Some(&TimersRefusal::UpgradePending));
        assert!(bench.host.calls().is_empty());
    }

    #[test]
    fn a_failed_enable_stops_the_step() {
        let mut bench = bench([Off; 3]).yes();
        bench.host.script_root(&ENABLE, Output::exited(1, ""));
        assert!(matches!(
            bench.run(&Timers).unwrap_err(),
            StepError::CommandFailed { status: 1, .. }
        ));
    }

    #[test]
    fn a_missing_unit_and_a_word_no_one_knows_are_refused() {
        let mut bench = Bench::new();
        let ask = ["systemctl", "is-enabled", AUDIT];
        bench.host.script_look(&ask, Output::exited(1, "bad\n"));
        let refusal = |bench: &mut Bench| {
            let err = bench.with(|cx| Timers.state(cx)).unwrap_err();
            err.refusal::<TimersRefusal>().cloned().unwrap()
        };
        assert_eq!(
            refusal(&mut bench),
            TimersRefusal::CannotTell {
                timer: AUDIT.into(),
                said: "bad".into()
            }
        );
        bench
            .host
            .remove(format!("/usr/lib/systemd/system/{AUDIT}").as_ref());
        assert_eq!(
            refusal(&mut bench),
            TimersRefusal::NotInstalled {
                timer: AUDIT.into()
            }
        );
    }

    #[test]
    fn a_dry_run_before_step_1_says_what_is_not_known() {
        let mut bench = Bench::new().dry();
        bench.side = ServiceSide::NoProgram;
        assert!(todo(&mut bench)[0].contains("not known until step 1 has run"));
        assert!(bench.host.calls().is_empty());
    }

    /// The words said for each time are the packaged timers' own.
    #[test]
    fn the_times_said_are_the_packaged_timers() {
        for unit in Unit::ALL {
            let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("packaging/tree/usr/lib/systemd/system")
                .join(unit.timer());
            let text = std::fs::read_to_string(&file).unwrap();
            let at: Vec<&str> = text
                .lines()
                .filter_map(|line| line.strip_prefix("OnCalendar="))
                .collect();
            let expected = match when(unit) {
                "every Monday at 09:00" => "Mon *-*-* 09:00:00",
                "every day at 03:00" => "*-*-* 03:00:00",
                "every day at 06:30" => "*-*-* 06:30:00",
                other => panic!("{other}"),
            };
            assert_eq!(at, [expected], "{}", file.display());
        }
    }
}
