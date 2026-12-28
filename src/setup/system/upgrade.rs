//! The finish of an upgrade by package (`docs/design/v2.6-install-plan.md`
//! 7.1): what `setup --system` does, before any of its thirteen steps, on a
//! host with `/etc/tapectl/upgrade-pending`.
//!
//! **Side: the operator's process.**
//!
//! The package's `preinst` leaves the mark, one line: the version upgraded
//! from, the one upgraded to, the time. While it is there no scheduled job
//! runs. The finish has nine parts ([`PARTS`]), shown and numbered as steps
//! are; what each did is kept in `<state>/upgrade-<version>` ([`Record`]), so
//! a run that stopped is gone on with by running setup again. A record counts
//! only for the mark it was begun under.
//!
//! Everything that could refuse (a value, a changed backup folder) is asked
//! before the first change, and every root line is shown before one yes.
//!
//! The mark goes last but one, and never on a failure: a run that stops
//! leaves the jobs off, and `status` says so. A rehearsal nobody ran does not
//! keep it there (the ledger's G15): the record says "no rehearsal", and
//! `status` says it is owed.
//!
//! **A run that finishes an upgrade ends there.** The thirteen steps are the
//! next run's; the last line says so.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::answers::{defaults_value, AnswersError, Source};
use super::host::{display_line, Host};
use super::host_files::{defaults_with, unit_dropin, Change, PollPriority};
use super::places::{SystemPlaces, Unit, SERVICE_GROUP, SERVICE_USER};
use super::service::DirProbe;
use super::state::{upgrade_record_file, CatalogState, ConfigState};
use super::steps::check::{config_check, db_fsck, shown};
use super::steps::next::setup_again;
use super::steps::timers::{survey, TimerState};
use super::transcript::Transcript;
use super::values::TapePriority;
use super::{Cx, ServiceSide, SetupError, Step, StepError, StepState};
use crate::config::{PathsConfig, TapectlPaths};
use crate::error::EXIT_CATALOG_BUSY;
use crate::setup::Mode;

/// The parts, in order, as a stop names them and as the record lists them.
pub const PARTS: [&str; 9] = [
    "upgrade-notes",
    "upgrade-first-open",
    "upgrade-host-files",
    "upgrade-look",
    "upgrade-rehearsal",
    "upgrade-kit",
    "upgrade-backup",
    "upgrade-timers",
    "upgrade-way-back",
];

const NOTES: usize = 0;
const FIRST_OPEN: usize = 1;
const HOST_FILES: usize = 2;
const LOOK: usize = 3;
const REHEARSAL: usize = 4;
const KIT: usize = 5;
const BACKUP: usize = 6;

/// Why the finish stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpgradeRefusal {
    /// The mark is about another version than this program's.
    #[error(
        "the upgrade that is not finished is to {to}, and this program is {running}. Run the \
         installed one, `{program} setup --system`. If that is {running} too, install the {to} \
         package again"
    )]
    AnotherVersion {
        /// The version the mark names.
        to: String,
        /// This program's.
        running: String,
        /// The installed program.
        program: String,
    },

    /// The config names a state folder that is not there.
    #[error("the state folder {state} is not there. Is its filesystem mounted? Mount it")]
    StateMissing {
        /// The folder.
        state: PathBuf,
    },

    /// No catalog is where it should be, and no one said that is right.
    #[error(
        "there is no catalog in {state}. If the archive is on a filesystem that is not mounted, \
         mount it. If this host never had an archive, run this without --yes and answer yes"
    )]
    NoCatalog {
        /// The state folder.
        state: PathBuf,
    },

    /// The catalog does not read.
    #[error(
        "the catalog in {state} does not read as one: {why}. Put a copy in its place: \
         `tapectl-op db import BACKUP` (the daily copies are in {backups})"
    )]
    CatalogUnreadable {
        /// The state folder.
        state: PathBuf,
        /// Why.
        why: String,
        /// The backup folder.
        backups: String,
    },

    /// The catalog is a newer program's: a way back whose copy was not put
    /// back.
    #[error(
        "the catalog was changed by a newer tapectl (schema {schema}; this one knows {latest}). \
         Put back the copy from before that change, which loses what was recorded since: \
         `tapectl-op db import {copy}`. Or install the newer package again"
    )]
    CatalogNewer {
        /// The catalog's schema.
        schema: i64,
        /// This program's.
        latest: i64,
        /// The copy.
        copy: String,
    },

    /// This release's notes are not on the host, and no one is asked.
    #[error(
        "the notes of {version} are not at {}. Read them on the release page, then run this \
         without --yes and say so",
        file.display()
    )]
    NotesMissing {
        /// The release.
        version: String,
        /// Where the package has them.
        file: PathBuf,
    },

    /// The person wants to do what the notes ask first.
    #[error("stopped at the notes. Do what they ask")]
    NotesFirst,

    /// Under `--yes`, the answers file would change a value the host has.
    #[error(
        "the answers file would change {key} from \"{old}\" to \"{new}\", which --yes does not \
         agree to. Run this without --yes and answer, or give the value by its flag, or put the \
         answers file right"
    )]
    ValueWouldChange {
        /// The key in `/etc/default/tapectl`.
        key: String,
        /// The host's value.
        old: String,
        /// The answers file's.
        new: String,
    },

    /// A changed backup folder the service user cannot write.
    #[error(
        "the service user cannot write the new backup folder {dir}. Make it the service user's \
         (`sudo install -d -m 0700 -o tapectl -g tapectl {dir}`), or keep the folder this host has"
    )]
    BackupFolder {
        /// The folder.
        dir: String,
    },

    /// The first open did not leave this release's schema.
    #[error(
        "the catalog does not have this release's schema after its first open ({found}). Run \
         `tapectl-op db fsck` and see what it says"
    )]
    SchemaNotThisReleases {
        /// What it has.
        found: String,
    },

    /// The Heir Kit does not carry the installed program.
    #[error(
        "the Heir Kit in {dir} does not carry the installed program: {why}. Make it again: \
         `tapectl-op key escrow-kit {dir} --age-dir {age_dir}`"
    )]
    KitNotThisProgram {
        /// The kit's folder.
        dir: String,
        /// What differs.
        why: String,
        /// Where the package has `age`.
        age_dir: String,
    },

    /// The catalog's backup failed.
    #[error("the catalog's backup into {dir} failed (exit status {status}; why is above)")]
    BackupFailed {
        /// The folder.
        dir: String,
        /// The exit status.
        status: i32,
    },
}

/// A release's version, `X.Y.Z`; what a package adds after it is left out.
type Version = (u32, u32, u32);

fn version(text: &str) -> Option<Version> {
    let text = text.split(['-', '~', '+']).next()?;
    let mut parts = text.split('.').map(|part| part.parse().ok());
    let found = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(found)
}

fn spelled((x, y, z): Version) -> String {
    format!("{x}.{y}.{z}")
}

/// `/etc/tapectl/upgrade-pending`, as far as it could be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Mark {
    from: Option<Version>,
    to: Option<Version>,
    /// When it was written, in seconds since 1970.
    at: Option<i64>,
}

impl Mark {
    fn read(text: &str) -> Mark {
        let words: Vec<&str> = text.split_whitespace().collect();
        let [from, to, at] = words[..] else {
            return Mark::default();
        };
        Mark {
            from: version(from),
            to: version(to),
            at: chrono::DateTime::parse_from_rfc3339(at)
                .ok()
                .map(|at| at.timestamp()),
        }
    }

    /// Whether the older version was put back.
    fn is_a_way_back(&self) -> bool {
        matches!((self.from, self.to), (Some(from), Some(to)) if from > to)
    }
}

/// `<state>/upgrade-<version>`: what the finish did, as TOML.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    /// The mark it was begun under. Another one is another upgrade.
    mark: String,
    /// The parts that are done ([`PARTS`]).
    done: Vec<String>,
    /// The catalog's schema before the new program changed it; absent when
    /// it did not.
    schema_before: Option<i64>,
    /// "no rehearsal", or when it passed and on what.
    rehearsal: Option<String>,
    /// Whether a catalog copy was written.
    backup: Option<String>,
    /// When everything but the mark's removal was done, UTC.
    finished: Option<String>,
}

/// Finish the upgrade this host is in the middle of. `true`: there was one,
/// and the run ends here; `false`: there is none, and the steps run.
pub(super) fn finish(steps: &[Box<dyn Step>], cx: &mut Cx) -> Result<bool, SetupError> {
    // Not ready: the mark is not known, and step 1 comes first. No later
    // step starts a job while the mark is there.
    if cx.service_side != ServiceSide::Ready {
        return Ok(false);
    }
    let Some(text) = cx.state.upgrade_pending.clone() else {
        return Ok(false);
    };
    let mark = Mark::read(&text);
    let running = version(&cx.version);
    if let (Some(to), Some(running)) = (mark.to, running) {
        if to != running {
            let refusal = UpgradeRefusal::AnotherVersion {
                to: spelled(to),
                running: spelled(running),
                program: cx.places.program().display().to_string(),
            };
            return Err(stopped(NOTES, StepError::refused(refusal)));
        }
    }
    if !an_archive(cx).map_err(|e| stopped(NOTES, e))? {
        return Ok(false);
    }
    cx.say(&match mark.from {
        Some(from) if mark.is_a_way_back() => format!(
            "This host went back from {} to {}. That is finished first.",
            spelled(from),
            cx.version
        ),
        Some(from) => format!(
            "This host was upgraded from {} to {}. That is finished first.",
            spelled(from),
            cx.version
        ),
        None => format!(
            "This host was upgraded to {}, from a version that could not be read. That is \
             finished first.",
            cx.version
        ),
    });
    if cx.state.escrow_not_confirmed {
        // Before anything else, as on a first install (the ledger's G13 d).
        cx.say("The escrow secret first: it is not confirmed as written down.");
        run_step(steps, "keys", cx).map_err(|e| stopped(NOTES, e))?;
    }
    let record = cx
        .state
        .upgrade_record
        .as_deref()
        .and_then(|text| toml::from_str::<Record>(text).ok())
        .filter(|record| record.mark == text.trim())
        .unwrap_or_else(|| Record {
            mark: text.trim().to_string(),
            ..Record::default()
        });
    Finish {
        steps,
        mark,
        record,
        files: Files::default(),
        timers: Vec::new(),
        systemd: false,
    }
    .all(cx)?;
    Ok(true)
}

