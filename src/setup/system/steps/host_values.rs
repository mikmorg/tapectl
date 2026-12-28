//! Step 6 of 13, `host-values`: host values.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `staging.jobs`, `defaults.verify_interval_days`,
//! > `host_check.contender_processes`, `tar.binary`, the priority values, the
//! > backup keep count (the ping URLs stay a person's own drop-ins, item 250)
//! >
//! > Done when: set as asked
//! >
//! > Was: 7
//!
//! Three places hold them, each written its own way:
//!
//! - `config.toml`: `config set`, as the service user, for a value a flag or
//!   the answers file gave and the config does not have. The drive's
//!   `post_warning_bytes` is one, by the drive's own key. It is set when the
//!   drive has none and never replaced (the guarantees ledger's G28; ADR-0012
//!   item 200).
//! - `/etc/default/tapectl`: the priority pair, `TAPECTL_BACKUP_KEEP` and
//!   `TAPECTL_REHEARSE_WORK` (plan section 15), as root.
//! - the drive poll's drop-in, whose priority systemd cannot read from that
//!   file: written again when its priority is not the host's.
//!
//! A value the host already has is named with the new one and asked about
//! before it is replaced; under `--yes` only the command line may replace one
//! (the ledger's G3, #502).

use super::super::answers::{defaults_value, Answer, Source};
use super::super::host_files::{defaults_with, unit_dropin, PollPriority};
use super::super::places::Unit;
use super::super::state::{ConfigFacts, DriveFacts};
use super::super::values::{CheckedPath, Size, TapePriority};
use super::super::ServiceSide;
use super::{Cx, Step, StepError, StepState};
use crate::config::{DefaultsConfig, HostCheckConfig, StagingConfig, TarConfig};
use crate::setup::Mode;

#[cfg(test)]
pub(super) mod testing;

const NICE: &str = "TAPECTL_TAPE_NICE";
const IONICE: &str = "TAPECTL_TAPE_IONICE";
const BACKUP_KEEP: &str = "TAPECTL_BACKUP_KEEP";
const REHEARSE_WORK: &str = "TAPECTL_REHEARSE_WORK";

/// Step 6, `host-values`.
pub struct HostValues;

/// Why step 6 stopped.
#[derive(Debug, thiserror::Error)]
pub enum HostValuesRefusal {
    /// There is no `config.toml` to set a value in.
    #[error(
        "there is no config.toml to put these values in: run `tapectl setup --system` again, \
         without --through; the places step makes it"
    )]
    NoConfig,

    /// `--yes`, and a value the host has would be replaced by one the
    /// command line did not give (#502).
    #[error(
        "--yes does not replace a value this host has unless the command line gives the new \
         one: {}. {} to replace it, or correct the answers file to what the host has, or run \
         without --yes to be asked",
        changes.join("; "),
        replace_by(flags, commands)
    )]
    ReplacesUnasked {
        /// Each value: its name, what it is, what it would be.
        changes: Vec<String>,
        /// The flags that would say so.
        flags: Vec<String>,
        /// The commands for a value no flag can give.
        commands: Vec<String>,
    },

    /// The drive has another `post_warning_bytes`.
    #[error(
        "the drive {drive} has post_warning_bytes = {has}, and {asked} was asked for: setup \
         never replaces a measured value. To keep it, give {has} in place of {asked}; to \
         replace it, run `tapectl-op config set 'backends.lto[{drive}].post_warning_bytes' \
         {asked}` and then this again"
    )]
    DriveHasAnother {
        /// The drive's name.
        drive: String,
        /// What it has.
        has: String,
        /// What was asked for.
        asked: String,
    },

    /// `post_warning_bytes` was given, and which drive it is for is not told
    /// by the drives there are and `--device`.
    #[error(
        "--post-warning-bytes is one drive's own measure, and this host has {}: say which with \
         --device PATH, one of {}",
        crate::render::plural(devices.len() as i64, "drive", "drives"),
        devices.join(", ")
    )]
    WhichDrive {
        /// The drives' nodes, as configured.
        devices: Vec<String>,
    },
}

/// "Pass FLAGS", "Run COMMANDS", or both.
fn replace_by(flags: &[String], commands: &[String]) -> String {
    let mut ways = Vec::new();
    if !flags.is_empty() {
        ways.push(format!("pass {}", flags.join(" ")));
    }
    if !commands.is_empty() {
        let commands: Vec<String> = commands.iter().map(|c| format!("`{c}`")).collect();
        ways.push(format!("run {}", commands.join(" and ")));
    }
    let mut text = ways.join(" and ");
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}

