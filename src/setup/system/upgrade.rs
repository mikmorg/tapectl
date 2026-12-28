//! The finish of an upgrade by package (`docs/design/v2.6-install-plan.md`
//! 7.1): what `setup --system` does, before any of its thirteen steps, on a
//! host with `/etc/tapectl/upgrade-pending`.
//!
//! **Side: the operator's process.**
//!
//! The package's `preinst` leaves the mark, one line: the version upgraded
//! from, the one upgraded to, the time. While it is there no scheduled job
//! runs. The finish has nine parts ([`PARTS`]), shown and numbered as steps
//! are; what each did is kept in `<state>/upgrade-<version>` ([`Record`],
//! written by the service user: [`RECORD_ARGS`]), so a run that stopped is
//! gone on with by running setup again. A record counts only for the mark it
//! was begun under.
//!
//! Everything that could refuse (a value, the backup folder) is asked
//! before the first change, and every root line is shown before one yes.
//!
//! The mark goes last, and never on a failure: a run that stops leaves the
//! jobs off, and `status` says so. A rehearsal nobody ran does not
//! keep it there (the ledger's G15): the record says "no rehearsal", and
//! `status` says it is owed.
//!
//! The way back is printed before the mark goes, since no later run prints it,
//! and also where this release's config rules or its change of the catalog's
//! schema stop the run: there it is one of the two things to do.
//!
//! **A run that finishes an upgrade ends there.** The thirteen steps are the
//! next run's; the last line says so.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::answers::{defaults_value, recorded_answers, AnswersError, Source};
use super::host::{display_line, Host};
use super::host_files::{defaults_with, unit_dropin, Change, PollPriority};
use super::places::{SystemPlaces, Unit};
use super::service::{kept_schema_copy_file, DirProbe};
use super::state::{
    schema_copy_file, upgrade_record_file, ArchiveState, CatalogState, ConfigState,
};
use super::steps::check::{config_check, db_fsck, shown, CheckRefusal};
use super::steps::next::setup_again;
use super::steps::timers::{survey, TimerState};
use super::transcript::Transcript;
use super::values::TapePriority;
use super::{Cx, ServiceSide, SetupError, Step, StepError, StepState, STATE_ARGS};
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
    "upgrade-way-back",
    "upgrade-timers",
];

/// The service user's command that writes its stdin as the record
/// ([`super::service::upgrade_record_write`]).
pub const RECORD_ARGS: [&str; 2] = ["setup-service", "upgrade-record"];

/// The service user's command that puts the catalog's copy from before the
/// schema change into the backup folder too; the schema and the folder follow
/// ([`super::service::keep_schema_copy`]).
pub const KEEP_COPY_ARGS: [&str; 2] = ["setup-service", "keep-schema-copy"];