/// Said when a run stops before its first step and an upgrade is not
/// finished: a config key or an answer this release refuses is what its
/// notes are about. Looks only.
pub(super) fn name_the_notes(
    host: &dyn Host,
    places: &SystemPlaces,
    transcript: &Transcript,
    running: &str,
    error: &SetupError,
) {
    let of_a_release = match error {
        SetupError::ConfigDoesNotLoad { .. } => true,
        SetupError::Answers(AnswersError::RecordedAnswersNotGiven { .. }) => false,
        SetupError::Answers(_) => true,
        _ => false,
    };
    if !of_a_release || !matches!(host.stat(&places.upgrade_pending()), Ok(Some(_))) {
        return;
    }
    transcript.say(&format!(
        "note: the upgrade to {running} is not finished. What {running} asks of a host is in its \
         notes, under \"Upgrading\": {}",
        notes_file(places, running).display()
    ));
}

fn notes_file(places: &SystemPlaces, version: &str) -> PathBuf {
    places.release_notes_dir().join(format!("{version}.md"))
}

fn stopped(part: usize, source: StepError) -> SetupError {
    SetupError::Step {
        number: part + 1,
        of: PARTS.len(),
        step: PARTS[part],
        source,
    }
}

/// The state folder: the config's, else the answers'.
fn state_dir(cx: &Cx) -> PathBuf {
    let paths = cx.state.paths.as_ref();
    paths
        .and_then(|paths| paths.state.clone())
        .unwrap_or_else(|| cx.answers.state.value.as_path().to_path_buf())
}

/// Whether there is an archive whose upgrade can be finished. A host that
/// never finished its first setup has none: its mark is removed after a yes
/// and the steps go on. What looks like an archive out of reach is a refusal,
/// and the mark stays.
fn an_archive(cx: &mut Cx) -> Result<bool, StepError> {
    let state = state_dir(cx);
    let has_config = cx.state.config != ConfigState::Absent;
    if has_config && !cx.state.state_dir_exists {
        return Err(StepError::refused(UpgradeRefusal::StateMissing { state }));
    }
    match cx.state.catalog.clone() {
        CatalogState::Current { .. } | CatalogState::Older { .. } => return Ok(true),
        CatalogState::Unreadable { why } => {
            return Err(StepError::refused(UpgradeRefusal::CatalogUnreadable {
                state,
                why,
                backups: cx.answers.backup_dir.value.to_string(),
            }))
        }
        CatalogState::Newer { schema, latest } => {
            let copy = display_line(&[copy_of(&state, latest)]);
            return Err(StepError::refused(UpgradeRefusal::CatalogNewer {
                schema,
                latest,
                copy,
            }));
        }
        CatalogState::Absent => {}
    }
    let mark = cx.places.upgrade_pending().display().to_string();
    let argv = ["rm", "-f", mark.as_str()];
    let line = cx.host.root_line(&argv);
    cx.say(&format!(
        "The package was upgraded before this host had an archive ({} has no catalog), so there \
         is nothing to finish but the setup itself.",
        state.display()
    ));
    if cx.mode == Mode::DryRun {
        cx.say(&format!("  would: {line}"));
        return Ok(false);
    }
    // With a config, an empty folder may be an unmounted one.
    if has_config && cx.mode == Mode::Yes {
        return Err(StepError::refused(UpgradeRefusal::NoCatalog { state }));
    }
    cx.say(&format!("    {line}"));
    if !cx.confirm("Is that so? Remove the mark, as root", !has_config)? {
        return Err(StepError::refused(UpgradeRefusal::NoCatalog { state }));
    }
    cx.root_ok(&argv, "the mark of an upgrade with nothing to finish")?;
    cx.read_state()?;
    Ok(false)
}

fn copy_of(state: &Path, schema: i64) -> String {
    let name = format!("{COPY}{schema}");
    state.join(name).display().to_string()
}

const COPY: &str = "tapectl.db.before-schema-";

/// Run the step called `name` as the driver would.
fn run_step(steps: &[Box<dyn Step>], name: &str, cx: &mut Cx) -> Result<(), StepError> {
    let step = steps
        .iter()
        .find(|step| step.name() == name)
        .expect("a step's name is one of the thirteen");
    match step.state(cx)? {
        StepState::Done(note) => cx.say(&format!("  already done: {note}")),
        StepState::Todo(lines) if cx.mode == Mode::DryRun => would(cx, &lines),
        StepState::Todo(_) => {
            step.run(cx)?;
            cx.read_state()?;
        }
    }
    Ok(())
}

fn would(cx: &Cx, lines: &[String]) {
    for line in lines {
        cx.say(&format!("  would: {line}"));
    }
}

/// What this host's files are to say, and which of them do not yet.
#[derive(Debug, Default)]
struct Files {
    /// `/etc/default/tapectl`'s new text, when it changes.
    defaults: Option<String>,
    /// The drop-ins that change: the file, its text, and whether its folder
    /// has to be made.
    dropins: Vec<(PathBuf, String, bool)>,
    /// The folder the daily backup writes to.
    backup_dir: String,
}

/// Work out the host files (host_files makes their text). A value this run
/// would change is named, and asked about once; a no keeps the host's.
/// Nothing is written.
fn host_files(cx: &mut Cx) -> Result<Files, StepError> {
    let current = cx.host.read(&cx.places.defaults_file());
    let answers = &cx.answers;
    // TAPECTL_OPERATOR_SUDO is not among them: it records whether the sudoers
    // file is there, which step 1 alone writes.
    let mut values: Vec<(&str, String, Source)> = vec![
        (
            "TAPECTL_BACKUP_DIR",
            answers.backup_dir.value.to_string(),
            answers.backup_dir.source,
        ),
        (
            "TAPECTL_BACKUP_KEEP",
            answers.backup_keep.value.get().to_string(),
            answers.backup_keep.source,
        ),
        (
            "TAPECTL_TAPE_NICE",
            answers.tape_priority.value.nice_text(),
            answers.tape_priority.nice_source,
        ),
        (
            "TAPECTL_TAPE_IONICE",
            answers.tape_priority.value.ionice_text(),
            answers.tape_priority.ionice_source,
        ),
        (
            "TAPECTL_REHEARSE_WORK",
            answers.rehearse_work.value.to_string(),
            answers.rehearse_work.source,
        ),
    ];
    if let Some(file) = &answers.answers_file {
        // Named on the command line, whatever it holds.
        values.push(("TAPECTL_SETUP_ANSWERS", file.to_string(), Source::Flag));
    }
    let made = |values: &[(&str, String, Source)]| {
        let set: Vec<(&str, &str)> = values.iter().map(|(k, v, _)| (*k, v.as_str())).collect();
        defaults_with(current.as_deref(), &set)
    };
    let (mut text, mut changes) = made(&values);
    let replaced: Vec<Change> = changes.iter().filter(|c| c.replaces()).cloned().collect();
    if !replaced.is_empty() {
        cx.say(&format!(
            "This run would change what {} has:",
            cx.places.defaults_file().display()
        ));
        for change in &replaced {
            let old = change.old.as_deref().unwrap_or_default();
            cx.say(&format!(
                "    {}: \"{old}\" to \"{}\"",
                change.key, change.new
            ));
            let from_file = values
                .iter()
                .any(|(key, _, source)| *key == change.key && *source == Source::File);
            if cx.mode == Mode::Yes && from_file {
                return Err(StepError::refused(UpgradeRefusal::ValueWouldChange {
                    key: change.key.clone(),
                    old: old.to_string(),
                    new: change.new.clone(),
                }));
            }
        }
        if !cx.confirm("Change them? A no keeps what the host has", true)? {
            values.retain(|(key, _, _)| !replaced.iter().any(|change| change.key == *key));
            (text, changes) = made(&values);
        }
    }

    let value = |key: &str| defaults_value(&text, key).unwrap_or_default();
    let backup_dir = value("TAPECTL_BACKUP_DIR");
    if changes.iter().any(|c| c.key == "TAPECTL_BACKUP_DIR") && cx.mode != Mode::DryRun {
        let probed = cx.service_ok(&["setup-service", "probe-dir", &backup_dir])?;
        if !matches!(serde_json::from_str(&probed), Ok(DirProbe::Writable(_))) {
            return Err(StepError::refused(UpgradeRefusal::BackupFolder {
                dir: backup_dir,
            }));
        }
    }
    let priority = TapePriority::new(
        "TAPECTL_TAPE_NICE",
        &value("TAPECTL_TAPE_NICE"),
        "TAPECTL_TAPE_IONICE",
        &value("TAPECTL_TAPE_IONICE"),
    )?;
    let priority = PollPriority {
        nice: priority.nice(),
        ionice: priority.ionice().map(|io| (io.class(), io.level())),
    };

    // The folders the archive has, whatever a flag says: moving one is not
    // an upgrade's to do.
    let state = state_dir(cx);
    let logs = match &cx.state.paths {
        Some(paths) => {
            let layout = PathsConfig {
                state: Some(state.clone()),
                logs: paths.logs.clone(),
            };
            TapectlPaths::with_layout(cx.places.config_file(), &layout).logs_dir
        }
        None => cx.answers.logs.value.as_path().to_path_buf(),
    };
    let staging = match cx.state.config.facts() {
        Some(config) if !config.staging_dir.is_empty() => config.staging_dir.clone(),
        _ => cx.answers.staging.value.to_string(),
    };
    let folders = [
        state.display().to_string(),
        logs.display().to_string(),
        staging,
        backup_dir.clone(),
    ];
    let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
    let mut dropins = Vec::new();
    for unit in Unit::ALL {
        let file = cx.places.unit_dropin(unit);
        let text = unit_dropin(&folders, (unit == Unit::DrivePoll).then_some(priority));
        if cx.host.read(&file).as_deref() != Some(text.as_str()) {
            let no_folder = cx.host.stat(&cx.places.unit_dropin_dir(unit))?.is_none();
            dropins.push((file, text, no_folder));
        }
    }
    Ok(Files {
        defaults: (!changes.is_empty()).then_some(text),
        dropins,
        backup_dir,
    })
}