/// What on the command line gives a value.
#[derive(Debug, Clone)]
enum Way {
    /// A flag of this command.
    Flag(String),
    /// Another command: no flag of this one can say it.
    Command(String),
}

/// One value to be written, and what it takes the place of.
#[derive(Debug)]
struct Change {
    /// Its key: config.toml's, or the defaults file's.
    key: String,
    /// What the host has.
    old: String,
    /// What it would have.
    new: String,
    /// Where the new one came from.
    source: Source,
    /// What gives it on the command line.
    way: Way,
    /// Whether someone's value is replaced, as against a default or nothing.
    replaces: bool,
}

impl Change {
    fn describe(&self) -> String {
        if self.replaces {
            let old = if self.old.is_empty() {
                "(empty)"
            } else {
                &self.old
            };
            format!("{}: {old} becomes {}", self.key, self.new)
        } else {
            format!("{} = {}", self.key, self.new)
        }
    }
}

/// Everything the step would do.
#[derive(Debug, Default)]
struct Plan {
    /// For `config set`.
    config: Vec<Change>,
    /// For the defaults file.
    defaults: Vec<Change>,
    /// The defaults file's new text, when it changes.
    defaults_text: Option<String>,
    /// The drive poll's drop-in's new text, when it changes.
    dropin_text: Option<String>,
    /// Whether the drop-in's folder is missing.
    dropin_dir_missing: bool,
    /// Whether systemd has to read the drop-in again: it changes, or a run
    /// stopped after it was put in place.
    reload: bool,
    /// What the person is told, once.
    notes: Vec<String>,
}

impl Plan {
    fn is_done(&self) -> bool {
        self.config.is_empty() && self.defaults_text.is_none() && !self.reload
    }

    fn changes(&self) -> impl Iterator<Item = &Change> {
        self.config.iter().chain(&self.defaults)
    }

    /// Root's lines, in the order they are run.
    fn root_lines(&self, cx: &Cx) -> Vec<String> {
        let mut lines = Vec::new();
        if self.defaults_text.is_some() {
            lines.push(
                cx.host
                    .install_line(&cx.places.defaults_file(), 0o644, "root", "root"),
            );
        }
        if self.dropin_text.is_some() {
            if self.dropin_dir_missing {
                let dir = cx.places.unit_dropin_dir(Unit::DrivePoll);
                lines.push(cx.host.root_line(&make_dir(&dir.to_string_lossy())));
            }
            let file = cx.places.unit_dropin(Unit::DrivePoll);
            lines.push(cx.host.install_line(&file, 0o644, "root", "root"));
        }
        if self.reload {
            lines.push(cx.host.root_line(&DAEMON_RELOAD));
        }
        lines
    }
}

const DAEMON_RELOAD: [&str; 2] = ["systemctl", "daemon-reload"];

/// Whether systemd runs the drive poll by an older drop-in than the one on
/// disk. A systemd that cannot be asked is not one to reload.
fn reload_is_owed(cx: &mut Cx) -> bool {
    let unit = Unit::DrivePoll.service();
    let argv = ["systemctl", "show", "-p", "NeedDaemonReload", &unit];
    let answer = cx.host.look(&argv);
    answer.is_ok_and(|out| out.success() && out.stdout.trim() == "NeedDaemonReload=yes")
}

fn make_dir(dir: &str) -> [&str; 9] {
    [
        "install", "-d", "-m", "0755", "-o", "root", "-g", "root", dir,
    ]
}

/// A list as TOML writes it: what `config set` reads as one value.
fn toml_list(names: &[String]) -> String {
    toml::Value::from(names.to_vec()).to_string()
}

/// What a config that sets none of these keys has.
fn program_defaults() -> ConfigFacts {
    ConfigFacts {
        staging_jobs: StagingConfig::default().jobs,
        verify_interval_days: DefaultsConfig::default().verify_interval_days,
        contender_processes: HostCheckConfig::default().contender_processes,
        tar_binary: TarConfig::default().binary,
        ..ConfigFacts::default()
    }
}