/// The 2.x releases before this one. A release whose notes are not on the
/// host is named by this list: the folder alone cannot say what it lacks.
const RELEASES: [&str; 7] = [
    "2.0.0", "2.1.0", "2.1.1", "2.2.0", "2.3.0", "2.4.0", "2.5.0",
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
         `tapectl-op db import {copy}`{where_it_is}. Or install the newer package again"
    )]
    CatalogNewer {
        /// The catalog's schema.
        schema: i64,
        /// This program's.
        latest: i64,
        /// The copy, or `BACKUP` where none is beside the catalog.
        copy: String,
        /// Where a `BACKUP` is; empty when the copy is named.
        where_it_is: String,
    },

    /// The notes of a release in between are not on the host, and no one is
    /// asked.
    #[error(
        "these release notes are not on this host: {}. Read them on the release page, then run \
         this without --yes and say so",
        joined(files)
    )]
    NotesMissing {
        /// Where the package has them.
        files: Vec<PathBuf>,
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

    /// A backup folder the service user cannot write, or that is not there.
    #[error(
        "the service user cannot write the backup folder {dir}. If its filesystem is not mounted, \
         mount it. Else make it the service user's (`sudo install -d -m 0700 -o tapectl -g \
         tapectl {dir}`), or name another with --backup-dir"
    )]
    BackupFolder {
        /// The folder.
        dir: String,
    },

    /// The new program could not change the catalog's schema.
    #[error(
        "this program could not change the catalog from schema {schema} to {latest}, and left it \
         as it was (why is above). Put that right, or go back as the lines above say"
    )]
    NotMigrated {
        /// The schema the catalog has.
        schema: i64,
        /// This program's.
        latest: i64,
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

    /// The record of what is done was not written.
    #[error(
        "{} was not written (exit status {status}; why is above), so the next run would not know \
         what this one did",
        file.display()
    )]
    RecordNotWritten {
        /// The record.
        file: PathBuf,
        /// The exit status.
        status: i32,
    },

    /// The copy from before the schema change did not get to the backup
    /// folder.
    #[error(
        "the catalog's copy from before the upgrade, {}, was not copied into {dir} (exit status \
         {status}; why is above). See that the folder is there, is the service user's and has \
         room",
        copy.display()
    )]
    CopyNotKept {
        /// The copy beside the catalog.
        copy: PathBuf,
        /// The backup folder.
        dir: String,
        /// The exit status.
        status: i32,
    },

    /// Another command held the catalog, so nothing was backed up.
    #[error(
        "no copy of the catalog was written into {dir}: another tapectl command holds the \
         catalog. Wait for that command to end"
    )]
    BackupBusy {
        /// The backup folder.
        dir: String,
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

fn joined(files: &[PathBuf]) -> String {
    let files: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    files.join(", ")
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
    /// When the first upgrade of those not finished since `from` was
    /// installed, in seconds since 1970.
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

    /// The version to go back to, when there is one to name.
    fn way_back_to(&self) -> Option<String> {
        let from = self.from.filter(|_| !self.is_a_way_back())?;
        Some(spelled(from))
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
    /// Where the copy from before the schema change is a second time: the
    /// backup folder.
    kept_copy: Option<String>,
    /// Whether a catalog copy was written.
    backup: Option<String>,
    /// When everything but the mark's removal was done, UTC.
    finished: Option<String>,
}

impl Record {
    /// The record `text`, when it was begun under `mark`.
    fn of(text: Option<&str>, mark: &str) -> Option<Record> {
        toml::from_str::<Record>(text?)
            .ok()
            .filter(|record| record.mark == mark.trim())
    }
}

/// Finish the upgrade this host is in the middle of. `true`: there was one,
/// and the run ends here; `false`: there is none, and the steps run.
pub(super) fn finish(steps: &[Box<dyn Step>], cx: &mut Cx) -> Result<bool, SetupError> {
    // Not ready: the mark is not known, and step 1 comes first. No later
    // step starts a job while the mark is there.
    if cx.service_side != ServiceSide::Ready {
        if !matches!(cx.host.stat(&cx.places.upgrade_pending()), Ok(None)) {
            cx.say(
                "note: whether an upgrade is to be finished here is not known until step 1 has \
                 run. If one is, that comes before the other steps",
            );
        }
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
    let record = Record::of(cx.state.upgrade_record.as_deref(), &text).unwrap_or_else(|| Record {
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
/// notes are about, and with a config it refuses the way back is printed.
/// Changes nothing.
pub(super) fn name_the_notes(
    host: &mut dyn Host,
    places: &SystemPlaces,
    transcript: &Transcript,
    running: &str,
    error: &SetupError,
) {
    let config_refused = matches!(error, SetupError::ConfigDoesNotLoad { .. });
    let answer_refused = matches!(error, SetupError::Answers(e)
        if !matches!(e, AnswersError::RecordedAnswersNotGiven { .. }));
    if !(config_refused || answer_refused)
        || !matches!(host.stat(&places.upgrade_pending()), Ok(Some(_)))
    {
        return;
    }
    transcript.say(&format!(
        "note: the upgrade to {running} is not finished. What {running} asks of a host is in its \
         notes, under \"Upgrading\": {}",
        notes_file(places, running).display()
    ));
    if !config_refused {
        return;
    }
    // The document says what there is to go back to, whatever the config is.
    let Some(state) = look_again(host) else {
        return;
    };
    let text = state.upgrade_pending.clone().unwrap_or_default();
    let mark = Mark::read(&text);
    let Some(from) = mark.way_back_to() else {
        return;
    };
    let dir = state.paths.as_ref().and_then(|paths| paths.state.clone());
    let dir = dir.unwrap_or_else(|| places.default_state_dir());
    let record = Record::of(state.upgrade_record.as_deref(), &text).unwrap_or_default();
    let mut again = vec!["tapectl".to_string(), "setup".into(), "--system".into()];
    let defaults = host.read(&places.defaults_file());
    if let Some(file) = defaults.as_deref().and_then(recorded_answers) {
        again.extend(["--answers".to_string(), file]);
    }
    let change = SchemaChange::of(&mark, &record, Some(&state), &dir);
    for line in way_back(host, places, &from, &change, &display_line(&again)) {
        transcript.say(&line);
    }
}

/// The service user's document once more, a config that does not load
/// included; `None` when it cannot be had.
fn look_again(host: &mut dyn Host) -> Option<ArchiveState> {
    let out = host.service(&STATE_ARGS).ok().filter(|out| out.success())?;
    ArchiveState::from_json(&out.stdout).ok()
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
            let there = cx.state.schema_copies.iter().any(|c| c.schema == latest);
            let (copy, where_it_is) = if there {
                (shown_path(&schema_copy_file(&state, latest)), String::new())
            } else {
                (
                    "BACKUP".to_string(),
                    format!(
                        " (the newest daily copy from before it, in {})",
                        cx.answers.backup_dir.value
                    ),
                )
            };
            return Err(StepError::refused(UpgradeRefusal::CatalogNewer {
                schema,
                latest,
                copy,
                where_it_is,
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

/// A path as a shell takes it.
fn shown_path(path: &Path) -> String {
    display_line(&[path.display().to_string()])
}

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
    }
    if let Some(change) = changes.iter().find(|c| c.key == "TAPECTL_BACKUP_DIR") {
        say_what_the_backup_folder_costs(cx, change)?;
    }
    if !replaced.is_empty() && !cx.confirm("Change them? A no keeps what the host has", true)? {
        values.retain(|(key, _, _)| !replaced.iter().any(|change| change.key == *key));
        (text, changes) = made(&values);
    }

    let value = |key: &str| defaults_value(&text, key).unwrap_or_default();
    let backup_dir = value("TAPECTL_BACKUP_DIR");
    if cx.mode != Mode::DryRun {
        // Asked whether it changes or not: `db backup` takes a folder that is
        // not there for the name of a file.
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

/// What step 3 says of a backup folder that is new or changed (#502, the
/// ledger's G3): the copies in the old one are not pruned any more, and one on
/// the state folder's disk is lost with it. Asks nothing.
fn say_what_the_backup_folder_costs(cx: &mut Cx, change: &Change) -> Result<(), StepError> {
    let new = &change.new;
    if let Some(old) = change.old.as_deref().filter(|old| !old.is_empty()) {
        cx.say(&format!(
            "  The daily copies go to {new} from now on. The old ones stay in {old}, and nothing \
             deletes the oldest of them any more."
        ));
    }
    let state = state_dir(cx);
    if let Some(shared) = shared_by(cx, &state, Path::new(new))? {
        cx.say(&format!(
            "  warning: the backup folder {new} is on the same {shared} as the state folder {}: \
             when that is lost, the catalog and its copies are lost together.",
            state.display()
        ));
    }
    Ok(())
}

/// "filesystem" or "disk (NAME)", when `a` and `b` are on one. Told from the
/// whole mount table, as this account may not be able to reach either.
fn shared_by(cx: &mut Cx, a: &Path, b: &Path) -> Result<Option<String>, StepError> {
    const FINDMNT: [&str; 5] = ["findmnt", "-n", "-r", "-o", "TARGET,SOURCE,MAJ:MIN"];
    let table = cx.host.look(&FINDMNT)?;
    // The deepest mount above a folder, and of several at one place the
    // last, which hides the others.
    let mount = |dir: &Path| {
        let lines = table.stdout.lines();
        let mounts = lines.filter_map(|line| {
            let words: Vec<&str> = line.split(' ').collect();
            let [target, source, device] = words[..] else {
                return None;
            };
            Some((Path::new(target), source, device))
        });
        mounts
            .filter(|(target, _, _)| dir.starts_with(target))
            .max_by_key(|(target, _, _)| target.components().count())
    };
    let (Some((_, source_a, device_a)), Some((_, source_b, device_b))) = (mount(a), mount(b))
    else {
        return Err(StepError::CommandFailed {
            line: FINDMNT.join(" "),
            status: table.status,
        });
    };
    if device_a == device_b {
        return Ok(Some("filesystem".to_string()));
    }
    let disks = disks_under(cx, source_a)?;
    let mut others = disks_under(cx, source_b)?.into_iter();
    let one = others.find(|disk| disks.contains(disk));
    Ok(one.map(|disk| format!("disk ({disk})")))
}

/// The disks under a mount's source, by name; none for what is no device.
fn disks_under(cx: &mut Cx, source: &str) -> Result<Vec<String>, StepError> {
    // btrfs puts the subvolume in brackets behind the device.
    let device = source.split('[').next().unwrap_or_default();
    if !device.starts_with("/dev/") {
        return Ok(Vec::new());
    }
    let argv = ["lsblk", "-s", "-n", "-r", "-o", "NAME,TYPE", device];
    let out = cx.host.look(&argv)?;
    let disks = out
        .stdout
        .lines()
        .filter_map(|line| line.strip_suffix(" disk"));
    Ok(disks.map(str::to_string).collect())
}

/// What the new program did to the catalog's schema, as far as going back
/// needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SchemaChange {
    /// Nothing.
    None,
    /// It changed it, or may have.
    Changed {
        /// The copy from before, where one is.
        copy: Option<PathBuf>,
        /// Whether it is known that it did.
        known: bool,
    },
}

/// The schema before the upgrade: what the record says, else that of the
/// oldest copy written since the mark, which is this upgrade's though another
/// command than this run's was the first to open the catalog.
fn schema_before(mark: &Mark, record: &Record, state: &ArchiveState) -> Option<i64> {
    let since = |at: i64| {
        let copies = state.schema_copies.iter();
        copies
            .filter(|copy| copy.written_at >= at)
            .map(|copy| copy.schema)
            .min()
    };
    let by_a_copy = || mark.at.filter(|_| !mark.is_a_way_back()).and_then(since);
    record.schema_before.or_else(by_a_copy)
}

impl SchemaChange {
    /// From the archive as it is now; `None`: it could not be looked at.
    fn of(mark: &Mark, record: &Record, state: Option<&ArchiveState>, dir: &Path) -> SchemaChange {
        let before = match state {
            Some(state) => schema_before(mark, record, state),
            None => record.schema_before,
        };
        let now = state.and_then(|state| match state.catalog {
            CatalogState::Current { schema }
            | CatalogState::Older { schema, .. }
            | CatalogState::Newer { schema, .. } => Some(schema),
            CatalogState::Absent | CatalogState::Unreadable { .. } => None,
        });
        match (before, now) {
            (None, Some(_)) => SchemaChange::None,
            (Some(before), Some(now)) if before == now => SchemaChange::None,
            (before, now) => SchemaChange::Changed {
                copy: before.and_then(|before| {
                    let there = |copy: &super::state::SchemaCopy| copy.schema == before;
                    let beside = state.is_none_or(|s| s.schema_copies.iter().any(there));
                    let kept = record.kept_copy.clone().map(PathBuf::from);
                    beside.then(|| schema_copy_file(dir, before)).or(kept)
                }),
                known: before.is_some() && now.is_some(),
            },
        }
    }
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
            Self::way_back,
            Self::start_timers,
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
        let out = cx.host.service_input(&RECORD_ARGS, &text)?;
        if !out.success() {
            return Err(StepError::refused(UpgradeRefusal::RecordNotWritten {
                file: self.record_file(cx),
                status: out.status,
            }));
        }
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
            .chain(RELEASES.into_iter().filter_map(version))
            .chain(to)
            .filter(|v| match self.mark.from {
                Some(from) => *v > from && Some(*v) <= to,
                None => Some(*v) == to,
            })
            .collect();
        between.sort();
        between.dedup();
        if self.mark.from.is_none() {
            cx.say(&format!(
                "  the version before is not known: read the notes of each release after yours, \
                 in {dir}"
            ));
        }
        let mut missing = Vec::new();
        for release in between {
            let name = spelled(release);
            let file = notes_file(&cx.places, &name);
            let Some(text) = cx.host.read(&file) else {
                cx.say(&format!(
                    "  the notes of {name} are not at {}: read them on the release page",
                    file.display()
                ));
                missing.push(file);
                continue;
            };
            if cx.mode == Mode::DryRun {
                would(
                    cx,
                    &[format!(
                        "show the upgrading notes of {name} ({})",
                        file.display()
                    )],
                );
                continue;
            }
            match upgrading_section(&text) {
                Some(section) => {
                    cx.say(&format!("  upgrading to {name} ({}):", file.display()));
                    for line in section {
                        cx.say(&format!("    {line}"));
                    }
                }
                None => cx.say(&format!(
                    "  {name}: its notes have no part about upgrading. Read them whole: {}",
                    file.display()
                )),
            }
        }
        match (cx.mode, missing.is_empty()) {
            (Mode::DryRun, _) => return Ok(()),
            (Mode::Yes, true) => cx.say("  --yes goes on. Do what they ask of you"),
            (Mode::Yes, false) => {
                return Err(StepError::refused(UpgradeRefusal::NotesMissing {
                    files: missing,
                }))
            }
            (Mode::Ask, true) => {
                if !cx.confirm("Is what they ask of you done? Enter goes on", true)? {
                    return Err(StepError::refused(UpgradeRefusal::NotesFirst));
                }
            }
            (Mode::Ask, false) => {
                if !cx.confirm("Have you read them all, and done what they ask?", false)? {
                    return Err(StepError::refused(UpgradeRefusal::NotesFirst));
                }
            }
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
        let mut lines = self.file_lines(cx);
        lines.extend(self.last_lines(cx));
        cx.say(
            "Root is needed for these. The mark's removal and what is after it come only when the \
             rest went well:",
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
            // Kept before the open that changes it. An upgrade that was not
            // finished may have changed it once already.
            let earlier = schema_before(&self.mark, &self.record, &cx.state);
            self.record.schema_before = Some(earlier.map_or(*schema, |e| e.min(*schema)));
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

    /// Root's lines of part 9.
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
                    schema_copy_file(&state_dir(cx), *schema).display()
                ));
            }
            would(cx, &lines);
            return Ok(());
        }
        let Err(e) = self.open(cx) else {
            return self.done(FIRST_OPEN, cx);
        };
        let busy = matches!(e.refusal(), Some(CheckRefusal::Busy { .. }));
        let judged = matches!(e, StepError::Refused(_) | StepError::State(_));
        if let (Some(from), true) = (self.mark.way_back_to(), judged && !busy) {
            let state = look_again(cx.host);
            self.say_way_back(cx, &from, state.as_ref());
        }
        Err(e)
    }

    fn open(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        config_check(cx).inspect_err(|_| {
            cx.transcript.say(&format!(
                "  what {} asks of a config is in its notes: {}",
                cx.version,
                notes_file(&cx.places, &cx.version).display()
            ));
        })?;
        if let Err(e) = db_fsck(cx) {
            // Every open brings the schema up to this program's first: an
            // older one means that the open failed, and not the check.
            let opened = !matches!(
                e.refusal(),
                Some(CheckRefusal::CatalogBroken | CheckRefusal::Failed { .. })
            );
            return Err(match look_again(cx.host).map(|state| state.catalog) {
                Some(CatalogState::Older { schema, latest }) if !opened => {
                    StepError::refused(UpgradeRefusal::NotMigrated { schema, latest })
                }
                _ => e,
            });
        }
        cx.read_state()?;
        let schema = match &cx.state.catalog {
            CatalogState::Current { schema } => *schema,
            other => {
                return Err(StepError::refused(UpgradeRefusal::SchemaNotThisReleases {
                    found: format!("{other:?}"),
                }))
            }
        };
        self.record.schema_before = schema_before(&self.mark, &self.record, &cx.state);
        let before = self.record.schema_before;
        let state = state_dir(cx);
        let there = |copy: i64| cx.state.schema_copies.iter().any(|c| c.schema == copy);
        match before.filter(|before| *before != schema) {
            None => cx.say(&format!(
                "  the catalog's schema is {schema}, as before the upgrade"
            )),
            Some(before) if there(before) => cx.say(&format!(
                "  the catalog's schema is {schema} now. The copy from before, at schema \
                 {before}: {}",
                schema_copy_file(&state, before).display()
            )),
            Some(before) => cx.say(&format!(
                "  the catalog's schema is {schema} now, and no copy from before, at schema \
                 {before}, was found in {}: the way back needs one of the daily copies",
                state.display()
            )),
        }
        let copies = cx.state.schema_copies.iter();
        let earlier: Vec<String> = copies
            .filter(|copy| Some(copy.schema) != before)
            .map(|copy| schema_copy_file(&state, copy.schema).display().to_string())
            .collect();
        if !earlier.is_empty() {
            cx.say(&format!(
                "  other copies of the catalog, which setup never deletes: {}",
                earlier.join(", ")
            ));
        }
        Ok(())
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
            Some(record) => rehearsed(record),
            None => "no rehearsal".to_string(),
        });
        self.done_unless_dry(REHEARSAL, cx)
    }

    /// Part 6: the Heir Kit with the new program.
    fn kit(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        let archive = cx.state.archive.as_ref();
        if archive.is_some_and(|archive| !archive.escrow_key) {
            // `key escrow-kit` refuses: there is no one to seal a kit to.
            cx.say("  no Heir Kit to make: this archive has no escrow key");
            return self.done_unless_dry(KIT, cx);
        }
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
            // The command closes the kit's folder to the operators, and the
            // step opens it.
            run_step(self.steps, "kit", cx)?;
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
            let mut lines = Vec::new();
            if matches!(cx.state.catalog, CatalogState::Older { .. }) {
                lines.push(format!(
                    "put the catalog's copy from before the schema change there too: {}",
                    kept_schema_copy_file(Path::new(&dir), &cx.version).display()
                ));
            }
            lines.push(format!("run: {}", cx.host.service_line(&args)));
            would(cx, &lines);
            return Ok(());
        }
        self.keep_copy(cx, &dir)?;
        match shown(cx, &args)? {
            0 => cx.say(&format!("  a copy was written into {dir}")),
            EXIT_CATALOG_BUSY => {
                return Err(StepError::refused(UpgradeRefusal::BackupBusy { dir }))
            }
            status => {
                return Err(StepError::refused(UpgradeRefusal::BackupFailed {
                    dir,
                    status,
                }))
            }
        }
        self.record.backup = Some("written".to_string());
        self.done(BACKUP, cx)
    }

    /// The copy from before the schema change, in the backup folder too: the
    /// one beside the catalog is on its disk (the ledger's G2).
    fn keep_copy(&mut self, cx: &mut Cx, dir: &str) -> Result<(), StepError> {
        let there = |schema: &i64| cx.state.schema_copies.iter().any(|c| c.schema == *schema);
        let Some(schema) = self.record.schema_before.filter(there) else {
            return Ok(());
        };
        let text = schema.to_string();
        let args = [KEEP_COPY_ARGS[0], KEEP_COPY_ARGS[1], text.as_str(), dir];
        let out = cx.host.service(&args)?;
        if !out.success() {
            return Err(StepError::refused(UpgradeRefusal::CopyNotKept {
                copy: schema_copy_file(&state_dir(cx), schema),
                dir: dir.to_string(),
                status: out.status,
            }));
        }
        let kept = kept_schema_copy_file(Path::new(dir), &cx.version);
        let kept = kept.display().to_string();
        cx.say(&format!(
            "  the copy from before the schema change is there too: {kept}"
        ));
        self.record.kept_copy = Some(kept);
        Ok(())
    }

    /// Part 9: the mark goes, and the jobs run again.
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
        cx.say(&format!(
            "The upgrade to {} is finished. The setup's own steps were not run: `{}` checks them.",
            cx.version,
            setup_again(cx)
        ));
        Ok(())
    }

    /// Part 8: how to go back. Before the mark goes: with it gone no later
    /// run comes back here.
    fn way_back(&mut self, cx: &mut Cx) -> Result<(), StepError> {
        if cx.mode == Mode::DryRun {
            would(cx, &["print the way back for this host".to_string()]);
            return Ok(());
        }
        match self.mark.way_back_to() {
            Some(from) => {
                let state = cx.state.clone();
                self.say_way_back(cx, &from, Some(&state));
            }
            None => cx.say("  none to print: the version to go back to is not known"),
        }
        if let Some(passed) = &cx.state.rehearsal {
            // One that passed since an earlier run said there was none.
            self.record.rehearsal = Some(rehearsed(passed));
        }
        if self.record.rehearsal.as_deref() == Some("no rehearsal") {
            cx.say(
                "This build has NO green rehearsal on this host. `tapectl-op status` names the \
                 command: run it before the next production tape.",
            );
        }
        Ok(())
    }
}

impl Finish<'_> {
    /// Print how to go back to `from`, with the archive as `state` has it.
    fn say_way_back(&self, cx: &mut Cx, from: &str, state: Option<&ArchiveState>) {
        let change = SchemaChange::of(&self.mark, &self.record, state, &state_dir(cx));
        let again = setup_again(cx);
        for line in way_back(cx.host, &cx.places, from, &change, &again) {
            cx.say(&format!("  {line}"));
        }
    }
}

fn rehearsed(record: &super::state::RehearsalRecord) -> String {
    format!("passed at {} on {}", record.at, record.serial)
}

/// The lines that put the release before back (plan 7.1, "Rollback"), the
/// tarball's where that is what was installed.
fn way_back(
    host: &dyn Host,
    places: &SystemPlaces,
    from: &str,
    change: &SchemaChange,
    again: &str,
) -> Vec<String> {
    // Only install.sh keeps this list.
    let list = places.lib_dir().join("INSTALLED-FILES");
    let tarball = matches!(host.stat(&list), Ok(Some(_)));
    let (file, install) = if tarball {
        let name = format!("tapectl-{from}-x86_64-linux");
        let install = format!("tar -xzf {name}.tar.gz && sudo ./{name}/install.sh");
        (format!("{name}.tar.gz"), install)
    } else {
        let deb = format!("tapectl_{from}_amd64.deb");
        let install = format!("sudo apt install ./{deb}");
        (deb, install)
    };
    let mut lines = vec![
        format!("To go back to {from}, with {file} and {file}.sha256 from its release page:"),
        format!("    sha256sum -c {file}.sha256"),
        format!("    sudo touch {}", places.allow_downgrade().display()),
        format!("    {install}"),
    ];
    let import = |copy: &Option<PathBuf>| match copy {
        Some(copy) => format!("    tapectl-op db import {}", shown_path(copy)),
        None => "    tapectl-op db import BACKUP".to_string(),
    };
    let last = match change {
        SchemaChange::None => {
            "The catalog's schema did not change, so the catalog stays as it is".to_string()
        }
        SchemaChange::Changed { copy, known } => {
            if !known {
                lines.push(
                    "  this one only if the older program refuses the catalog, for it is not \
                     known whether its schema changed:"
                        .to_string(),
                );
            }
            lines.push(import(copy));
            let mut last = String::new();
            if copy.is_none() {
                last.push_str(
                    "BACKUP is the newest daily copy from before the upgrade: there is no copy \
                     beside the catalog. ",
                );
            }
            last.push_str(
                "The import loses what the catalog recorded after that copy, and the older \
                 program may refuse a tape this one wrote",
            );
            last
        }
    };
    lines.push("    tapectl-op db fsck".to_string());
    lines.push(format!("    {again}"));
    lines.push(last);
    lines
}

/// What about the kit is not the installed program's, if anything. Of a kit
/// this account cannot read, root looks at the sheet, which names the sha256
/// of the program the kit was made with.
fn kit_differs(cx: &mut Cx) -> Result<Option<String>, StepError> {
    let dir = cx.answers.kit_out.value.as_path().to_path_buf();
    let carried = dir.join(format!("tapectl-{}", cx.version));
    let not_in_it = format!("{} is not in it", carried.display());
    // Not there is known; out of this account's sight is not.
    if matches!(cx.host.stat(&carried), Ok(None)) {
        return Ok(Some(not_in_it));
    }
    let (carried, program) = (
        carried.display().to_string(),
        cx.places.program().display().to_string(),
    );
    let sheet = dir.join("COVER.txt");
    let other_sheet = "its COVER.txt does not name that program's sha256".to_string();
    let out = cx.host.look(&["sha256sum", &carried, &program])?;
    let sums: Vec<&str> = out
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    let cover = cx.host.read(&sheet);
    if let (true, [carried, installed], Some(cover)) = (out.success(), &sums[..], cover) {
        return Ok(if carried != installed {
            Some("its program has another sha256".to_string())
        } else {
            (!cover.contains(installed)).then_some(other_sheet)
        });
    }
    let there = ["ls", carried.as_str()];
    if !cx.host.root_look(&there, "the kit's program")?.success() {
        return Ok(Some(not_in_it));
    }
    let hash = ["sha256sum", program.as_str()];
    let out = cx.host.look(&hash)?;
    let (true, Some(installed)) = (out.success(), out.stdout.split_whitespace().next()) else {
        return Err(StepError::CommandFailed {
            line: hash.join(" "),
            status: out.status,
        });
    };
    let sheet = sheet.display().to_string();
    let cover = cx.host.root_look(&["cat", &sheet], "the kit's sheet")?;
    let names_it = cover.success() && cover.stdout.contains(installed);
    Ok((!names_it).then_some(other_sheet))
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
    use super::super::state::{RehearsalRecord, SchemaCopy};
    use super::super::steps::check::bench::{set_up, Bench};
    use super::super::steps::next::printed_commands_parse;
    use super::super::steps::timers::script_timers;
    use super::*;

    const MARK: &str = "2.4.0 2.6.0 2026-12-28T01:00:00Z\n";
    /// 2026-12-28T01:00:05Z, and a year earlier.
    const JUST_NOW: i64 = 1798419605;
    const LONG_AGO: i64 = 1766883605;
    const RECORD: &str = "/var/lib/tapectl/upgrade-2.6.0";
    const NOTES_DIR: &str = "/usr/share/doc/tapectl/releases";
    const KEEP: [&str; 4] = [
        "setup-service",
        "keep-schema-copy",
        "38",
        "/var/backups/tapectl",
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

    /// The archive once the new program has opened it: its schema changed,
    /// this upgrade's copy beside it and an earlier one's.
    fn opened() -> ArchiveState {
        let copy = |schema, written_at| SchemaCopy { schema, written_at };
        ArchiveState {
            schema_copies: vec![copy(31, LONG_AGO), copy(38, JUST_NOW)],
            ..found(CatalogState::Current { schema: 40 })
        }
    }

    /// The default backup folder, which is new to a host with no defaults
    /// file and so is asked about.
    fn script_backup_folder(host: &mut FakeHost) {
        host.script_service(
            &["setup-service", "probe-dir", "/var/backups/tapectl"],
            Output::ok(writable()),
        );
        script_disks(host);
    }

    /// The state folder is on `/`, the default backup folder and `/srv` on
    /// disks of their own, `/data` on another partition of the first disk.
    fn script_disks(host: &mut FakeHost) {
        host.script_look(
            &["findmnt", "-n", "-r", "-o", "TARGET,SOURCE,MAJ:MIN"],
            Output::ok(
                "/ /dev/vda1 254:1\n/data /dev/vda2[/sub] 254:2\n/srv /dev/sdb1 8:17\n\
                 /var/backups /dev/sdc1 8:33\n",
            ),
        );
        for (part, disk) in [
            ("vda1", "vda"),
            ("vda2", "vda"),
            ("sdb1", "sdb"),
            ("sdc1", "sdc"),
        ] {
            let device = format!("/dev/{part}");
            host.script_look(
                &["lsblk", "-s", "-n", "-r", "-o", "NAME,TYPE", &device],
                Output::ok(format!("{part} part\n{disk} disk\n")),
            );
        }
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
            bench.host = Upgrade::a_host(sums, &opened());
            bench.host.set_transcript(bench.transcript.clone());
            Upgrade {
                bench,
                kit_is_there: false,
                ran: Rc::default(),
            }
        }

        fn a_host(sums: &[&str], state: &ArchiveState) -> FakeHost {
            // The accounts and the places are the bench's; its answers are not.
            let mut host = Bench::new().host;
            Upgrade::script(&mut host, sums, state);
            host.script_root(&START, Output::ok(""));
            host
        }

        fn script(host: &mut FakeHost, sums: &[&str], state: &ArchiveState) {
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
            host.script_service(&KEEP, Output::ok("kept\n"));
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
            for sum in sums {
                script_sums(host, sum);
            }
            host.with_stat(CARRIED, FileStat::file(990, 989, 0o755));
            host.script_service(&REMAKE, Output::ok("kit written\n"));
            host.with_file(
                "/var/cache/tapectl/heir-kit/COVER.txt",
                format!("      sha256  {SHA}\n"),
            );
            host.script_service(&STATE_ARGS, Output::ok(state.to_json()));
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

        /// The same host, whose archive is `state` once it is asked again.
        fn host_answering(up: &Upgrade, state: &ArchiveState) -> FakeHost {
            let mut host = Upgrade::a_host(&[SHA], state);
            host.set_transcript(up.bench.transcript.clone());
            host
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

        /// The record as it was last written.
        fn record(&self) -> Record {
            let written = self.bench.host.calls().iter().rev();
            let mut written = written.filter_map(|call| match call {
                Call::ServiceInput { args, input } if *args == RECORD_ARGS => Some(input),
                _ => None,
            });
            toml::from_str(written.next().expect("a record was written")).unwrap()
        }

        /// What was run, but for the record's writes and what only asks
        /// (`setup-service state` and `probe-dir`).
        fn lines(&self) -> Vec<String> {
            let left_out = [RECORD_ARGS, STATE_ARGS, ["setup-service", "probe-dir"]]
                .map(|args| format!(" {}", args.join(" ")));
            self.bench
                .lines()
                .into_iter()
                .filter(|line| !left_out.iter().any(|args| line.contains(args)))
                .collect()
        }

        /// Whether anything was changed, the record included.
        fn changed_nothing(&self) -> bool {
            let calls = self.bench.host.calls();
            self.lines().is_empty()
                && !calls.iter().any(
                    |call| matches!(call, Call::ServiceInput { args, .. } if *args == RECORD_ARGS),
                )
        }

        fn removed_the_mark(&self) -> bool {
            self.lines().iter().any(|line| line.contains("rm -f"))
        }
    }

    const SERVICE: &str = "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml";

    /// Every line of a fresh finish, the record's writes left out.
    fn whole_run(service: &str, sudo: &str) -> Vec<String> {
        let mut expected = vec![
            format!("{service} config check"),
            format!("{service} db fsck"),
        ];
        for unit in ["audit", "backup", "drive-poll"] {
            let dir = format!("/etc/systemd/system/tapectl-{unit}.service.d");
            expected.push(format!("{sudo} install -d -m 0755 -o root -g root {dir}"));
            expected.push(format!(
                "{sudo} install -m 0644 -o root -g root <temporary file> {dir}/10-paths.conf"
            ));
        }
        expected.extend([
            format!("{sudo} install -m 0644 -o root -g root <temporary file> /etc/default/tapectl"),
            format!("{sudo} systemctl daemon-reload"),
            format!("{service} status"),
            format!("{service} audit"),
            format!("{service} report failed-stages"),
            format!("{service} {}", KEEP.join(" ")),
            format!("{service} db backup /var/backups/tapectl"),
            format!("{sudo} rm -f /etc/tapectl/upgrade-pending"),
            format!("{sudo} {}", START.join(" ")),
        ]);
        expected
    }

    /// The whole finish, in its order.
    #[test]
    fn the_nine_parts_run_in_order_and_the_mark_goes_last() {
        let mut up = Upgrade::new();
        assert!(up.finish().unwrap());
        assert_eq!(up.lines(), whole_run(SERVICE, "sudo"));
        assert_eq!(*up.ran.borrow(), ["rehearsal", "kit"]);

        let record = up.record();
        assert_eq!(record.mark, MARK.trim());
        assert_eq!(record.schema_before, Some(38));
        assert_eq!(record.rehearsal.as_deref(), Some("no rehearsal"));
        assert_eq!(record.backup.as_deref(), Some("written"));
        assert!(record.finished.is_some());
        assert_eq!(
            record.kept_copy.as_deref(),
            Some("/var/backups/tapectl/tapectl-pre-2.6.0.db")
        );

        let said = up.bench.said();
        for part in [
            "upgrading to 2.5.0",
            "    set a key\n",
            "2.6.0: its notes have no part about upgrading",
            "The copy from before, at schema 38: /var/lib/tapectl/tapectl.db.before-schema-38",
            "other copies of the catalog, which setup never deletes: \
             /var/lib/tapectl/tapectl.db.before-schema-31",
            "    1 violation\n",
            "a copy was written into /var/backups/tapectl",
            "    sudo touch /etc/tapectl/allow-downgrade\n",
            "    sudo apt install ./tapectl_2.4.0_amd64.deb\n",
            "    sha256sum -c tapectl_2.4.0_amd64.deb.sha256\n",
            "before the schema change is there too: /var/backups/tapectl/tapectl-pre-2.6.0.db",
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

    /// The fake takes any words, so the real command line is asked too.
    #[test]
    fn every_command_it_runs_is_one_the_command_line_takes() {
        let mut up = Upgrade::with_kits(&["bbbb", SHA]);
        assert!(up.finish().unwrap());
        let mut parsed = 0;
        for call in up.bench.host.calls() {
            if let Call::Service { args } = call {
                if args[0] != "setup-service" {
                    crate::cli::remedy_commands::assert_parses(&format!(
                        "tapectl {}",
                        args.join(" ")
                    ));
                    parsed += 1;
                }
            }
        }
        assert_eq!(parsed, 7);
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
        assert!(up.changed_nothing());
        assert!(up.bench.host.installed().is_empty());
        let said = up.bench.said();
        for line in [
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
        assert_eq!(up.bench.said(), "", "there is no mark to speak of");
        up.bench
            .host
            .with_stat("/etc/tapectl/upgrade-pending", FileStat::file(0, 0, 0o644));
        up.bench.mode = Mode::DryRun;
        assert!(!up.finish().unwrap());
        assert!(up
            .bench
            .said()
            .contains("is not known until step 1 has run"));
    }

    /// The fakes above stand in for steps that are there.
    #[test]
    fn the_steps_it_runs_are_among_the_thirteen() {
        let names: Vec<&str> = super::super::steps::all()
            .iter()
            .map(|s| s.name())
            .collect();
        for name in ["keys", "rehearsal", "kit"] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
    }

    #[test]
    fn a_record_that_is_not_written_stops_before_any_change() {
        let mut up = Upgrade::new();
        up.bench
            .host
            .script_service_input(&RECORD_ARGS, Output::exited(2, ""));
        let (_, refusal) = up.refusal();
        assert_eq!(
            refusal,
            UpgradeRefusal::RecordNotWritten {
                file: RECORD.into(),
                status: 2
            }
        );
        assert!(up.lines().is_empty());
    }

    #[test]
    fn a_rehearsal_that_passed_after_an_earlier_run_is_recorded_at_the_end() {
        let mut up = Upgrade::new();
        up.bench.input = "y\n".into();
        up.bench.state = opened();
        up.bench.state.rehearsal = Some(RehearsalRecord {
            at: "2026-12-28T02:00:00Z".into(),
            serial: "TEST01L6".into(),
            version: "2.6.0".into(),
            host: "h".into(),
        });
        up.bench.state.upgrade_record = Some(
            toml::to_string(&Record {
                mark: MARK.trim().into(),
                done: PARTS[..=BACKUP]
                    .iter()
                    .map(|part| part.to_string())
                    .collect(),
                schema_before: Some(38),
                rehearsal: Some("no rehearsal".into()),
                ..Record::default()
            })
            .unwrap(),
        );
        assert!(up.finish().unwrap());
        assert_eq!(
            up.record().rehearsal.as_deref(),
            Some("passed at 2026-12-28T02:00:00Z on TEST01L6")
        );
        assert!(!up.bench.said().contains("NO green rehearsal"));
    }

    /// With the mark gone no later run prints the way back, so it is printed
    /// before that, and what fails after it does not take it away.
    #[test]
    fn the_way_back_is_printed_though_the_timers_do_not_start() {
        let mut up = Upgrade::new();
        let mut host = Bench::new().host;
        Upgrade::script(&mut host, &[SHA], &opened());
        host.script_root(&START, Output::exited(1, ""));
        host.set_transcript(up.bench.transcript.clone());
        up.bench.host = host;
        assert!(matches!(
            up.finish().unwrap_err(),
            SetupError::Step {
                number: 9,
                source: StepError::CommandFailed { status: 1, .. },
                ..
            }
        ));
        assert!(up.removed_the_mark());
        let said = up.bench.said();
        for part in [
            "    sudo apt install ./tapectl_2.4.0_amd64.deb\n",
            "    tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38\n",
            "NO green rehearsal",
        ] {
            assert!(said.contains(part), "{part} in {said}");
        }
        assert!(!said.contains("is finished. The setup's own"), "{said}");
    }

    #[test]
    fn a_dry_run_says_each_part_and_changes_nothing() {
        let mut up = Upgrade::new();
        up.bench.mode = Mode::DryRun;
        assert!(up.finish().unwrap());
        assert!(up.changed_nothing(), "{:?}", up.lines());
        assert!(up.ran.borrow().is_empty());
        let said = up.bench.said();
        for part in [
            "part 9 of 9",
            "would: show the upgrading notes of 2.5.0 (",
            "would: show the upgrading notes of 2.6.0 (",
            "/var/backups/tapectl/tapectl-pre-2.6.0.db",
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
        again.bench.state = opened();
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
                format!("{SERVICE} {}", KEEP.join(" ")),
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
    fn a_backup_that_was_not_written_leaves_the_mark() {
        let dir = "/srv/copies";
        let keep = ["setup-service", "keep-schema-copy", "38", dir];
        let copies = |keeps: i32, backs_up: i32| {
            let mut up = Upgrade::new();
            up.bench.flags.backup_dir = Some(dir.into());
            let host = &mut up.bench.host;
            host.script_service(&["setup-service", "probe-dir", dir], Output::ok(writable()));
            host.script_service(&keep, Output::exited(keeps, ""));
            host.script_service(&["db", "backup", dir], Output::exited(backs_up, ""));
            let (part, refusal) = up.refusal();
            assert_eq!(part, 7);
            assert!(!up.removed_the_mark());
            let record = up.record();
            assert!(record.done.contains(&PARTS[KIT].to_string()));
            assert!(!record.done.contains(&PARTS[BACKUP].to_string()));
            assert_eq!(record.backup, None);
            refusal
        };
        assert_eq!(
            copies(0, 2),
            UpgradeRefusal::BackupFailed {
                dir: dir.into(),
                status: 2
            }
        );
        assert_eq!(
            copies(0, EXIT_CATALOG_BUSY),
            UpgradeRefusal::BackupBusy { dir: dir.into() }
        );
        assert_eq!(
            copies(2, 0),
            UpgradeRefusal::CopyNotKept {
                copy: "/var/lib/tapectl/tapectl.db.before-schema-38".into(),
                dir: dir.into(),
                status: 2
            }
        );
    }

    /// No schema change: no copy, and no import on the way back.
    #[test]
    fn a_catalog_whose_schema_stays_has_no_import_on_the_way_back() {
        let mut up = Upgrade::new();
        let current = ArchiveState {
            schema_copies: vec![SchemaCopy {
                schema: 31,
                written_at: LONG_AGO,
            }],
            ..found(CatalogState::Current { schema: 40 })
        };
        up.bench.state = current.clone();
        up.bench.host = Upgrade::host_answering(&up, &current);
        assert!(up.finish().unwrap());
        assert_eq!(up.record().schema_before, None);
        let said = up.bench.said();
        assert!(
            said.contains("schema is 40, as before the upgrade"),
            "{said}"
        );
        assert!(said.contains("sudo apt install ./tapectl_2.4.0"), "{said}");
        assert!(!said.contains("db import"), "{said}");
        assert!(!up.lines().iter().any(|l| l.contains("keep-schema-copy")));
    }

    /// Another command's open, before this run's, was the one that changed
    /// the schema: the copy it left since the mark tells.
    #[test]
    fn a_schema_changed_before_this_run_is_known_by_its_copy() {
        let mut up = Upgrade::new();
        up.bench.state = opened();
        assert!(up.finish().unwrap());
        assert_eq!(up.record().schema_before, Some(38));
        assert!(up
            .bench
            .said()
            .contains("tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38"));
    }

    /// An upgrade that was not finished changed the schema to 39, and this
    /// one changes it again: the way back is to the version of before both.
    #[test]
    fn a_schema_changed_twice_since_the_mark_goes_back_to_the_first() {
        let copies = |schemas: &[i64]| {
            schemas
                .iter()
                .map(|schema| SchemaCopy {
                    schema: *schema,
                    written_at: JUST_NOW,
                })
                .collect()
        };
        let mut up = Upgrade::new();
        up.bench.state = ArchiveState {
            schema_copies: copies(&[38]),
            ..found(CatalogState::Older {
                schema: 39,
                latest: 40,
            })
        };
        let after = ArchiveState {
            schema_copies: copies(&[38, 39]),
            ..found(CatalogState::Current { schema: 40 })
        };
        up.bench.host = Upgrade::host_answering(&up, &after);
        assert!(up.finish().unwrap());
        assert_eq!(up.record().schema_before, Some(38));
        let said = up.bench.said();
        assert!(
            said.contains(
                "    tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38\n"
            ),
            "{said}"
        );
        let keep = format!("{SERVICE} {}", KEEP.join(" "));
        assert!(up.lines().contains(&keep), "the older copy is kept too");
    }

    /// A copy that is not there is not named as the way back.
    #[test]
    fn the_way_back_names_no_copy_that_is_not_there() {
        let mut up = Upgrade::new();
        let gone = found(CatalogState::Current { schema: 40 });
        up.bench.host = Upgrade::host_answering(&up, &gone);
        assert!(up.finish().unwrap());
        let said = up.bench.said();
        assert!(said.contains("needs one of the daily copies"), "{said}");
        assert!(said.contains("    tapectl-op db import BACKUP\n"), "{said}");
        assert!(!said.contains("db import /var/lib"), "{said}");
        assert!(!up.lines().iter().any(|l| l.contains("keep-schema-copy")));
    }

    /// install.sh's hosts have no package to put back.
    #[test]
    fn a_host_the_tarball_was_installed_on_goes_back_with_the_tarball() {
        let mut up = Upgrade::new();
        up.bench.host.with_stat(
            "/usr/lib/tapectl/INSTALLED-FILES",
            FileStat::file(0, 0, 0o644),
        );
        assert!(up.finish().unwrap());
        let said = up.bench.said();
        assert!(
            said.contains("sudo ./tapectl-2.4.0-x86_64-linux/install.sh"),
            "{said}"
        );
        assert!(!said.contains("apt install"), "{said}");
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
        host.script_service(&STATE_ARGS, Output::ok(opened().to_json()));
        let error = SetupError::ConfigDoesNotLoad {
            config: "/etc/tapectl/config.toml".into(),
            why: "unknown key".into(),
        };
        let places = SystemPlaces::host();
        name_the_notes(&mut host, &places, &heard, "2.6.0", &error);
        assert!(heard.text().contains("releases/2.6.0.md"));
        assert!(heard.text().contains("sudo apt install ./tapectl_2.4.0"));
        assert!(heard
            .text()
            .contains("tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38"));
        // Not an upgrade: nothing is said.
        let quiet = Transcript::new();
        host.remove("/etc/tapectl/upgrade-pending".as_ref());
        name_the_notes(&mut host, &places, &quiet, "2.6.0", &error);
        assert_eq!(quiet.text(), "");

        // The same from `config check` itself.
        let mut up = Upgrade::new();
        up.bench.host = first_open_host(
            Output::exited(2, "config: INVALID\n"),
            Output::ok(""),
            found(older()),
        );
        up.bench.host.set_transcript(up.bench.transcript.clone());
        assert!(matches!(
            up.finish().unwrap_err(),
            SetupError::Step { number: 2, .. }
        ));
        let said = up.bench.said();
        assert!(said.contains("    config: INVALID\n"), "{said}");
        assert!(said.contains("asks of a config is in its notes"), "{said}");
        // Nothing opened the catalog, so nothing is to be imported.
        assert!(said.contains("sudo apt install ./tapectl_2.4.0"), "{said}");
        assert!(!said.contains("db import"), "{said}");
        assert!(!up.removed_the_mark());
        assert!(!up.lines().iter().any(|line| line.contains("fsck")));
        // What the schema was is kept before the open that may change it.
        assert_eq!(up.record().schema_before, Some(38));
    }

    #[test]
    fn a_first_open_that_leaves_an_older_schema_is_refused() {
        let mut up = Upgrade::new();
        up.bench.host = first_open_host(Output::ok(""), Output::ok(""), found(older()));
        let (part, refusal) = up.refusal();
        assert_eq!(part, 2);
        assert!(matches!(
            refusal,
            UpgradeRefusal::SchemaNotThisReleases { .. }
        ));
        assert!(up.bench.said().contains("To go back to 2.4.0"));
    }

    /// The first open cannot change the schema, or finds the catalog broken
    /// after it did: the way back is printed, with the import only where the
    /// schema did change. A busy catalog is no reason to go back.
    #[test]
    fn a_first_open_that_fails_prints_the_way_back() {
        let failing = |status: i32, after: ArchiveState| {
            let mut up = Upgrade::new();
            let mut host = first_open_host(Output::ok(""), Output::exited(status, ""), after);
            host.set_transcript(up.bench.transcript.clone());
            up.bench.host = host;
            let error = match up.finish().unwrap_err() {
                SetupError::Step {
                    number: 2, source, ..
                } => source,
                other => panic!("{other}"),
            };
            assert!(!up.removed_the_mark());
            assert!(!up.record().done.contains(&PARTS[FIRST_OPEN].to_string()));
            let said = up.bench.said();
            printed_commands_parse(&said);
            (error, said)
        };
        let (error, said) = failing(2, found(older()));
        assert_eq!(
            error.refusal(),
            Some(&UpgradeRefusal::NotMigrated {
                schema: 38,
                latest: 40
            })
        );
        assert!(said.contains("sudo apt install ./tapectl_2.4.0"), "{said}");
        assert!(!said.contains("db import"), "{said}");

        let (error, said) = failing(2, opened());
        assert_eq!(error.refusal(), Some(&CheckRefusal::CatalogBroken));
        let import = "tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-38";
        assert!(said.contains(import), "{said}");
        assert!(!said.contains("only if the older program"), "{said}");

        // It does not read any more: whether it changed is not known.
        let (_, said) = failing(
            2,
            ArchiveState {
                catalog: CatalogState::Unreadable { why: "x".into() },
                ..opened()
            },
        );
        assert!(said.contains(import), "{said}");
        assert!(said.contains("only if the older program"), "{said}");

        let (error, said) = failing(EXIT_CATALOG_BUSY, found(older()));
        assert!(matches!(error.refusal(), Some(CheckRefusal::Busy { .. })));
        assert!(!said.contains("To go back"), "{said}");
    }

    /// A host that answers up to the first open and no further, with no
    /// systemd.
    fn first_open_host(check: Output, fsck: Output, after: ArchiveState) -> FakeHost {
        // The accounts and the places are the bench's; its answers are not.
        let mut host = Bench::new().host;
        host.remove("/run/systemd/system".as_ref());
        script_backup_folder(&mut host);
        host.script_service(&["config", "check"], check);
        host.script_service(&["db", "fsck"], fsck);
        host.script_service(&STATE_ARGS, Output::ok(after.to_json()));
        host.script_look(&["ls", NOTES_DIR], Output::ok("2.6.0.md\n"));
        for version in ["2.5.0", "2.6.0"] {
            host.with_file(format!("{NOTES_DIR}/{version}.md"), "x\n");
        }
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

    /// #502 and the ledger's G3: what moving the backups costs is said before
    /// the question, and under --yes, which asks none.
    #[test]
    fn a_moved_backup_folder_says_what_that_costs() {
        const OLD: &str = "nothing deletes the oldest of them any more";
        const SHARED: &str = "is on the same";
        let moved = |to: &str, yes: bool| {
            let mut up = Upgrade::new();
            if yes {
                up.bench = up.bench.yes();
            } else {
                up.bench.input = "\nn\nn\n".into();
            }
            let host = &mut up.bench.host;
            host.with_file(
                "/etc/default/tapectl",
                "TAPECTL_BACKUP_DIR=/srv/copies\nTAPECTL_BACKUP_KEEP=30\n",
            );
            for dir in ["/srv/copies", to] {
                host.script_service(&["setup-service", "probe-dir", dir], Output::ok(writable()));
                host.script_service(&["db", "backup", dir], Output::ok(""));
                host.script_service(
                    &["setup-service", "keep-schema-copy", "38", dir],
                    Output::ok(""),
                );
            }
            up.bench.flags.backup_dir = Some(to.into());
            // Another value changes too, so there is a question each time.
            up.bench.flags.backup_keep = Some(7);
            assert_eq!(up.finish().is_ok(), yes, "the second no stops it");
            up.bench.said()
        };
        for yes in [false, true] {
            let said = moved("/opt/copies", yes);
            assert!(said.contains(OLD), "{said}");
            assert!(said.contains("in /srv/copies"), "{said}");
            assert!(
                said.contains("on the same filesystem as the state folder /var/lib/tapectl"),
                "{said}"
            );
            let said = moved("/data/copies", yes);
            assert!(said.contains(OLD), "{said}");
            assert!(
                said.contains("on the same disk (vda) as the state"),
                "{said}"
            );
            // Another disk's.
            let said = moved("/var/backups/tapectl", yes);
            assert!(said.contains(OLD), "{said}");
            assert!(!said.contains(SHARED), "{said}");
            // The host's own.
            let said = moved("/srv/copies", yes);
            assert!(
                said.contains("TAPECTL_BACKUP_KEEP: \"30\" to \"7\""),
                "{said}"
            );
            assert!(!said.contains(OLD) && !said.contains(SHARED), "{said}");
        }
    }

    #[test]
    fn a_backup_folder_the_service_user_cannot_write_is_refused_before_any_change() {
        // Named by this run, and the one the host has had.
        for by_flag in [true, false] {
            let mut up = Upgrade::new();
            if by_flag {
                up.bench.flags.backup_dir = Some("/srv/copies".into());
            } else {
                up.bench
                    .host
                    .with_file("/etc/default/tapectl", "TAPECTL_BACKUP_DIR=/srv/copies\n");
            }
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
            assert!(up.changed_nothing());
        }
    }

    #[test]
    fn yes_goes_on_past_the_notes_and_stops_when_they_are_not_there() {
        let mut up = Upgrade::new();
        up.bench = up.bench.yes();
        assert!(up.finish().unwrap());
        let service = SERVICE.replace("sudo", "sudo -n");
        assert_eq!(up.lines(), whole_run(&service, "sudo -n"));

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
                    files: vec![notes_file(&places, "2.5.0"), notes_file(&places, "2.6.0")],
                }
            )
        );
    }

    /// The folder cannot say what it lacks: a release in between is named.
    #[test]
    fn the_notes_of_a_release_in_between_that_are_missing_are_named() {
        let file = format!("{NOTES_DIR}/2.5.0.md");
        let named = format!("the notes of 2.5.0 are not at {file}");
        let without = || {
            let mut up = Upgrade::new();
            up.bench.host.remove(file.as_ref());
            up
        };
        let mut up = without();
        up.bench.input = "y\ny\n".into();
        assert!(up.finish().unwrap());
        assert!(up.bench.said().contains(&named));
        // Enter does not say that they were read.
        let mut up = without();
        assert_eq!(up.refusal(), (1, UpgradeRefusal::NotesFirst));
        assert!(up.changed_nothing());
        let mut up = without();
        up.bench.mode = Mode::DryRun;
        assert!(up.finish().unwrap());
        assert!(up.bench.said().contains(&named));
    }

    /// Each 2.x release before this program's is in the list.
    #[test]
    fn the_releases_listed_are_those_with_notes() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/releases");
        let this = version(env!("CARGO_PKG_VERSION")).unwrap();
        let listed: Vec<Version> = RELEASES.into_iter().filter_map(version).collect();
        assert_eq!(listed.len(), RELEASES.len());
        let mut noted: Vec<Version> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                version(name.strip_suffix(".md")?)
            })
            .filter(|v| *v >= (2, 0, 0) && (*v < this || listed.contains(v)))
            .collect();
        noted.sort();
        assert_eq!(listed, noted, "add the release to RELEASES");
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

    /// `key escrow-kit` closes the kit's folder to the operators: the step
    /// opens it again, and until then root reads the sheet.
    #[test]
    fn a_kit_this_account_cannot_read_is_still_compared() {
        let cover = "/var/cache/tapectl/heir-kit/COVER.txt";
        let closed = |sheets: &[&str]| {
            let mut up = Upgrade::with_kits(&[]);
            let host = &mut up.bench.host;
            host.close_dir("/var/cache/tapectl/heir-kit");
            host.script_look(
                &["sha256sum", CARRIED, "/usr/bin/tapectl"],
                Output::exited(1, format!("{SHA}  /usr/bin/tapectl\n")),
            );
            host.script_look(
                &["sha256sum", "/usr/bin/tapectl"],
                Output::ok(format!("{SHA}  /usr/bin/tapectl\n")),
            );
            host.script_root_look(&["ls", CARRIED], Output::ok(CARRIED));
            for sha in sheets {
                host.script_root_look(&["cat", cover], Output::ok(format!("sha256  {sha}\n")));
            }
            up
        };
        let mut up = closed(&[SHA]);
        assert!(up.finish().unwrap());
        assert_eq!(*up.ran.borrow(), ["rehearsal", "kit"]);

        let mut up = closed(&["bbbb", SHA]);
        assert!(up.finish().unwrap());
        assert_eq!(*up.ran.borrow(), ["rehearsal", "kit", "kit"]);
        assert!(up.removed_the_mark());

        let mut up = closed(&["bbbb", "bbbb"]);
        let (part, refusal) = up.refusal();
        assert_eq!(part, 6);
        assert!(matches!(refusal, UpgradeRefusal::KitNotThisProgram { .. }));
        assert!(!up.removed_the_mark());
    }

    /// `--no-escrow`: there is no one to seal a kit to, and `key escrow-kit`
    /// refuses.
    #[test]
    fn an_archive_with_no_escrow_key_has_no_kit_and_is_finished() {
        let without = |mut state: ArchiveState| {
            state.archive.as_mut().unwrap().escrow_key = false;
            state
        };
        let mut up = Upgrade::new();
        up.kit_is_there = true;
        up.bench.state = without(found(older()));
        up.bench.host = Upgrade::host_answering(&up, &without(opened()));
        up.bench.host.remove(CARRIED.as_ref());
        assert!(up.finish().unwrap());
        assert!(!up.lines().iter().any(|line| line.contains("escrow-kit")));
        assert!(up.record().done.contains(&PARTS[KIT].to_string()));
        assert!(up.removed_the_mark());
        let said = up.bench.said();
        assert!(said.contains("this archive has no escrow key"), "{said}");
        assert!(!said.contains("COVER.txt"), "{said}");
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
        // The newer program came from an older schema: no copy at 40.
        assert!(newer.to_string().contains(
            "`tapectl-op db import BACKUP` (the newest daily copy from before it, in \
             /var/backups/tapectl)"
        ));
        printed_commands_parse(&newer.to_string());
        let newer = refusal(|s| {
            s.catalog = CatalogState::Newer {
                schema: 42,
                latest: 40,
            };
            s.schema_copies = vec![SchemaCopy {
                schema: 40,
                written_at: JUST_NOW,
            }];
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