/// A copy of the catalog from before a schema change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Copy {
    schema: i64,
    /// When it was written, in seconds since 1970.
    at: i64,
}

struct Finish<'s> {
    steps: &'s [Box<dyn Step>],
    mark: Mark,
    record: Record,
    files: Files,
    /// The timers to start: enabled, and stopped by the upgrade.
    timers: Vec<String>,
    systemd: bool,
}

/// One of the parts.
type Part<F> = fn(&mut F, &mut Cx) -> Result<(), StepError>;

impl Finish<'_> {
    fn all(&mut self, cx: &mut Cx) -> Result<(), SetupError> {
        let parts: [Part<Self>; PARTS.len()] = [
            Self::notes,
            Self::first_open,
            Self::write_host_files,
            Self::look,
            Self::rehearsal,
            Self::kit,
            Self::backup,
            Self::start_timers,
            Self::way_back,
        ];
        for (part, run) in parts.into_iter().enumerate() {
            crate::signal::check(|| {
                "stopped between two parts of the upgrade; run `tapectl setup --system` again to \
                 go on"
                    .to_string()
            })
            .map_err(SetupError::Stopped)?;
            cx.say(&format!(
                "part {} of {}: {}",
                part + 1,
                PARTS.len(),
                PARTS[part]
            ));
            if self.is_done(part) {
                cx.say("  already done by an earlier run");
            } else {
                run(self, cx).map_err(|e| stopped(part, e))?;
            }
            if part == NOTES {
                // Before the first change: what could refuse, and the yes.
                self.prepare(cx).map_err(|e| stopped(HOST_FILES, e))?;
            }
        }
        Ok(())
    }

    /// Whether an earlier run did `part`. The host's files are compared each
    /// time: an answer may have changed since.
    fn is_done(&self, part: usize) -> bool {
        part != HOST_FILES && self.record.done.iter().any(|done| done == PARTS[part])
    }

    /// Record `part` as done.
    fn done(&mut self, part: usize, cx: &mut Cx) -> Result<(), StepError> {
        let name = PARTS[part].to_string();
        if !self.record.done.contains(&name) {
            self.record.done.push(name);
        }
        self.save(cx)
    }

    fn record_file(&self, cx: &Cx) -> PathBuf {
        upgrade_record_file(&state_dir(cx), &cx.version)
    }

    fn save(&self, cx: &mut Cx) -> Result<(), StepError> {
        let text = toml::to_string(&self.record).expect("strings and a number are TOML");
        let file = self.record_file(cx);
        cx.host
            .root_install(&text, &file, 0o600, SERVICE_USER, SERVICE_GROUP)?;
        Ok(())
    }

    /// Part 1: the "Upgrading" section of every release in between.
    fn notes(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        if self.mark.is_a_way_back() {
            cx.say("  none to read: this is an older release put back");
            return Ok(());
        }
        let dir = cx.places.release_notes_dir().display().to_string();
        let listed = cx.host.look(&["ls", &dir])?.stdout;
        let to = version(&cx.version);
        let mut between: Vec<Version> = listed
            .lines()
            .filter_map(|name| version(name.trim().strip_suffix(".md")?))
            .filter(|v| match self.mark.from {
                Some(from) => *v > from && Some(*v) <= to,
                None => Some(*v) == to,
            })
            .collect();
        between.sort();
        if self.mark.from.is_none() {
            cx.say(&format!(
                "  the version before is not known: read the notes of each release after yours, \
                 in {dir}"
            ));
        }
        if cx.mode == Mode::DryRun {
            let names: Vec<String> = between.iter().map(|v| spelled(*v)).collect();
            would(
                cx,
                &[format!("show the upgrading notes of {}", names.join(", "))],
            );
            return Ok(());
        }
        for release in &between {
            let name = spelled(*release);
            let file = notes_file(&cx.places, &name);
            match cx.host.read(&file).as_deref().map(upgrading_section) {
                Some(Some(section)) => {
                    cx.say(&format!("  upgrading to {name} ({}):", file.display()));
                    for line in section {
                        cx.say(&format!("    {line}"));
                    }
                }
                _ => cx.say(&format!(
                    "  {name}: its notes have no part about upgrading. Read them whole: {}",
                    file.display()
                )),
            }
        }
        if between.last().copied() != to {
            let version = cx.version.clone();
            let file = notes_file(&cx.places, &version);
            if cx.mode == Mode::Yes {
                return Err(StepError::refused(UpgradeRefusal::NotesMissing {
                    version,
                    file,
                }));
            }
            cx.say(&format!(
                "  the notes of {version} are not at {}: read them on the release page",
                file.display()
            ));
            if !cx.confirm("Have you read them, and done what they ask?", false)? {
                return Err(StepError::refused(UpgradeRefusal::NotesFirst));
            }
        } else if cx.mode == Mode::Yes {
            cx.say("  --yes goes on. Do what they ask of you");
        } else if !cx.confirm("Is what they ask of you done? Enter goes on", true)? {
            return Err(StepError::refused(UpgradeRefusal::NotesFirst));
        }
        Ok(())
    }

    /// Between parts 1 and 2: settle everything that could be refused, show
    /// root's lines and ask once. Then the record begins.
    fn prepare(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        self.files = host_files(cx)?;
        if let Some(survey) = survey(cx)? {
            self.systemd = true;
            if !cx.answers.no_timers {
                self.timers = survey.all(TimerState::Stopped);
            }
        }
        if cx.mode == Mode::DryRun {
            return Ok(());
        }
        let mut lines =
            vec![cx
                .host
                .install_line(&self.record_file(cx), 0o600, SERVICE_USER, SERVICE_GROUP)];
        lines.extend(self.file_lines(cx));
        lines.extend(self.last_lines(cx));
        cx.say(
            "Root is needed for these. The first is the record of what is done, written after \
             each part; the last ones come only when the rest went well:",
        );
        if !cx.consent(&lines, "Go on?")? {
            return Err(StepError::Declined {
                what: format!(
                    "the upgrade to {} is not finished, and no scheduled job runs until it is",
                    cx.version
                ),
            });
        }
        if let (None, CatalogState::Older { schema, .. }) =
            (self.record.schema_before, &cx.state.catalog)
        {
            // Kept before the open that changes it.
            self.record.schema_before = Some(*schema);
        }
        self.done(NOTES, cx)
    }

    /// Root's lines of part 3.
    fn file_lines(&self, cx: &Cx) -> Vec<String> {
        let mut lines = Vec::new();
        for (file, _, no_folder) in &self.files.dropins {
            if *no_folder {
                lines.push(cx.host.root_line(&strs(&make_folder(file))));
            }
            lines.push(cx.host.install_line(file, 0o644, "root", "root"));
        }
        if self.files.defaults.is_some() {
            let file = cx.places.defaults_file();
            lines.push(cx.host.install_line(&file, 0o644, "root", "root"));
        }
        if self.reloads() {
            lines.push(cx.host.root_line(&RELOAD));
        }
        lines
    }

    /// Whether systemd has to read its units again: a drop-in changes, or an
    /// earlier run may have written one and stopped before it did.
    fn reloads(&self) -> bool {
        let written = self.record.done.iter().any(|d| d == PARTS[HOST_FILES]);
        self.systemd && (!self.files.dropins.is_empty() || !written)
    }

    /// Root's lines of part 8.
    fn last_lines(&self, cx: &Cx) -> Vec<String> {
        let mut lines = vec![cx.host.root_line(&strs(&remove_mark(cx)))];
        if !self.timers.is_empty() {
            lines.push(cx.host.root_line(&strs(&self.start())));
        }
        lines
    }

    fn start(&self) -> Vec<String> {
        let mut argv = vec!["systemctl".to_string(), "start".to_string()];
        argv.extend(self.timers.iter().cloned());
        argv
    }

    /// Part 2: the first open of the catalog by the new program, on purpose.
    fn first_open(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        if cx.mode == Mode::DryRun {
            let mut lines = vec![
                format!("run: {}", cx.host.service_line(&["config", "check"])),
                format!("run: {}", cx.host.service_line(&["db", "fsck"])),
            ];
            if let CatalogState::Older { schema, latest } = &cx.state.catalog {
                lines.push(format!(
                    "which changes the catalog's schema from {schema} to {latest}, after a copy: \
                     {}",
                    copy_of(&state_dir(cx), *schema)
                ));
            }
            would(cx, &lines);
            return Ok(());
        }
        if let Err(e) = config_check(cx) {
            cx.say(&format!(
                "  what {} asks of a config is in its notes: {}",
                cx.version,
                notes_file(&cx.places, &cx.version).display()
            ));
            return Err(e);
        }
        db_fsck(cx)?;
        cx.read_state()?;
        let schema = match &cx.state.catalog {
            CatalogState::Current { schema } => *schema,
            other => {
                return Err(StepError::refused(UpgradeRefusal::SchemaNotThisReleases {
                    found: format!("{other:?}"),
                }))
            }
        };
        let copies = self.copies(cx)?;
        let state = state_dir(cx);
        match self.record.schema_before {
            None => cx.say(&format!(
                "  the catalog's schema is {schema}, as before the upgrade"
            )),
            Some(before) if copies.iter().any(|copy| copy.schema == before) => cx.say(&format!(
                "  the catalog's schema is {schema} now. The copy from before, at schema \
                 {before}: {}",
                copy_of(&state, before)
            )),
            Some(before) => cx.say(&format!(
                "  the catalog's schema is {schema} now, and no copy from before, at schema \
                 {before}, was found in {}: the way back needs one of the daily copies",
                state.display()
            )),
        }
        let earlier: Vec<String> = copies
            .iter()
            .filter(|copy| Some(copy.schema) != self.record.schema_before)
            .map(|copy| copy_of(&state, copy.schema))
            .collect();
        if !earlier.is_empty() {
            cx.say(&format!(
                "  copies from before earlier upgrades, which setup never deletes: {}",
                earlier.join(", ")
            ));
        }
        self.done(FIRST_OPEN, cx)
    }

    /// The copies in the state folder, oldest schema first. One written
    /// since the mark is this upgrade's, though another command than this
    /// run's was the first to open the catalog.
    fn copies(&mut self, cx: &mut Cx) -> Result<Vec<Copy>, StepError> {
        let state = state_dir(cx).display().to_string();
        let name = format!("{COPY}*");
        let argv = [
            "find",
            &state,
            "-maxdepth",
            "1",
            "-name",
            &name,
            "-printf",
            "%f %T@\\n",
        ];
        let found = cx.host.root_look(&argv, "the catalog's copies")?.stdout;
        let mut copies: Vec<Copy> = found
            .lines()
            .filter_map(|line| {
                let (name, at) = line.split_once(' ')?;
                Some(Copy {
                    schema: name.strip_prefix(COPY)?.parse().ok()?,
                    at: at.split('.').next()?.parse().ok()?,
                })
            })
            .collect();
        copies.sort_by_key(|copy| copy.schema);
        if self.record.schema_before.is_none() && !self.mark.is_a_way_back() {
            let since = |copy: &&Copy| self.mark.at.is_some_and(|at| copy.at >= at);
            self.record.schema_before = copies.iter().filter(since).map(|c| c.schema).min();
        }
        Ok(copies)
    }

    /// Part 3: `/etc/default/tapectl` and the drop-ins.
    fn write_host_files(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        if self.files.defaults.is_none() && self.files.dropins.is_empty() {
            cx.say("  this host's files say what they should already");
        }
        if cx.mode == Mode::DryRun {
            let lines = self.file_lines(cx);
            would(cx, &lines);
            return Ok(());
        }
        let reloads = self.reloads();
        let files = std::mem::take(&mut self.files);
        self.files.backup_dir.clone_from(&files.backup_dir);
        for (file, text, no_folder) in &files.dropins {
            if *no_folder {
                cx.root_ok(&strs(&make_folder(file)), "the unit's drop-in folder")?;
            }
            cx.host.root_install(text, file, 0o644, "root", "root")?;
        }
        if let Some(text) = &files.defaults {
            let file = cx.places.defaults_file();
            cx.host.root_install(text, &file, 0o644, "root", "root")?;
        }
        if reloads {
            cx.root_ok(&RELOAD, "the units' new drop-ins")?;
        }
        self.done(HOST_FILES, cx)
    }

    fn done_unless_dry(&mut self, part: usize, cx: &mut Cx) -> Result<(), StepError> {
        match cx.mode {
            Mode::DryRun => Ok(()),
            _ => self.done(part, cx),
        }
    }

    /// Part 4: shown, and never acted on.
    fn look(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        let commands: [&[&str]; 3] = [&["status"], &["audit"], &["report", "failed-stages"]];
        if cx.mode == Mode::DryRun {
            let lines = commands.map(|args| format!("run: {}", cx.host.service_line(args)));
            would(cx, &lines);
            return Ok(());
        }
        for args in commands {
            let status = shown(cx, args)?;
            if status != 0 {
                cx.say(&format!(
                    "  `tapectl-op {}` ended with exit status {status}. It stops nothing here: \
                     read what it says",
                    args.join(" ")
                ));
            }
        }
        self.done(LOOK, cx)
    }

    /// Part 5: the rehearsal of the new program.
    fn rehearsal(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        run_step(self.steps, "rehearsal", cx)?;
        self.record.rehearsal = Some(match &cx.state.rehearsal {
            Some(record) => format!("passed at {} on {}", record.at, record.serial),
            None => "no rehearsal".to_string(),
        });
        self.done_unless_dry(REHEARSAL, cx)
    }

    /// Part 6: the Heir Kit with the new program.
    fn kit(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        run_step(self.steps, "kit", cx)?;
        if cx.mode == Mode::DryRun {
            return Ok(());
        }
        // One of this version made by another build is made again, unasked.
        if let Some(why) = kit_differs(cx)? {
            cx.say(&format!("  the kit is made again: {why}"));
            // By the command and not by the step, which may take a kit of
            // this version for done.
            let dir = cx.answers.kit_out.value.to_string();
            let age_dir = cx.places.lib_dir().display().to_string();
            let args = ["key", "escrow-kit", &dir, "--age-dir", &age_dir];
            let status = shown(cx, &args)?;
            if status != 0 {
                return Err(StepError::CommandFailed {
                    line: cx.host.service_line(&args),
                    status,
                });
            }
            if let Some(why) = kit_differs(cx)? {
                return Err(StepError::refused(UpgradeRefusal::KitNotThisProgram {
                    dir,
                    why,
                    age_dir,
                }));
            }
        }
        cx.say(
            "  print its COVER.txt, put the new files on the medium in each envelope, and destroy \
             the sheets they replace: an older kit's tapectl may refuse the tapes this one writes",
        );
        self.done(KIT, cx)
    }

    /// Part 7: a backup by the new program.
    fn backup(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        let dir = self.files.backup_dir.clone();
        let args = ["db", "backup", dir.as_str()];
        if cx.mode == Mode::DryRun {
            would(cx, &[format!("run: {}", cx.host.service_line(&args))]);
            return Ok(());
        }
        let said = match shown(cx, &args)? {
            0 => "written",
            EXIT_CATALOG_BUSY => "none written: the catalog was busy",
            status => {
                return Err(StepError::refused(UpgradeRefusal::BackupFailed {
                    dir,
                    status,
                }))
            }
        };
        cx.say(&match said {
            "written" => format!("  a copy was written into {dir}"),
            _ => format!(
                "  NO copy was written: another tapectl command holds the catalog. Later: \
                 `tapectl-op {}`",
                display_line(&args.map(String::from))
            ),
        });
        self.record.backup = Some(said.to_string());
        self.done(BACKUP, cx)
    }

    /// Part 8: the mark goes, and the jobs run again.
    fn start_timers(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        if cx.mode == Mode::DryRun {
            let lines = self.last_lines(cx);
            would(cx, &lines);
            return Ok(());
        }
        // Recorded first: with the mark gone nothing would come back here.
        // It is not in `done`, so a removal that failed is tried again.
        self.record.finished = Some(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
        self.save(cx)?;
        cx.root_ok(&strs(&remove_mark(cx)), "the upgrade is finished")?;
        if self.timers.is_empty() {
            cx.say("  no timer is started: none that is enabled was stopped, or --no-timers");
        } else {
            cx.root_ok(&strs(&self.start()), "the scheduled jobs")?;
            cx.say(&format!("  running again: {}", self.timers.join(", ")));
        }
        Ok(())
    }

    /// Part 9: how to go back.
    fn way_back(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        let again = setup_again(cx);
        if cx.mode == Mode::DryRun {
            would(cx, &["print the way back for this host".to_string()]);
            return Ok(());
        }
        match self.mark.from {
            Some(from) if !self.mark.is_a_way_back() => {
                for line in way_back(cx, &spelled(from), self.record.schema_before, &again) {
                    cx.say(&format!("  {line}"));
                }
            }
            _ => cx.say("  none to print: the version to go back to is not known"),
        }
        if self.record.rehearsal.as_deref() == Some("no rehearsal") {
            cx.say(
                "This build has NO green rehearsal on this host. `tapectl-op status` names the \
                 command: run it before the next production tape.",
            );
        }
        cx.say(&format!(
            "The upgrade to {} is finished. The setup's own steps were not run: `{again}` checks \
             them.",
            cx.version
        ));
        Ok(())
    }
}