/// The config's keys that were asked for and are not as asked.
fn config_changes(cx: &Cx, has: &ConfigFacts) -> Vec<Change> {
    let program = program_defaults();
    let answers = &cx.answers;
    let mut changes = Vec::new();
    let mut want = |key: &str, way: Way, old: String, new: String, default: String, source| {
        if old != new {
            changes.push(Change {
                key: key.to_string(),
                // A key at the program's default is one no one has set, as
                // far as can be told: nobody's value is lost with it.
                replaces: old != default,
                old,
                new,
                source,
                way,
            });
        }
    };
    if let Some(Answer { value, source }) = &answers.staging_jobs {
        want(
            "staging.jobs",
            Way::Flag(format!("--staging-jobs {}", value.get())),
            has.staging_jobs.to_string(),
            value.get().to_string(),
            program.staging_jobs.to_string(),
            *source,
        );
    }
    if let Some(Answer { value, source }) = &answers.verify_interval_days {
        want(
            "defaults.verify_interval_days",
            Way::Flag(format!("--verify-interval-days {}", value.get())),
            has.verify_interval_days.to_string(),
            value.get().to_string(),
            program.verify_interval_days.to_string(),
            *source,
        );
    }
    if let Some(Answer { value, source }) = &answers.contender_processes {
        let names: Vec<String> = value.iter().map(|w| w.as_str().to_string()).collect();
        want(
            "host_check.contender_processes",
            // A flag given no times is one that was not given.
            if names.is_empty() {
                Way::Command("tapectl-op config set host_check.contender_processes '[]'".into())
            } else {
                let flags = names
                    .iter()
                    .map(|name| format!("--contender-process {}", crate::unit::shell_word(name)));
                Way::Flag(flags.collect::<Vec<_>>().join(" "))
            },
            toml_list(&has.contender_processes),
            toml_list(&names),
            toml_list(&program.contender_processes),
            *source,
        );
    }
    if let Some(Answer { value, source }) = &answers.tar {
        want(
            "tar.binary",
            Way::Flag(format!("--tar {value}")),
            has.tar_binary.clone(),
            value.to_string(),
            program.tar_binary,
            *source,
        );
    }
    changes
}

/// The drive a `post_warning_bytes` is for: the one `--device` names, or
/// without it the only one. Never another than the one named: the value is
/// that drive's own measure. In a dry run step 4 has not added it yet.
fn the_drive<'a>(
    cx: &Cx,
    drives: &'a [DriveFacts],
) -> Result<Option<&'a DriveFacts>, HostValuesRefusal> {
    if let Some(device) = &cx.answers.device {
        let named = drives.iter().find(|d| d.device == device.value.as_str());
        if named.is_some() || drives.is_empty() || cx.mode == Mode::DryRun {
            return Ok(named);
        }
        return Err(HostValuesRefusal::WhichDrive {
            devices: drives.iter().map(|d| d.device.clone()).collect(),
        });
    }
    match drives {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        several => Err(HostValuesRefusal::WhichDrive {
            devices: several.iter().map(|d| d.device.clone()).collect(),
        }),
    }
}

/// `post_warning_bytes` (G28): set when it was given and the drive has none,
/// never replaced, and what a drive without it loses said once.
fn drive_change(cx: &Cx, has: &ConfigFacts, plan: &mut Plan) -> Result<(), StepError> {
    let Some(asked) = &cx.answers.post_warning_bytes else {
        for drive in has.drives.iter().filter(|d| d.post_warning_bytes.is_none()) {
            plan.notes.push(format!(
                "the drive {} has no post_warning_bytes, so a write stops at its fill ceiling \
                 and does not use the room past the drive's early warning; once that is \
                 measured (docs/lto-profiling.md), give it with --post-warning-bytes",
                drive.name
            ));
        }
        return Ok(());
    };
    let Some(drive) = the_drive(cx, &has.drives).map_err(StepError::refused)? else {
        plan.notes.push(format!(
            "post_warning_bytes = {} waits for its drive, which is not configured yet",
            asked.value
        ));
        return Ok(());
    };
    match &drive.post_warning_bytes {
        None => plan.config.push(Change {
            key: format!("backends.lto[{}].post_warning_bytes", drive.name),
            old: String::new(),
            new: asked.value.to_string(),
            source: asked.source,
            way: Way::Flag(format!("--post-warning-bytes {}", asked.value)),
            replaces: false,
        }),
        Some(has) => {
            let same = Size::new("post_warning_bytes", has)
                .is_ok_and(|has| has.bytes() == asked.value.bytes());
            if !same {
                return Err(StepError::refused(HostValuesRefusal::DriveHasAnother {
                    drive: drive.name.clone(),
                    has: has.clone(),
                    asked: asked.value.to_string(),
                }));
            }
        }
    }
    Ok(())
}

/// The keys of the defaults file to be given a value: each with the value,
/// what gave it, and the flag that would. A value that is the host's own is
/// not one: it is there already, in the host's spelling.
fn defaults_wanted(cx: &Cx, current: Option<&str>) -> Vec<(&'static str, String, Source, String)> {
    let answers = &cx.answers;
    let has = |key: &str| current.and_then(|text| defaults_value(text, key));
    let mut wanted = Vec::new();

    let priority = &answers.tape_priority;
    let raise = &priority.value;
    let nice_flag = format!("--tape-nice='{}'", raise.nice_text());
    // The same priority in another spelling (`-c 2 -n 0`) is no change.
    let as_it_is = match (has(NICE), has(IONICE)) {
        (Some(nice), Some(ionice)) => {
            TapePriority::new(NICE, &nice, IONICE, &ionice).is_ok_and(|on_host| on_host == *raise)
        }
        _ => false,
    };
    if !as_it_is {
        if priority.nice_source != Source::Host {
            wanted.push((
                NICE,
                raise.nice_text(),
                priority.nice_source,
                nice_flag.clone(),
            ));
        }
        if raise.nice().is_none() {
            // Not raised: the ionice arguments are not read, so the host's
            // stay for when the raise is turned on again.
            if has(IONICE).is_none() {
                wanted.push((IONICE, String::new(), Source::Default, nice_flag));
            }
        } else if priority.ionice_source != Source::Host {
            wanted.push((
                IONICE,
                raise.ionice_text(),
                priority.ionice_source,
                format!("--tape-ionice='{}'", raise.ionice_text()),
            ));
        }
    }
    if answers.backup_keep.source != Source::Host {
        let keep = answers.backup_keep.value.get();
        wanted.push((
            BACKUP_KEEP,
            keep.to_string(),
            answers.backup_keep.source,
            format!("--backup-keep {keep}"),
        ));
    }
    if answers.rehearse_work.source != Source::Host {
        let work = &answers.rehearse_work.value;
        wanted.push((
            REHEARSE_WORK,
            work.to_string(),
            answers.rehearse_work.source,
            format!("--rehearse-work {work}"),
        ));
    }
    wanted
}

/// The lines of a drop-in that say the priority.
fn priority_lines(dropin: &str) -> Vec<&str> {
    dropin
        .lines()
        .filter(|line| line.starts_with("Nice=") || line.starts_with("IOScheduling"))
        .collect()
}

/// The drive poll's drop-in, when its priority is not the host's. Its folders
/// are the ones this host has (the config's and the defaults file's), not the
/// ones asked for: a folder is step 3's to move, and one it left is left.
fn dropin_change(cx: &mut Cx, defaults: &str, plan: &mut Plan) -> Result<(), StepError> {
    let raise = &cx.answers.tape_priority.value;
    let priority = PollPriority {
        nice: raise.nice(),
        ionice: raise.ionice().map(|io| (io.class(), io.level())),
    };
    let file = cx.places.unit_dropin(Unit::DrivePoll);
    let current = cx.host.read(&file);
    let wanted = unit_dropin(&[], Some(priority));
    if current
        .as_deref()
        .is_some_and(|text| priority_lines(text) == priority_lines(&wanted))
    {
        plan.reload = reload_is_owed(cx);
        return Ok(());
    }
    plan.reload = true;
    let answers = &cx.answers;
    let config = cx.state.config.facts();
    let paths = cx.state.paths.as_ref();
    let text = |path: &std::path::PathBuf| path.to_string_lossy().into_owned();
    let on_host = [
        (
            "[paths] state",
            paths.and_then(|p| p.state.as_ref()).map(text),
            &answers.state,
        ),
        (
            "[paths] logs",
            paths.and_then(|p| p.logs.as_ref()).map(text),
            &answers.logs,
        ),
        (
            "[staging] directory",
            paths.and(config).map(|c| c.staging_dir.clone()),
            &answers.staging,
        ),
        (
            "TAPECTL_BACKUP_DIR",
            defaults_value(defaults, "TAPECTL_BACKUP_DIR").filter(|dir| !dir.is_empty()),
            &answers.backup_dir,
        ),
    ];
    let mut folders = Vec::new();
    for (name, has, asked) in on_host {
        folders.push(match has {
            Some(has) => CheckedPath::new(name, &has)?,
            None => asked.value.clone(),
        });
    }
    let folders: Vec<&str> = folders.iter().map(CheckedPath::as_str).collect();
    plan.dropin_text = Some(unit_dropin(&folders, Some(priority)));
    plan.dropin_dir_missing = cx
        .host
        .stat(&cx.places.unit_dropin_dir(Unit::DrivePoll))?
        .is_none();
    Ok(())
}