/// The lines that put the release before back (plan 7.1, "Rollback").
fn way_back(cx: &Cx, from: &str, schema_before: Option<i64>, again: &str) -> Vec<String> {
    let mut lines = vec![
        format!("To go back to {from}, with its package from its release page:"),
        format!("    sudo touch {}", cx.places.allow_downgrade().display()),
        format!("    sudo apt install ./tapectl_{from}_amd64.deb"),
    ];
    if let Some(schema) = schema_before {
        let copy = display_line(&[copy_of(&state_dir(cx), schema)]);
        lines.push(format!("    tapectl-op db import {copy}"));
    }
    lines.push("    tapectl-op db fsck".to_string());
    lines.push(format!("    {again}"));
    lines.push(match schema_before {
        Some(_) => {
            "The import loses what the catalog recorded after that copy, and the older program \
             may refuse a tape this one wrote"
                .to_string()
        }
        None => "The catalog's schema did not change, so the catalog stays as it is".to_string(),
    });
    lines
}

/// What about the kit is not the installed program's, if anything. A kit
/// this account cannot read is said, and not taken for a wrong one.
fn kit_differs(cx: &mut Cx) -> Result<Option<String>, StepError> {
    let dir = cx.answers.kit_out.value.as_path().to_path_buf();
    let carried = dir.join(format!("tapectl-{}", cx.version));
    // Not there is known; out of this account's sight is not.
    if matches!(cx.host.stat(&carried), Ok(None)) {
        return Ok(Some(format!("{} is not in it", carried.display())));
    }
    let (carried, installed) = (
        carried.display().to_string(),
        cx.places.program().display().to_string(),
    );
    let out = cx.host.look(&["sha256sum", &carried, &installed])?;
    let sums: Vec<&str> = out
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    let cover = cx.host.read(&dir.join("COVER.txt"));
    let (true, [carried, installed], Some(cover)) = (out.success(), &sums[..], cover) else {
        cx.say(&format!(
            "  note: this account could not read the kit in {} to compare its program with the \
             installed one",
            dir.display()
        ));
        return Ok(None);
    };
    Ok(if carried != installed {
        Some("its program has another sha256".to_string())
    } else if !cover.contains(installed) {
        Some("its COVER.txt does not name that program's sha256".to_string())
    } else {
        None
    })
}