/// What is not as asked, from the archive's state and the host. Nothing is
/// changed for it.
fn plan(cx: &mut Cx) -> Result<Plan, StepError> {
    let mut plan = Plan::default();
    let program = program_defaults();
    let has = cx.state.config.facts().unwrap_or(&program);
    plan.config = config_changes(cx, has);
    if cx.service_side == ServiceSide::Ready {
        drive_change(cx, has, &mut plan)?;
    }

    // Read again, not from the run's start: step 3 may have written it.
    let current = cx.host.read(&cx.places.defaults_file());
    let wanted = defaults_wanted(cx, current.as_deref());
    let set: Vec<(&str, &str)> = wanted.iter().map(|(k, v, ..)| (*k, v.as_str())).collect();
    let (text, changed) = defaults_with(current.as_deref(), &set);
    for change in &changed {
        let (_, _, source, flag) = wanted
            .iter()
            .find(|(key, ..)| *key == change.key)
            .expect("only the wanted keys are given a value");
        let old = change.old.clone().unwrap_or_default();
        plan.defaults.push(Change {
            key: change.key.clone(),
            // An empty nice value says something (never raise); an empty
            // line for any other key says nothing.
            replaces: change.replaces() && (!old.is_empty() || change.key == NICE),
            old,
            new: change.new.clone(),
            source: *source,
            way: Way::Flag(flag.clone()),
        });
    }
    if !changed.is_empty() {
        plan.defaults_text = Some(text.clone());
    }
    dropin_change(cx, &text, &mut plan)?;
    Ok(plan)
}

impl Step for HostValues {
    fn name(&self) -> &'static str {
        "host-values"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        let plan = plan(cx)?;
        let ready = cx.service_side == ServiceSide::Ready;
        if plan.is_done() && ready {
            let mut note = "the values are as asked".to_string();
            for more in &plan.notes {
                note.push_str(&format!("; note: {more}"));
            }
            return Ok(StepState::Done(note));
        }
        let mut lines = Vec::new();
        if !ready {
            lines.push(
                "set what config.toml does not have as asked; what it has is not known until \
                 step 1 has run"
                    .to_string(),
            );
        }
        lines.extend(plan.changes().map(|change| match change.replaces {
            true => format!("ask, then set {}", change.describe()),
            false => format!("set {}", change.describe()),
        }));
        lines.extend(plan.root_lines(cx));
        lines.extend(plan.notes.iter().map(|note| format!("say: {note}")));
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        if cx.state.config.facts().is_none() {
            return Err(StepError::refused(HostValuesRefusal::NoConfig));
        }
        let plan = plan(cx)?;
        if cx.mode == Mode::Yes {
            let unasked: Vec<&Change> = plan
                .changes()
                .filter(|change| change.replaces && change.source != Source::Flag)
                .collect();
            if !unasked.is_empty() {
                let (mut flags, mut commands) = (Vec::new(), Vec::new());
                for change in &unasked {
                    match &change.way {
                        Way::Flag(flag) => flags.push(flag.clone()),
                        Way::Command(command) => commands.push(command.clone()),
                    }
                }
                return Err(StepError::refused(HostValuesRefusal::ReplacesUnasked {
                    changes: unasked.iter().map(|change| change.describe()).collect(),
                    flags,
                    commands,
                }));
            }
        }
        for change in plan.changes() {
            cx.say(&format!("  {}", change.describe()));
        }
        let lines = plan.root_lines(cx);
        let replaces = plan.changes().any(|change| change.replaces);
        let agreed = match (lines.is_empty(), replaces) {
            (true, false) => true,
            (true, true) => cx.confirm("Change the values named above?", true)?,
            (false, true) => cx.consent(
                &lines,
                "Change the values named above, and write these host files?",
            )?,
            (false, false) => cx.consent(&lines, "Write these host files?")?,
        };
        if !agreed {
            cx.say(
                "  Nothing was changed: this host keeps the values it has, and tapectl's own \
                 where it has none. The next run of setup asks again.",
            );
            return Ok(());
        }

        for change in &plan.config {
            cx.service_ok(&["config", "set", &change.key, &change.new])?;
        }
        if let Some(text) = &plan.defaults_text {
            let file = cx.places.defaults_file();
            cx.host.root_install(text, &file, 0o644, "root", "root")?;
        }
        if let Some(text) = &plan.dropin_text {
            if plan.dropin_dir_missing {
                let dir = cx.places.unit_dropin_dir(Unit::DrivePoll);
                cx.root_ok(
                    &make_dir(&dir.to_string_lossy()),
                    "the drive poll's drop-in goes in it",
                )?;
            }
            let file = cx.places.unit_dropin(Unit::DrivePoll);
            cx.host.root_install(text, &file, 0o644, "root", "root")?;
        }
        if plan.reload {
            cx.root_ok(&DAEMON_RELOAD, "systemd reads the drop-in")?;
        }
        cx.say("  The values are set.");
        for note in &plan.notes {
            cx.say(&format!("  note: {note}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