/// The lines of the notes' "Upgrading" section; `None` when there is none.
fn upgrading_section(notes: &str) -> Option<Vec<&str>> {
    let mut lines = notes
        .lines()
        .skip_while(|line| !line.starts_with("## Upgrading"));
    lines.next()?;
    let section: Vec<&str> = lines.take_while(|line| !line.starts_with("## ")).collect();
    let from = section.iter().position(|line| !line.trim().is_empty())?;
    let to = section.iter().rposition(|line| !line.trim().is_empty())?;
    Some(section[from..=to].to_vec())
}

const RELOAD: [&str; 2] = ["systemctl", "daemon-reload"];

fn remove_mark(cx: &Cx) -> Vec<String> {
    let mark = cx.places.upgrade_pending().display().to_string();
    vec!["rm".into(), "-f".into(), mark]
}

fn make_folder(file: &Path) -> Vec<String> {
    let dir = file.parent().unwrap_or(file).display().to_string();
    [
        "install", "-d", "-m", "0755", "-o", "root", "-g", "root", &dir,
    ]
    .map(String::from)
    .to_vec()
}

fn strs(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::super::host::{Call, FakeHost, FileStat, Output};
    use super::super::state::ArchiveState;
    use super::super::steps::check::bench::{set_up, Bench};
    use super::super::steps::next::printed_commands_parse;
    use super::super::steps::timers::script_timers;
    use super::super::STATE_ARGS;
    use super::*;

    const MARK: &str = "2.4.0 2.6.0 2026-12-28T01:00:00Z\n";
    /// 2026-12-28T01:00:05Z, and a year earlier.
    const JUST_NOW: &str = "1798419605.5";
    const LONG_AGO: &str = "1766883605.5";
    const RECORD: &str = "/var/lib/tapectl/upgrade-2.6.0";
    const NOTES_DIR: &str = "/usr/share/doc/tapectl/releases";
    const FIND: [&str; 8] = [
        "find",
        "/var/lib/tapectl",
        "-maxdepth",
        "1",
        "-name",
        "tapectl.db.before-schema-*",
        "-printf",
        "%f %T@\\n",
    ];
    const RM: [&str; 3] = ["rm", "-f", "/etc/tapectl/upgrade-pending"];
    const START: [&str; 5] = [
        "systemctl",
        "start",
        "tapectl-audit.timer",
        "tapectl-backup.timer",
        "tapectl-drive-poll.timer",
    ];
    const SHA: &str = "aaaa";
    const CARRIED: &str = "/var/cache/tapectl/heir-kit/tapectl-2.6.0";
    const REMAKE: [&str; 5] = [
        "key",
        "escrow-kit",
        "/var/cache/tapectl/heir-kit",
        "--age-dir",
        "/usr/lib/tapectl",
    ];

    /// One of the thirteen, that only says it ran.
    struct Named {
        name: &'static str,
        done: bool,
        ran: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Step for Named {
        fn name(&self) -> &'static str {
            self.name
        }
        fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
            Ok(match self.done {
                true => StepState::Done("it is there".into()),
                false => StepState::Todo(vec![format!("do {}", self.name)]),
            })
        }
        fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
            self.ran.borrow_mut().push(self.name);
            Ok(())
        }
    }

    struct Upgrade {
        bench: Bench,
        kit_is_there: bool,
        ran: Rc<RefCell<Vec<&'static str>>>,
    }

    /// The archive as the new program finds it, its schema changed or not.
    fn found(catalog: CatalogState) -> ArchiveState {
        ArchiveState {
            catalog,
            upgrade_pending: Some(MARK.into()),
            ..set_up()
        }
    }

    fn older() -> CatalogState {
        CatalogState::Older {
            schema: 38,
            latest: 40,
        }
    }

    /// The default backup folder, which is new to a host with no defaults
    /// file and so is asked about.
    fn script_backup_folder(host: &mut FakeHost) {
        host.script_service(
            &["setup-service", "probe-dir", "/var/backups/tapectl"],
            Output::ok(writable()),
        );
    }

    fn script_sums(host: &mut FakeHost, carried: &str) {
        host.script_look(
            &["sha256sum", CARRIED, "/usr/bin/tapectl"],
            Output::ok(format!("{carried}  a\n{SHA}  b\n")),
        );
    }

    impl Upgrade {
        /// A host upgraded from 2.4.0 a moment ago, the timers stopped by
        /// the package, whose every command goes well.
        fn new() -> Upgrade {
            Upgrade::with_kits(&[SHA])
        }

        /// [`Upgrade::new`], with the sha256 of the kit's program each time
        /// it is compared.
        fn with_kits(sums: &[&str]) -> Upgrade {
            let mut bench = Bench::new().typing("\ny\n");
            bench.state = found(older());
            let host = &mut bench.host;
            script_timers(host, [TimerState::Stopped; 3]);
            host.script_look(
                &["ls", NOTES_DIR],
                Output::ok("2.3.0.md\n2.4.0.md\n2.5.0.md\n2.6.0.md\nREADME\n"),
            );
            for (version, text) in [
                ("2.4.0", "# 2.4.0\n\n## Upgrading\n\nnot this one\n"),
                (
                    "2.5.0",
                    "# 2.5.0\n\n## Upgrading\n\nset a key\n\n## After\n\nno\n",
                ),
                ("2.6.0", "# 2.6.0\n\nnothing to say\n"),
            ] {
                host.with_file(format!("{NOTES_DIR}/{version}.md"), text);
            }
            host.script_service(&["config", "check"], Output::ok("config: valid\n"));
            host.script_service(&["db", "fsck"], Output::ok("clean\n"));
            host.script_service(&["status"], Output::ok("units: 3\n"));
            host.script_service(&["audit"], Output::exited(2, "1 violation\n"));
            host.script_service(&["report", "failed-stages"], Output::ok("none\n"));
            host.script_service(
                &["db", "backup", "/var/backups/tapectl"],
                Output::ok("database backed up\n"),
            );
            script_backup_folder(host);
            host.script_root_look(
                &FIND,
                Output::ok(format!(
                    "tapectl.db.before-schema-38 {JUST_NOW}\n\
                     tapectl.db.before-schema-31 {LONG_AGO}\n"
                )),
            );
            for unit in Unit::ALL {
                let dir = host.places().unit_dropin_dir(unit).display().to_string();
                host.script_root(
                    &[
                        "install", "-d", "-m", "0755", "-o", "root", "-g", "root", &dir,
                    ],
                    Output::ok(""),
                );
            }
            host.script_root(&RELOAD, Output::ok(""));
            host.script_root(&RM, Output::ok(""));
            host.script_root(&START, Output::ok(""));
            for sum in sums {
                script_sums(host, sum);
            }
            host.with_stat(CARRIED, FileStat::file(990, 989, 0o755));
            host.script_service(&REMAKE, Output::ok("kit written\n"));
            host.with_file(
                "/var/cache/tapectl/heir-kit/COVER.txt",
                format!("      sha256  {SHA}\n"),
            );
            host.script_service(
                &STATE_ARGS,
                Output::ok(found(CatalogState::Current { schema: 40 }).to_json()),
            );
            Upgrade {
                bench,
                kit_is_there: false,
                ran: Rc::default(),
            }
        }

        fn finish(&mut self) -> Result<bool, SetupError> {
            let steps: Vec<Box<dyn Step>> = ["keys", "kit", "rehearsal"]
                .into_iter()
                .map(|name| {
                    Box::new(Named {
                        name,
                        done: name == "kit" && self.kit_is_there,
                        ran: self.ran.clone(),
                    }) as Box<dyn Step>
                })
                .collect();
            self.bench.with(|cx| finish(&steps, cx))
        }

        /// The refusal the finish ends with, and the part it was in.
        fn refusal(&mut self) -> (usize, UpgradeRefusal) {
            match self.finish().unwrap_err() {
                SetupError::Step { number, source, .. } => (
                    number,
                    source
                        .refusal::<UpgradeRefusal>()
                        .unwrap_or_else(|| panic!("{source}"))
                        .clone(),
                ),
                other => panic!("{other}"),
            }
        }

        fn record(&self) -> Record {
            toml::from_str(&self.bench.host.read(RECORD.as_ref()).unwrap()).unwrap()
        }

        /// What was run, the record's writes and what only asks
        /// (`setup-service state` and `probe-dir`) left out.
        fn lines(&self) -> Vec<String> {
            self.bench
                .lines()
                .into_iter()
                .filter(|line| !line.ends_with(RECORD) && !line.contains(" setup-service "))
                .collect()
        }

        fn removed_the_mark(&self) -> bool {
            self.lines().iter().any(|line| line.contains("rm -f"))
        }
    }

    const SERVICE: &str = "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml";

    /// The whole finish, in its order.
    #[test]
    fn the_nine_parts_run_in_order_and_the_mark_goes_last() {
        let mut up = Upgrade::new();
        assert!(up.finish().unwrap());
        let mut expected = vec![
            format!("{SERVICE} config check"),
            format!("{SERVICE} db fsck"),
        ];
        for unit in ["audit", "backup", "drive-poll"] {
            let dir = format!("/etc/systemd/system/tapectl-{unit}.service.d");
            expected.push(format!("sudo install -d -m 0755 -o root -g root {dir}"));
            expected.push(format!(
                "sudo install -m 0644 -o root -g root <temporary file> {dir}/10-paths.conf"
            ));
        }
        expected.extend([
            "sudo install -m 0644 -o root -g root <temporary file> /etc/default/tapectl"
                .to_string(),
            "sudo systemctl daemon-reload".into(),
            format!("{SERVICE} status"),
            format!("{SERVICE} audit"),
            format!("{SERVICE} report failed-stages"),
            format!("{SERVICE} db backup /var/backups/tapectl"),
            "sudo rm -f /etc/tapectl/upgrade-pending".into(),
            format!("sudo {}", START.join(" ")),
        ]);
        assert_eq!(up.lines(), expected);
        assert_eq!(*up.ran.borrow(), ["rehearsal", "kit"]);

        let record = up.record();
        assert_eq!(record.mark, MARK.trim());
        assert_eq!(record.schema_before, Some(38));
        assert_eq!(record.rehearsal.as_deref(), Some("no rehearsal"));
        assert_eq!(record.backup.as_deref(), Some("written"));
        assert!(record.finished.is_some());

        let said = up.bench.said();
        for part in [
            "upgrading to 2.5.0",
            "    set a key\n",
            "2.6.0: its notes have no part about upgrading",
            "The copy from before, at schema 38: /var/lib/tapectl/tapectl.db.before-schema-38",
            "earlier upgrades, which setup never deletes: \
             /var/lib/tapectl/tapectl.db.before-schema-31",
            "    1 violation\n",
            "a copy was written into /var/backups/tapectl",
            "    sudo touch /etc/tapectl/allow-downgrade\n",
            "    sudo apt install ./tapectl_2.4.0_amd64.deb\n",
            "    tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38\n",
            "NO green rehearsal",
        ] {
            assert!(said.contains(part), "{part} in {said}");
        }
        for not_said in ["not this one", "upgrading to 2.4.0", "    no\n"] {
            assert!(!said.contains(not_said), "{not_said} in {said}");
        }
        printed_commands_parse(&said);
    }

    /// Root's lines are shown whole, once, before the first of them.
    #[test]
    fn root_is_asked_for_once_and_a_no_changes_nothing() {
        let mut up = Upgrade::new();
        up.bench.input = "\nn\n".into();
        let err = up.finish().unwrap_err();
        assert!(matches!(
            err,
            SetupError::Step {
                source: StepError::Declined { .. },
                ..
            }
        ));
        assert!(up.lines().is_empty());
        assert!(up.bench.host.installed().is_empty());
        let said = up.bench.said();
        for line in [
            "upgrade-2.6.0\n",
            "10-paths.conf\n",
            "/etc/default/tapectl\n",
            "    sudo systemctl daemon-reload\n",
            "    sudo rm -f /etc/tapectl/upgrade-pending\n",
            "    sudo systemctl start tapectl-audit.timer",
        ] {
            assert!(said.contains(line), "{line} in {said}");
        }
    }

    #[test]
    fn a_host_with_no_mark_or_no_answer_yet_is_none_of_its_business() {
        let mut up = Upgrade::new();
        up.bench.state.upgrade_pending = None;
        assert!(!up.finish().unwrap());
        let mut up = Upgrade::new();
        up.bench.side = ServiceSide::NoAccount;
        assert!(!up.finish().unwrap());
        assert!(up.bench.host.calls().is_empty());
    }

    #[test]
    fn a_dry_run_says_each_part_and_changes_nothing() {
        let mut up = Upgrade::new();
        up.bench.mode = Mode::DryRun;
        assert!(up.finish().unwrap());
        assert!(up.lines().is_empty(), "{:?}", up.lines());
        assert!(up.ran.borrow().is_empty());
        let said = up.bench.said();
        for part in [
            "part 9 of 9",
            "would: show the upgrading notes of 2.5.0, 2.6.0",
            "schema from 38 to 40",
            "would: do rehearsal",
            "would: sudo rm -f /etc/tapectl/upgrade-pending",
        ] {
            assert!(said.contains(part), "{part} in {said}");
        }
    }

    /// A run that stopped is gone on with: what was done is not done again.
    #[test]
    fn a_stopped_run_keeps_the_mark_and_the_next_goes_on() {
        let mut up = Upgrade::new();
        assert!(up.finish().unwrap());

        let mut again = Upgrade::new();
        let mut record = up.record();
        record.done.retain(|part| part != PARTS[BACKUP]);
        record.finished = None;
        again.bench.state = found(CatalogState::Current { schema: 40 });
        again.bench.state.upgrade_record = Some(toml::to_string(&record).unwrap());
        again.bench.input = "y\n".into();
        for (file, content) in ["audit", "backup", "drive-poll"]
            .map(|unit| format!("/etc/systemd/system/tapectl-{unit}.service.d/10-paths.conf"))
            .into_iter()
            .chain(["/etc/default/tapectl".to_string()])
            .map(|file| {
                let text = up.bench.host.read(file.as_ref()).unwrap();
                (file, text)
            })
        {
            again.bench.host.with_file(file, content);
        }
        assert!(again.finish().unwrap());
        assert_eq!(
            again.lines(),
            [
                format!("{SERVICE} db backup /var/backups/tapectl"),
                "sudo rm -f /etc/tapectl/upgrade-pending".into(),
                format!("sudo {}", START.join(" ")),
            ]
        );
        assert!(again.ran.borrow().is_empty());
        // The schema the first run noted is still what the way back needs.
        assert!(again
            .bench
            .said()
            .contains("tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38"));

        // Stopped before systemd was told: the files match, and it is told.
        let mut told = Upgrade::new();
        for unit in ["audit", "backup", "drive-poll"] {
            let file = format!("/etc/systemd/system/tapectl-{unit}.service.d/10-paths.conf");
            let text = up.bench.host.read(file.as_ref()).unwrap();
            told.bench.host.with_file(file, text);
        }
        record.done = vec![PARTS[NOTES].into(), PARTS[FIRST_OPEN].into()];
        told.bench.state.upgrade_record = Some(toml::to_string(&record).unwrap());
        told.bench.input = "y\n".into();
        assert!(told.finish().unwrap());
        let lines = told.lines();
        assert!(!lines.iter().any(|line| line.contains("10-paths.conf")));
        let reloads = |line: &&String| line.ends_with("systemctl daemon-reload");
        assert_eq!(lines.iter().filter(reloads).count(), 1);
        assert!(told
            .bench
            .said()
            .contains("    sudo systemctl daemon-reload\n"));

        // A record of another mark is another upgrade's.
        record.mark = "2.3.0 2.6.0 2025-01-01T00:00:00Z".into();
        let mut other = Upgrade::new();
        other.bench.state.upgrade_record = Some(toml::to_string(&record).unwrap());
        assert!(other.finish().unwrap());
        assert_eq!(*other.ran.borrow(), ["rehearsal", "kit"]);
    }

    #[test]
    fn a_failed_part_leaves_the_mark() {
        let mut up = Upgrade::new();
        up.bench.flags.backup_dir = Some("/srv/copies".into());
        up.bench.host.script_service(
            &["setup-service", "probe-dir", "/srv/copies"],
            Output::ok(writable()),
        );
        up.bench
            .host
            .script_service(&["db", "backup", "/srv/copies"], Output::exited(2, "no\n"));
        assert_eq!(
            up.refusal(),
            (
                7,
                UpgradeRefusal::BackupFailed {
                    dir: "/srv/copies".into(),
                    status: 2
                }
            )
        );
        assert!(!up.removed_the_mark());
        assert!(!up.record().done.contains(&PARTS[BACKUP].to_string()));

        // A busy catalog writes none, says so, and the finish goes on.
        let mut up = Upgrade::new();
        up.bench.flags.backup_dir = Some("/srv/copies".into());
        up.bench.host.script_service(
            &["setup-service", "probe-dir", "/srv/copies"],
            Output::ok(writable()),
        );
        up.bench
            .host
            .script_service(&["db", "backup", "/srv/copies"], Output::exited(75, ""));
        assert!(up.finish().unwrap());
        assert!(up.bench.said().contains("NO copy was written"));
        assert_eq!(
            up.record().backup.as_deref(),
            Some("none written: the catalog was busy")
        );
    }

    fn writable() -> String {
        serde_json::to_string(&DirProbe::Writable(super::super::service::DirFacts {
            uid: 990,
            gid: 990,
            mode: 0o700,
            readable: true,
        }))
        .unwrap()
    }

    /// The ledger's U7: a key this release refuses, and its notes named.
    #[test]
    fn a_config_the_release_refuses_stops_at_the_first_open_with_the_notes_named() {
        let heard = Transcript::new();
        let mut host = FakeHost::new(SystemPlaces::host());
        host.with_stat(
            "/etc/tapectl/upgrade-pending",
            FileStat::file(990, 989, 0o644),
        );
        let error = SetupError::ConfigDoesNotLoad {
            config: "/etc/tapectl/config.toml".into(),
            why: "unknown key".into(),
        };
        let places = SystemPlaces::host();
        name_the_notes(&host, &places, &heard, "2.6.0", &error);
        assert!(heard.text().contains("releases/2.6.0.md"));
        // Not an upgrade: nothing is said.
        let quiet = Transcript::new();
        host.remove("/etc/tapectl/upgrade-pending".as_ref());
        name_the_notes(&host, &places, &quiet, "2.6.0", &error);
        assert_eq!(quiet.text(), "");

        // The same from `config check` itself.
        let mut up = Upgrade::new();
        up.bench.host = first_open_host(Output::exited(2, "config: INVALID\n"), older());
        up.bench.host.set_transcript(up.bench.transcript.clone());
        assert!(matches!(
            up.finish().unwrap_err(),
            SetupError::Step { number: 2, .. }
        ));
        let said = up.bench.said();
        assert!(said.contains("    config: INVALID\n"), "{said}");
        assert!(said.contains("asks of a config is in its notes"), "{said}");
        assert!(!up.removed_the_mark());
        assert!(!up.lines().iter().any(|line| line.contains("fsck")));
        // What the schema was is kept before the open that may change it.
        assert_eq!(up.record().schema_before, Some(38));
    }

    #[test]
    fn a_first_open_that_leaves_an_older_schema_is_refused() {
        let mut up = Upgrade::new();
        up.bench.host = first_open_host(Output::ok(""), older());
        let (part, refusal) = up.refusal();
        assert_eq!(part, 2);
        assert!(matches!(
            refusal,
            UpgradeRefusal::SchemaNotThisReleases { .. }
        ));
    }

    /// A host that answers up to the first open and no further, with no
    /// systemd.
    fn first_open_host(check: Output, after: CatalogState) -> FakeHost {
        // The accounts and the places are the bench's; its answers are not.
        let mut host = Bench::new().host;
        host.remove("/run/systemd/system".as_ref());
        script_backup_folder(&mut host);
        host.script_service(&["config", "check"], check);
        host.script_service(&["db", "fsck"], Output::ok(""));
        host.script_service(&STATE_ARGS, Output::ok(found(after).to_json()));
        host.script_look(&["ls", NOTES_DIR], Output::ok("2.6.0.md\n"));
        host.with_file(format!("{NOTES_DIR}/2.6.0.md"), "x\n");
        for unit in Unit::ALL {
            let dir = host.places().unit_dropin_dir(unit);
            host.with_stat(dir, FileStat::dir(0, 0, 0o755));
        }
        host
    }

    /// The ledger's row 66: stopped after any part, the next run repeats
    /// nothing of the parts before it.
    #[test]
    fn a_run_stopped_after_any_part_repeats_none_of_the_parts_before() {
        // A command of each part that is recorded as done.
        let of_part = [
            (FIRST_OPEN, "db fsck"),
            (LOOK, "report failed-stages"),
            (BACKUP, "db backup"),
        ];
        for stop in NOTES..=BACKUP {
            let mut up = Upgrade::new();
            up.bench.input = "y\n".into();
            up.bench.state.upgrade_record = Some(
                toml::to_string(&Record {
                    mark: MARK.trim().into(),
                    done: PARTS[..=stop].iter().map(|part| part.to_string()).collect(),
                    schema_before: Some(38),
                    ..Record::default()
                })
                .unwrap(),
            );
            assert!(up.finish().unwrap(), "stopped after {}", PARTS[stop]);
            let lines = up.lines();
            for (part, command) in of_part {
                let ran = lines.iter().any(|line| line.contains(command));
                assert_eq!(ran, part > stop, "{command} after {}", PARTS[stop]);
            }
            let ran = up.ran.borrow();
            assert_eq!(ran.contains(&"rehearsal"), REHEARSAL > stop);
            assert_eq!(ran.contains(&"kit"), KIT > stop);
            drop(ran);
            assert!(!up.bench.said().contains("upgrading to 2.5.0"));
            assert!(up.removed_the_mark());
        }
    }

    /// #502 and the ledger's U21.
    #[test]
    fn a_value_the_host_has_is_named_and_asked_about_before_it_is_changed() {
        let has = "TAPECTL_BACKUP_KEEP=30\nTAPECTL_TAPE_NICE=-5\nMINE=1\n";
        let file = "/etc/default/tapectl";
        // A no keeps the host's, and the rest is still written.
        let mut up = Upgrade::new();
        up.bench.host.with_file(file, has);
        up.bench.flags.backup_keep = Some(7);
        up.bench.input = "\nn\ny\n".into();
        assert!(up.finish().unwrap());
        let text = up.bench.host.read(file.as_ref()).unwrap();
        assert!(text.contains("TAPECTL_BACKUP_KEEP=30\n"), "{text}");
        assert!(text.contains("MINE=1\n"), "{text}");
        assert!(text.contains("TAPECTL_BACKUP_DIR=/var/backups/tapectl\n"));
        let said = up.bench.said();
        assert!(
            said.contains("TAPECTL_BACKUP_KEEP: \"30\" to \"7\""),
            "{said}"
        );
        // The host's own priority is the poll's.
        let poll = up
            .bench
            .host
            .read("/etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf".as_ref())
            .unwrap();
        assert!(poll.contains("Nice=-5\n"), "{poll}");

        // A yes changes it.
        let mut up = Upgrade::new();
        up.bench.host.with_file(file, has);
        up.bench.flags.backup_keep = Some(7);
        up.bench.input = "\ny\ny\n".into();
        assert!(up.finish().unwrap());
        let text = up.bench.host.read(file.as_ref()).unwrap();
        assert!(text.contains("TAPECTL_BACKUP_KEEP=7\n"), "{text}");
    }

    #[test]
    fn a_backup_folder_the_service_user_cannot_write_is_refused_before_any_change() {
        let mut up = Upgrade::new();
        up.bench.flags.backup_dir = Some("/srv/copies".into());
        up.bench.host.script_service(
            &["setup-service", "probe-dir", "/srv/copies"],
            Output::ok(r#"{"is":"missing","first_missing":"/srv/copies"}"#),
        );
        assert_eq!(
            up.refusal().1,
            UpgradeRefusal::BackupFolder {
                dir: "/srv/copies".into()
            }
        );
        assert!(up.bench.host.installed().is_empty());
    }

    #[test]
    fn yes_goes_on_past_the_notes_and_stops_when_they_are_not_there() {
        let mut up = Upgrade::new();
        up.bench = up.bench.yes();
        assert!(up.finish().unwrap());
        assert!(up.removed_the_mark());

        let mut up = Upgrade::new();
        up.bench = up.bench.yes();
        let places = SystemPlaces::host();
        let mut host = FakeHost::new(places.clone());
        host.script_look(&["ls", NOTES_DIR], Output::exited(2, ""));
        up.bench.host = host;
        assert_eq!(
            up.refusal(),
            (
                1,
                UpgradeRefusal::NotesMissing {
                    version: "2.6.0".into(),
                    file: notes_file(&places, "2.6.0"),
                }
            )
        );
    }

    #[test]
    fn a_no_at_the_notes_stops_there() {
        let mut up = Upgrade::new();
        up.bench.input = "n\n".into();
        assert_eq!(up.refusal(), (1, UpgradeRefusal::NotesFirst));
        assert!(up.lines().is_empty());
    }

    /// The ledger's row 70: another build's kit of this version is made
    /// again, unasked, and one that stays wrong is refused.
    #[test]
    fn a_kit_of_another_build_is_made_again() {
        let mut up = Upgrade::new();
        up.kit_is_there = true;
        assert!(up.finish().unwrap());
        assert_eq!(*up.ran.borrow(), ["rehearsal"], "the kit is this build's");

        let remade = |up: &Upgrade| {
            let line = format!("{SERVICE} {}", REMAKE.join(" "));
            up.lines().iter().filter(|l| **l == line).count()
        };
        assert_eq!(remade(&up), 0);

        let mut up = Upgrade::with_kits(&["bbbb", SHA]);
        up.kit_is_there = true;
        assert!(up.finish().unwrap());
        assert_eq!(remade(&up), 1);
        assert!(up.removed_the_mark());

        // Its program is not in it, and is not after it was made again.
        let mut up = Upgrade::new();
        up.kit_is_there = true;
        up.bench.host.remove(CARRIED.as_ref());
        let (part, refusal) = up.refusal();
        assert_eq!(part, 6);
        assert!(matches!(refusal, UpgradeRefusal::KitNotThisProgram { .. }));
        assert_eq!(remade(&up), 1);

        let mut up = Upgrade::new();
        up.kit_is_there = true;
        up.bench.host.with_file(
            "/var/cache/tapectl/heir-kit/COVER.txt",
            "      sha256  bbbb\n",
        );
        let (part, refusal) = up.refusal();
        assert_eq!(part, 6);
        assert!(matches!(refusal, UpgradeRefusal::KitNotThisProgram { .. }));
        assert_eq!(remade(&up), 1);
        assert!(!up.removed_the_mark());
        // Its owner is never changed (G21).
        assert!(!up.lines().iter().any(|line| line.contains("chown")));
    }

    #[test]
    fn the_escrow_secret_is_asked_for_before_anything_else() {
        let mut up = Upgrade::new();
        up.bench.state.escrow_not_confirmed = true;
        assert!(up.finish().unwrap());
        assert_eq!(up.ran.borrow()[0], "keys");
    }

    #[test]
    fn a_host_that_never_had_an_archive_loses_the_mark_and_goes_on() {
        let bare = ArchiveState {
            upgrade_pending: Some(MARK.into()),
            ..ArchiveState::default()
        };
        for typed in ["y\n", "n\n"] {
            let mut up = Upgrade::new();
            up.bench.state = bare.clone();
            up.bench.input = typed.into();
            if typed == "y\n" {
                assert!(!up.finish().unwrap());
                assert_eq!(up.lines(), ["sudo rm -f /etc/tapectl/upgrade-pending"]);
            } else {
                assert!(matches!(up.refusal().1, UpgradeRefusal::NoCatalog { .. }));
                assert!(up.lines().is_empty());
            }
        }
        // With a config, an empty folder may be an unmounted one: --yes
        // does not decide that.
        let mut up = Upgrade::new();
        up.bench = up.bench.yes();
        up.bench.state = found(CatalogState::Absent);
        assert!(matches!(up.refusal().1, UpgradeRefusal::NoCatalog { .. }));
        assert!(up.lines().is_empty());
    }

    #[test]
    fn an_archive_out_of_reach_is_refused_and_the_mark_stays() {
        let refusal = |change: fn(&mut ArchiveState)| {
            let mut up = Upgrade::new();
            change(&mut up.bench.state);
            let (_, refusal) = up.refusal();
            assert!(up.lines().is_empty());
            refusal
        };
        assert_eq!(
            refusal(|s| s.state_dir_exists = false),
            UpgradeRefusal::StateMissing {
                state: "/var/lib/tapectl".into()
            }
        );
        assert!(matches!(
            refusal(|s| s.catalog = CatalogState::Unreadable { why: "x".into() }),
            UpgradeRefusal::CatalogUnreadable { .. }
        ));
        let newer = refusal(|s| {
            s.catalog = CatalogState::Newer {
                schema: 42,
                latest: 40,
            }
        });
        assert!(newer
            .to_string()
            .contains("tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-40"));
        printed_commands_parse(&newer.to_string());
        assert_eq!(
            refusal(|s| s.upgrade_pending = Some("2.6.0 2.7.0 2026-12-28T01:00:00Z\n".into())),
            UpgradeRefusal::AnotherVersion {
                to: "2.7.0".into(),
                running: "2.6.0".into(),
                program: "/usr/bin/tapectl".into()
            }
        );
    }

    /// The way back is finished as an upgrade is, with no notes and no way
    /// back of its own.
    #[test]
    fn an_older_release_put_back_is_finished_too() {
        let mut up = Upgrade::new();
        up.bench.state = found(CatalogState::Current { schema: 40 });
        up.bench.state.upgrade_pending = Some("2.7.0 2.6.0 2026-12-28T01:00:00Z\n".into());
        up.bench.input = "y\n".into();
        assert!(up.finish().unwrap());
        assert!(up.removed_the_mark());
        let said = up.bench.said();
        assert!(said.contains("went back from 2.7.0 to 2.6.0"), "{said}");
        assert!(!said.contains("upgrading to"), "{said}");
        assert!(!said.contains("apt install"), "{said}");
    }

    #[test]
    fn a_mark_that_cannot_be_read_shows_this_releases_notes_and_no_way_back() {
        let mut up = Upgrade::new();
        up.bench.state.upgrade_pending = Some(String::new());
        assert!(up.finish().unwrap());
        let said = up.bench.said();
        assert!(said.contains("the version before is not known"), "{said}");
        assert!(!said.contains("apt install"), "{said}");
    }

    #[test]
    fn a_timer_that_was_disabled_is_not_started_and_no_timers_starts_none() {
        let mut up = Upgrade::new();
        up.bench.flags.no_timers = true;
        assert!(up.finish().unwrap());
        assert!(up.removed_the_mark());
        assert!(!up.lines().iter().any(|l| l.contains("systemctl start")));
        assert!(!up.bench.host.calls().iter().any(
            |call| matches!(call, Call::Root { argv, .. } if argv.contains(&"enable".into()))
        ));
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(version("2.10.0") > version("2.9.1"));
        assert_eq!(version("2.6.1-1~deb13"), Some((2, 6, 1)));
        assert_eq!(version("2.6"), None);
        assert_eq!(version("README"), None);
    }

    // ── Through the driver ───────────────────────────────────────────────

    /// A whole run of `setup --system` over `up`'s host.
    fn a_run(up: &mut Upgrade) -> Result<(), SetupError> {
        let steps: Vec<Box<dyn Step>> = ["keys", "kit", "rehearsal"]
            .into_iter()
            .map(|name| {
                Box::new(Named {
                    name,
                    done: false,
                    ran: up.ran.clone(),
                }) as Box<dyn Step>
            })
            .collect();
        let bench = &mut up.bench;
        super::super::run_these(
            &steps,
            &bench.flags,
            super::super::Invocation {
                arguments: &["setup".to_string(), "--system".to_string()],
                cwd: Path::new("/home/op"),
                home_source: &crate::startup::HomeSource::Default,
                build: "2.6.0 (test)",
                version: "2.6.0",
            },
            &SystemPlaces::host(),
            &bench.facts,
            bench.mode,
            &mut bench.host,
            &bench.transcript,
            &mut bench.input.as_bytes(),
        )
    }

    #[test]
    fn a_run_with_the_mark_finishes_the_upgrade_and_runs_no_step_of_its_own() {
        let mut up = Upgrade::new();
        a_run(&mut up).unwrap();
        assert!(up.removed_the_mark());
        assert_eq!(*up.ran.borrow(), ["rehearsal", "kit"]);
        let said = up.bench.said();
        assert!(said.contains("part 9 of 9"), "{said}");
        assert!(!said.contains("step 1 of"), "{said}");
    }

    /// The ledger's U21 and U7: a value or a config this release refuses
    /// stops the run before anything of root's, and the notes are named.
    #[test]
    fn a_refused_value_or_config_stops_before_any_change_with_the_notes_named() {
        let mark = "/etc/tapectl/upgrade-pending";
        let nothing_of_roots = |up: &Upgrade| {
            assert!(!up
                .bench
                .host
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Root { .. } | Call::RootInstall { .. })));
            let said = up.bench.said();
            assert!(said.contains("releases/2.6.0.md"), "{said}");
        };
        let mut up = Upgrade::new();
        up.bench
            .host
            .with_stat(mark, FileStat::file(990, 989, 0o644));
        up.bench.flags.tape_nice = Some("99".into());
        assert!(matches!(a_run(&mut up), Err(SetupError::Answers(_))));
        nothing_of_roots(&up);

        let mut up = Upgrade::new();
        let mut host = Bench::new().host;
        host.set_transcript(up.bench.transcript.clone());
        host.with_stat(mark, FileStat::file(990, 989, 0o644));
        let mut state = found(older());
        state.config = ConfigState::DoesNotLoad {
            why: "unknown key".into(),
        };
        host.script_service(&STATE_ARGS, Output::ok(state.to_json()));
        up.bench.host = host;
        assert!(matches!(
            a_run(&mut up),
            Err(SetupError::ConfigDoesNotLoad { .. })
        ));
        nothing_of_roots(&up);
    }
}
