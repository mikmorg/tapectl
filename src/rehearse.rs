//! `tapectl rehearse`: the write, restore and verify suite run with this very
//! program on one cartridge that is erased
//! (`docs/design/v2.6-install-plan.md` section 8).
//!
//! **What it may erase is the heart of it.** The cartridge is named by the
//! serial its own chip reports, typed by a person; it is refused when the
//! production catalog knows it, and when that catalog cannot be read.
//!
//! On a host with a system archive the command has two halves, as
//! `setup --system` has ([`crate::setup::system`]):
//!
//! - **The operator's** ([`operate`]), over the [`Host`] seam: it stops the
//!   drive's poll timer when it runs, asks for the serial, hands over, and
//!   starts the timer again on every way out.
//! - **The service user's** ([`Side`]), reached as `tapectl setup-service
//!   rehearse check|look|run|old|tidy` ([`service_args`] spells each line,
//!   and [`ServiceAction`] is what the command parses it to).
//!
//! In a home of one's own ([`alone`]) there is one account and no timer of
//! ours: the same functions of [`Side`] are called directly, with no sudo
//! (ADR-0012 item 231).
//!
//! What no code here can cover: a SIGKILL of the operator's process, and a
//! dropped connection whose sudo then wants a password. Either can leave the
//! timer stopped; the enabled timer comes back at the next boot.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};

use crate::config::{Config, TapectlPaths};
use crate::crypto::heir_age::{find_on_path, sha256_of_file};
use crate::error::TapectlError;
use crate::setup::system::answers::defaults_value;
use crate::setup::system::host::{display_line, Host, HostError};
use crate::setup::system::places::{SystemPlaces, Unit};
use crate::setup::system::service::{probe_dir, DirProbe};
use crate::setup::system::state::{open_leaving_no_trace, rehearsal_record_file, RehearsalRecord};
use crate::setup::system::steps::tools::TOOLS;
use crate::setup::system::transcript::Transcript;
use crate::setup::system::values::{CheckedPath, ValueError, Word};
use crate::setup::system::{service_side, ServiceSide};
use crate::setup::Mode;
use crate::tape::mam::{parse_mam, MAM_TOOL};

/// The suite's program, in the folder [`SystemPlaces::rehearsal_suite_dir`]
/// or `--suite` names.
pub const SUITE_FILE: &str = "lifecycle-suite.sh";

/// The one scenario a rehearsal runs.
pub const SCENARIO: &str = "first-year";

/// The key of `/etc/default/tapectl` that names the work folder.
pub const WORK_KEY: &str = "TAPECTL_REHEARSE_WORK";

/// The word that removes the folders of earlier rehearsals.
pub const TIDY_WORD: &str = "remove";

/// What each run's folder is called before its time and process.
const RUN_PREFIX: &str = "rehearsal-";

/// The file in a run's folder that its process holds locked while it runs.
const RUN_LOCK: &str = "running";

/// The package that has the `age` the suite is given: this one. Every other
/// program it needs is in [`TOOLS`].
const AGE_PACKAGE: &str = "tapectl";

/// What is said of a work folder whose own folder is missing.
const NO_PARENT: &str = "the folder it would be made in is not there; is its filesystem mounted?";

/// A program the rehearsal needs and did not find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingTool {
    /// Its name.
    pub tool: String,
    /// The Debian package that has it.
    pub package: &'static str,
}

fn list_missing(missing: &[MissingTool]) -> String {
    let named: Vec<String> = missing
        .iter()
        .map(|m| format!("{} (package {})", m.tool, m.package))
        .collect();
    named.join(", ")
}

/// Why a rehearsal was refused, or stopped.
#[derive(Debug, thiserror::Error)]
pub enum RehearseError {
    // ── Who, where and how it was asked ──────────────────────────────────
    /// Run as root.
    #[error(
        "`tapectl rehearse` is never run as root: run it again as yourself, without sudo. It \
         asks sudo for what root has to do, and shows it first"
    )]
    RunAsRoot,

    /// Run as the service user (through `tapectl-op`).
    #[error(
        "`tapectl rehearse` is run by an operator who has sudo, not as the service user: run \
         `tapectl rehearse` as yourself, without tapectl-op"
    )]
    RunAsServiceUser,

    /// Another archive was named on a host that has a system archive.
    #[error(
        "this host has a system archive, whose config is {}, and `tapectl rehearse` checks the \
         cartridge against that one: {named} names another. Leave it out",
        config.display()
    )]
    AnotherHomeNamed {
        /// What named it.
        named: &'static str,
        /// The system config.
        config: PathBuf,
    },

    /// The host's archive is an older install's service home. Refused whatever
    /// names this account's own: another catalog knows none of its cartridges.
    #[error(
        "this host's archive is the service home an older install set up, named by {}, and a \
         cartridge is not checked against it before the host is moved: `tapectl setup --system` \
         moves it to the packaged setup, and `tapectl rehearse` runs after that. Nothing was \
         erased",
        pointer.display()
    )]
    OlderServiceHome {
        /// The pointer file.
        pointer: PathBuf,
    },

    /// `--json`.
    #[error("`tapectl rehearse` talks to a person and has no --json form: leave --json out")]
    NoJson,

    /// Questions, and no terminal to ask them on.
    #[error(
        "`tapectl rehearse` asks for the cartridge's serial, and stdin is not a terminal: run \
         it in a terminal, or pass --yes with --serial SERIAL"
    )]
    NotATerminal,

    /// `--yes` with no `--serial`. Nothing was asked or changed.
    #[error(
        "--yes never says which cartridge may be erased: pass --serial SERIAL, the serial of \
         the test cartridge, or run without --yes and type it"
    )]
    SerialNotNamed,

    /// A flag's value was refused.
    #[error(transparent)]
    Value(#[from] ValueError),

    /// The archive's own config does not load.
    #[error("the config does not load, so the tar it names is not known: {why}")]
    Config {
        /// The loader's words.
        why: String,
    },

    // ── The operator's half ──────────────────────────────────────────────
    /// A command could not be run.
    #[error(transparent)]
    Host(#[from] HostError),

    /// The service user's side cannot be asked yet.
    #[error("{side}: run `tapectl setup --system` first")]
    ServiceSideNotReady {
        /// What is missing.
        side: ServiceSide,
    },

    /// The service user's half refused, in words already on the terminal.
    #[error(
        "the check of this host stopped the rehearsal (its words are above); nothing was erased"
    )]
    ServiceRefused {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
    },

    /// The service user's half printed something else than its answer.
    #[error(
        "`{line}` did not answer as this version does: {why}. Is the package half upgraded? \
         Nothing was erased"
    )]
    NotTheAnswer {
        /// The command line.
        line: String,
        /// What was wrong.
        why: String,
    },

    /// The drive poll is running now.
    #[error(
        "the drive poll is reading the drive now ({unit} is {state}): run this again in a \
         minute. Nothing was erased"
    )]
    PollRunning {
        /// The poll's service.
        unit: String,
        /// What systemd says of it.
        state: String,
    },

    /// The person said no to stopping the timer.
    #[error(
        "not done: the drive poll's timer was not stopped, and a poll must not reach the drive \
         during a rehearsal. Nothing was changed"
    )]
    Declined,

    /// The timer could not be stopped.
    #[error(
        "`{line}` exited {status}: the drive poll's timer was not stopped. Nothing was erased"
    )]
    TimerNotStopped {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
    },

    /// The timer was stopped and could not be started again.
    #[error(
        "{before}the drive poll's timer is still stopped ({why}). Start it yourself:\n    {line}"
    )]
    TimerNotStarted {
        /// How the rehearsal itself ended, as a sentence and a space.
        before: String,
        /// Why it did not start.
        why: String,
        /// The command to type.
        line: String,
    },

    // ── The cartridge ────────────────────────────────────────────────────
    /// The drive says it is not ready.
    #[error(
        "the drive is not ready, so there is no cartridge to erase: {said}. Load the test \
         cartridge, wait for the drive to settle, and run this again"
    )]
    DriveNotReady {
        /// `sg_read_attr`'s words.
        said: String,
    },

    /// Another tapectl command has the drive.
    #[error(
        "another tapectl command is using {device}: wait for it to end, then run this again. \
         Nothing was erased"
    )]
    DriveBusy {
        /// The device as given.
        device: String,
    },

    /// The drive's lock could not be taken for another reason than a holder.
    #[error("the drive's lock could not be taken: {why}. Nothing was erased")]
    DriveLock {
        /// Why.
        why: String,
    },

    /// The chip gave no serial.
    #[error(
        "the cartridge's chip cannot be read, so nothing says which cartridge this is: {said}. \
         Nothing was erased. Load the cartridge again, or use another"
    )]
    ChipUnreadable {
        /// What the read said, its exit status with it.
        said: String,
    },

    /// The chip's serial is not the one typed.
    #[error(
        "the cartridge in the drive is {chip}, and the serial given was {typed}: nothing was \
         erased. Load the cartridge you mean, or give the serial of the one in the drive"
    )]
    AnotherCartridge {
        /// The chip's serial.
        chip: String,
        /// The serial typed.
        typed: String,
    },

    /// The production catalog knows the serial.
    #[error(
        "{serial} is a cartridge of this archive ({known}): it is never erased by a rehearsal. \
         Load a cartridge the archive has never used"
    )]
    KnownCartridge {
        /// The serial.
        serial: String,
        /// How the catalog knows it.
        known: String,
    },

    /// The production catalog cannot be read.
    #[error(
        "the catalog {} cannot be read ({why}), so nothing says this cartridge is not one of \
         the archive's. Nothing was erased",
        catalog.display()
    )]
    CatalogUnreadable {
        /// The catalog's file.
        catalog: PathBuf,
        /// Why.
        why: String,
    },

    // ── The suite ────────────────────────────────────────────────────────
    /// Programs the suite needs are not there.
    #[error("the rehearsal needs programs this host does not have: {}. Install them, then run this again", list_missing(.missing))]
    ToolsMissing {
        /// Each one.
        missing: Vec<MissingTool>,
    },

    /// The `age` it would decrypt with cannot read a tape of this version.
    #[error(
        "{found}: the rehearsal needs one that reads this version's keys. The tapectl package \
         carries it, and a release's tarball has it in the folder above its rehearsal suite \
         (--suite DIR finds it there); or put a newer one first on PATH. Nothing was erased"
    )]
    AgeUnfit {
        /// Which it is, and what is wrong with it.
        found: String,
    },

    /// The tar it would write with is below the writer's floor.
    #[error(
        "{why}. Name another in `[tar] binary` of the config: build-gnu-tar.sh, which the \
         package and the tarball carry, builds one. Nothing was erased"
    )]
    TarUnfit {
        /// The writer's own refusal of it.
        why: String,
    },

    /// There is no suite.
    #[error(
        "the rehearsal suite is not in {}: the tapectl package installs it in \
         /usr/lib/tapectl/rehearsal, and a release's tarball carries it in \
         usr/lib/tapectl/rehearsal; name an unpacked one with --suite DIR",
        dir.display()
    )]
    NoSuite {
        /// Where it was looked for.
        dir: PathBuf,
    },

    /// The tape lock's folder is not there, or is another account's.
    #[error(
        "{}, the folder of the tape lock, {why}. The package makes it at every boot: `sudo \
         systemd-tmpfiles --create tapectl.conf` makes it now",
        dir.display()
    )]
    NoLockFolder {
        /// The folder.
        dir: PathBuf,
        /// What is wrong with it.
        why: String,
    },

    /// The work folder cannot be used.
    #[error("the work folder {}: {why}. Name another with --work DIR", dir.display())]
    WorkFolder {
        /// The folder.
        dir: PathBuf,
        /// What is wrong with it.
        why: String,
    },

    /// The work folder is not there, and this account may not make it.
    #[error(
        "the work folder {} is not there, and this account may not make it: `{line}` makes it. \
         Nothing was erased",
        dir.display()
    )]
    WorkFolderNotMade {
        /// The folder.
        dir: PathBuf,
        /// The command that makes it, this account's own.
        line: String,
    },

    /// A folder named for removal is not one a rehearsal made and left.
    #[error("{name} is not a finished rehearsal's folder in {}: nothing was removed", work.display())]
    NotARunFolder {
        /// The name given.
        name: String,
        /// The work folder.
        work: PathBuf,
    },

    /// The suite could not be started, or waited for.
    #[error("the rehearsal suite could not be run: {why}")]
    SuiteNotRun {
        /// Why.
        why: String,
    },

    /// The suite was green and its record could not be made.
    #[error(
        "the suite passed, and its record was not written: {why}. This build still counts as \
         not rehearsed"
    )]
    NoRecord {
        /// Why.
        why: String,
    },

    /// A signal stopped it before the suite ran, or a question got no answer.
    #[error(transparent)]
    Stopped(#[from] TapectlError),
}

/// This host's name, as a [`RehearsalRecord`] spells it: the kernel's, whole.
/// [`crate::setup::system::service::surroundings`], which every reader of a
/// record takes the host from, calls this one, or a record would never be
/// found. Empty when it cannot be read, which is no record's host.
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_string())
        .unwrap_or_default()
}

/// This program's `--version`, as a [`RehearsalRecord`] holds it.
pub fn program_version() -> String {
    format!("tapectl {}", crate::build_info::VERSION)
}

// ── The chip ─────────────────────────────────────────────────────────────

/// What reading the loaded cartridge's chip came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum Chip {
    /// The cartridge's own serial.
    Serial {
        /// It.
        serial: String,
    },
    /// The drive is not ready: no cartridge, or one still loading.
    NotReady {
        /// The tool's words.
        said: String,
    },
    /// The chip gave no serial, for another reason.
    Unreadable {
        /// The tool's words, with its exit status.
        said: String,
    },
}

/// One run of the chip reader: its exit status and everything it wrote.
struct ChipRead {
    status: i32,
    text: String,
}

/// `sg_read_attr`'s exit status for a unit attention, which the first command
/// after a load gets (#511).
const UNIT_ATTENTION: i32 = 6;

/// `sg_read_attr`'s exit status for a drive that is not ready.
const NOT_READY: i32 = 2;

/// Judge the chip from `read`, asked once more after a unit attention.
fn judge_chip(mut read: impl FnMut() -> std::io::Result<ChipRead>) -> Chip {
    let attention = |r: &ChipRead| {
        r.status == UNIT_ATTENTION
            || (r.status != 0 && r.text.to_ascii_lowercase().contains("unit attention"))
    };
    let mut answer = read();
    if answer.as_ref().is_ok_and(attention) {
        answer = read();
    }
    let answer = match answer {
        Ok(answer) => answer,
        Err(e) => {
            return Chip::Unreadable {
                said: format!("{MAM_TOOL} could not be run: {e}"),
            }
        }
    };
    let words = answer
        .text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if answer.status == 0 {
        return match parse_mam(&answer.text).serial {
            Some(serial) if !serial.trim().is_empty() => Chip::Serial {
                serial: serial.trim().to_string(),
            },
            _ => Chip::Unreadable {
                said: format!("{MAM_TOOL} exited 0 and named no medium serial number"),
            },
        };
    }
    if !attention(&answer)
        && (answer.status == NOT_READY || words.to_ascii_lowercase().contains("not ready"))
    {
        return Chip::NotReady { said: words };
    }
    Chip::Unreadable {
        said: format!("{MAM_TOOL} exited {}: {words}", answer.status),
    }
}

// ── The catalog ──────────────────────────────────────────────────────────

/// One place in the catalog that records which cartridge a row is about: a
/// query with the serial as `?1` that gives a description of each match.
struct KnownBy {
    /// The table, looked for first when `optional`.
    table: &'static str,
    /// Whether a catalog of some schema version has no such table.
    optional: bool,
    query: &'static str,
}

/// Every place the catalog records a cartridge's serial or barcode in. A
/// serial is compared without case and without the blanks around it.
///
/// `mam_journal` is every reading of a chip, the drive poll's among them,
/// which reads whatever is loaded: a test cartridge that sat in the drive
/// for one poll is in it. So a reading counts when its contact names a
/// cartridge or a volume of the archive, or when a command that writes the
/// archive's tapes took it; a mere sighting does not.
const KNOWN_BY: [KnownBy; 5] = [
    KnownBy {
        table: "cartridges",
        optional: false,
        query: "SELECT 'cartridge ' || barcode || ', ' || status FROM cartridges
                 WHERE lower(trim(barcode)) = ?1 OR lower(trim(serial_number)) = ?1
                    OR lower(trim(operator_serial)) = ?1",
    },
    KnownBy {
        table: "cleaning_cartridges",
        optional: false,
        query: "SELECT 'a cleaning cartridge' FROM cleaning_cartridges
                 WHERE lower(trim(serial)) = ?1",
    },
    KnownBy {
        table: "mam_journal",
        optional: false,
        query: "SELECT 'read by ' || j.trigger || ' at ' || j.captured_at
                  FROM mam_journal j LEFT JOIN cartridge_contacts c ON c.id = j.contact_id
                 WHERE lower(trim(j.serial_as_read)) = ?1
                   AND (c.cartridge_id IS NOT NULL OR c.volume_id IS NOT NULL
                        OR j.hook IN ('volume_init','volume_write','volume_resume',
                                      'write_blank_recheck'))",
    },
    KnownBy {
        table: "pending_rewrites",
        optional: true,
        query: "SELECT 'waiting to be rewritten as ' || destination_label FROM pending_rewrites
                 WHERE lower(trim(cartridge_serial)) = ?1",
    },
    // What a cartridge was called before: its row's history.
    KnownBy {
        table: "events",
        optional: false,
        query: "SELECT 'in the history of a cartridge: ' || action || ' at ' || timestamp
                  FROM events
                 WHERE entity_type = 'cartridge'
                   AND (lower(trim(entity_label)) = ?1 OR lower(trim(old_value)) = ?1
                        OR lower(trim(new_value)) = ?1)",
    },
];

/// How the catalog `db_file` knows the cartridge `serial`; `None` when it
/// does not. Opened read-only, never migrated, and nothing is made beside it.
/// Anything short of a whole answer is [`RehearseError::CatalogUnreadable`].
pub fn known_in_catalog(db_file: &Path, serial: &str) -> Result<Option<String>, RehearseError> {
    let unreadable = |why: String| RehearseError::CatalogUnreadable {
        catalog: db_file.to_path_buf(),
        why,
    };
    let beside = |suffix: &str| {
        let mut name = db_file.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    std::fs::metadata(db_file).map_err(|e| unreadable(e.to_string()))?;
    // `open_leaving_no_trace` reads the main file alone unless both are
    // there. A log with rows in it and no index beside it would be passed
    // over in silence.
    if std::fs::metadata(beside("-wal")).is_ok_and(|m| m.len() > 0) && !beside("-shm").exists() {
        return Err(unreadable(
            "a command that wrote it was cut short, and its last rows are still in the file \
             beside it; a command that opens the archive puts them in: `tapectl-op unit list` \
             on a host with the system archive, `tapectl unit list` in a home of your own"
                .to_string(),
        ));
    }
    use rusqlite::OptionalExtension;
    let look = || -> crate::error::Result<Result<Option<String>, String>> {
        let conn = open_leaving_no_trace(db_file)?;
        let pragma = |name: &str| -> rusqlite::Result<i64> {
            conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        };
        let schema = pragma("user_version")?;
        if pragma("application_id")? != crate::db::APPLICATION_ID || schema < 1 {
            return Ok(Err("it is not a catalog of tapectl 2.x".to_string()));
        }
        if schema > crate::db::latest_schema_version()? {
            return Ok(Err("a newer tapectl made it".to_string()));
        }
        let wanted = serial.trim().to_ascii_lowercase();
        for place in &KNOWN_BY {
            let there: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [place.table],
                |r| r.get(0),
            )?;
            if !there && place.optional {
                continue;
            }
            let known: Option<String> = conn
                .query_row(place.query, [&wanted], |r| r.get(0))
                .optional()?;
            if known.is_some() {
                return Ok(Ok(known));
            }
        }
        Ok(Ok(None))
    };
    match look() {
        Ok(Ok(known)) => Ok(known),
        Ok(Err(why)) => Err(unreadable(why)),
        Err(e) => Err(unreadable(e.to_string())),
    }
}

// ── The service user's half ──────────────────────────────────────────────

/// Where the suite's own tape lock is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapeLock {
    /// The host's, in this folder, which must be this account's own
    /// (`/run/tapectl`; every tape script of the host takes it).
    Host(PathBuf),
    /// One in the run's own folder: a home of one's own on a host that has
    /// no such folder for this account.
    Own,
}

/// The account that has the archive, as a rehearsal needs it: the service
/// user's process, or a person's with a home of their own. Everything that
/// touches the cartridge is here.
#[derive(Debug, Clone)]
pub struct Side {
    /// The production catalog.
    pub db_file: PathBuf,
    /// The archive's state folder, for the record.
    pub state_dir: PathBuf,
    /// `[tar] binary`: a name on the `PATH`, or a file.
    pub tar: String,
    /// The program rehearsed: the one running.
    pub program: PathBuf,
    /// Its `--version` ([`program_version`]).
    pub version: String,
    /// This host's name ([`host_name`]).
    pub host: String,
    /// This account's `PATH`.
    pub path_var: OsString,
    /// The package's own programs (`age`), looked in first.
    pub lib_dir: PathBuf,
    /// Where the suite is without `--suite`.
    pub suite_dir: PathBuf,
    /// Where the suite's tape lock is.
    pub tape_lock: TapeLock,
    /// The sg node of a tape device
    /// ([`crate::tape::drive_identity::derive_sg_for`]).
    pub sg_node: fn(&str) -> Option<PathBuf>,
    /// The suite's process group, for a second signal.
    group: SuiteGroup,
}

/// The programs a rehearsal runs, as [`Side::check`] found them.
#[derive(Debug)]
pub struct Checked {
    bash: PathBuf,
    tar: PathBuf,
    age: PathBuf,
    chip_reader: PathBuf,
    suite: PathBuf,
}

/// How a rehearsal ended.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The suite's exit status: the command's own.
    pub status: i32,
    /// The run's folder, when it was kept.
    pub kept: Option<PathBuf>,
    /// The record, when the run was green.
    pub record: Option<PathBuf>,
}

/// The folder of an earlier rehearsal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OldRun {
    /// Its name in the work folder.
    pub name: String,
    /// What it holds, in bytes.
    pub bytes: u64,
}

/// The command that makes `dir` for this account, as a person types it.
fn make_folder_line(dir: &Path) -> String {
    use nix::unistd::{getegid, geteuid, Group, User};
    let (uid, gid) = (geteuid(), getegid());
    let user = User::from_uid(uid).ok().flatten();
    let group = Group::from_gid(gid).ok().flatten();
    display_line(&[
        "sudo".to_string(),
        "install".to_string(),
        "-d".to_string(),
        "-m".to_string(),
        "0700".to_string(),
        "-o".to_string(),
        user.map_or_else(|| uid.to_string(), |user| user.name),
        "-g".to_string(),
        group.map_or_else(|| gid.to_string(), |group| group.name),
        dir.display().to_string(),
    ])
}

impl Side {
    /// The side of this process, for the archive at `paths`. A config that
    /// is not there names no tar.
    pub fn of_process(
        paths: &TapectlPaths,
        places: &SystemPlaces,
        tape_lock: TapeLock,
    ) -> Result<Side, RehearseError> {
        let tar = if paths.config_file.exists() {
            Config::load_tolerating_backend_ambiguity(&paths.config_file)
                .map_err(|e| RehearseError::Config { why: e.to_string() })?
                .tar
                .binary
        } else {
            "tar".to_string()
        };
        let program = std::env::current_exe().map_err(|e| RehearseError::SuiteNotRun {
            why: format!("this program's own file cannot be told: {e}"),
        })?;
        Ok(Side {
            db_file: paths.db_file.clone(),
            state_dir: paths.home.clone(),
            tar,
            program,
            version: program_version(),
            host: host_name(),
            path_var: std::env::var_os("PATH").unwrap_or_default(),
            lib_dir: places.lib_dir(),
            suite_dir: places.rehearsal_suite_dir(),
            tape_lock,
            sg_node: crate::tape::drive_identity::derive_sg_for,
            group: SuiteGroup::default(),
        })
    }

    /// The folders the suite's programs are looked for in: `first`, the
    /// package's own (its `age`), this account's `PATH`, and `/usr/sbin` and
    /// `/sbin`, where `mtx` is and where a login's `PATH` may not reach.
    fn search_path(&self, first: Option<&Path>) -> OsString {
        let mut dirs: Vec<PathBuf> = first.map(Path::to_path_buf).into_iter().collect();
        dirs.push(self.lib_dir.clone());
        // An empty or relative part would be looked for in the folder the
        // suite happens to be in.
        dirs.extend(std::env::split_paths(&self.path_var).filter(|dir| dir.is_absolute()));
        for sbin in ["/usr/sbin", "/sbin"] {
            if !dirs.iter().any(|dir| dir == Path::new(sbin)) {
                dirs.push(PathBuf::from(sbin));
            }
        }
        std::env::join_paths(dirs).unwrap_or_else(|_| self.path_var.clone())
    }

    /// The `age` the suite is given: the package's, else the one of the
    /// release that `suite`, a folder named with `--suite`, was unpacked from
    /// (`usr/lib/tapectl/age`, above its rehearsal suite), else the `PATH`'s.
    fn find_age(&self, suite: Option<&Path>) -> Option<PathBuf> {
        let unpacked = suite.and_then(Path::parent);
        [Some(self.lib_dir.as_path()), unpacked]
            .into_iter()
            .flatten()
            .find_map(|dir| find_on_path("age", Some(dir.as_os_str())))
            .or_else(|| find_on_path("age", Some(&self.search_path(None))))
    }

    /// `check`: that the suite, its programs and its lock's folder are there,
    /// and that its tar and `age` are ones it can use: with an older one it
    /// would fail only once the cartridge is erased. Nothing is changed (the
    /// tar is tried in a temporary folder) and the drive is not touched, so
    /// it comes before the timer is stopped (the guarantees ledger's G26).
    pub fn check(&self, suite: Option<&Path>) -> Result<Checked, RehearseError> {
        let age = self.find_age(suite);
        let dir = suite.unwrap_or(&self.suite_dir);
        let suite = dir.join(SUITE_FILE);
        if !suite.is_file() {
            return Err(RehearseError::NoSuite {
                dir: dir.to_path_buf(),
            });
        }
        let path = self.search_path(None);
        let mut missing = Vec::new();
        let mut find = |tool: &str, package: &'static str| {
            let found = if tool == "age" {
                age.clone()
            } else if tool.contains('/') {
                Some(PathBuf::from(tool)).filter(|file| file.is_file())
            } else {
                find_on_path(tool, Some(&path))
            };
            if found.is_none() {
                missing.push(MissingTool {
                    tool: tool.to_string(),
                    package,
                });
            }
            found.unwrap_or_default()
        };
        let (mut bash, mut tar, mut chip_reader) = <(PathBuf, PathBuf, PathBuf)>::default();
        find("age", AGE_PACKAGE);
        for tool in TOOLS.iter().filter(|tool| tool.suite) {
            match tool.name {
                "bash" => bash = find(tool.name, tool.package),
                "tar" => tar = find(&self.tar, tool.package),
                MAM_TOOL => chip_reader = find(tool.name, tool.package),
                _ => {
                    find(tool.name, tool.package);
                }
            }
        }
        if !missing.is_empty() {
            return Err(RehearseError::ToolsMissing { missing });
        }
        let age = age.unwrap_or_default();
        if let Some(found) = age
            .parent()
            .and_then(|dir| crate::setup::age_problem("age", dir.as_os_str()))
        {
            return Err(RehearseError::AgeUnfit { found });
        }
        let unfit = |why: String| RehearseError::TarUnfit { why };
        let tar = crate::tar::probe(&tar.to_string_lossy(), &std::env::temp_dir())
            .map_err(|e| unfit(e.to_string()))?;
        if let Some(why) = tar.refusal() {
            return Err(unfit(why));
        }
        self.check_lock_folder()?;
        Ok(Checked {
            bash,
            tar: tar.path,
            age,
            chip_reader,
            suite,
        })
    }

    /// That [`RunFolder::make`] can make a run's folder in `work`, or `work`
    /// itself in the folder it belongs in. Nothing is made here: as
    /// [`Side::check`], this comes before the timer is stopped.
    pub fn check_work(&self, work: &Path) -> Result<(), RehearseError> {
        let refuse = |why: String| {
            Err(RehearseError::WorkFolder {
                dir: work.to_path_buf(),
                why,
            })
        };
        let probe = |dir: &Path| {
            probe_dir(dir).map_err(|e| RehearseError::WorkFolder {
                dir: work.to_path_buf(),
                why: e.to_string(),
            })
        };
        match probe(work)? {
            DirProbe::Writable(_) => Ok(()),
            // No command that would make it this account's: it may be a
            // folder others use.
            DirProbe::ReadOnly(_) => refuse("this account may not write in it".to_string()),
            DirProbe::NotAFolder { what } => refuse(format!("{} is not a folder", what.display())),
            DirProbe::NotTraversable { ancestor } => refuse(format!(
                "this account may not look into {}",
                ancestor.display()
            )),
            DirProbe::Missing { first_missing } if first_missing == work => {
                match work.parent().map(probe).transpose()? {
                    Some(DirProbe::Writable(_)) => Ok(()),
                    _ => Err(RehearseError::WorkFolderNotMade {
                        dir: work.to_path_buf(),
                        line: make_folder_line(work),
                    }),
                }
            }
            // No command here: under a mount point it would make the folder
            // on the wrong disk.
            DirProbe::Missing { .. } => refuse(NO_PARENT.to_string()),
        }
    }

    /// The suite would make a missing lock folder with sudo, which the
    /// service user has not got: it is refused here instead.
    fn check_lock_folder(&self) -> Result<(), RehearseError> {
        let TapeLock::Host(dir) = &self.tape_lock else {
            return Ok(());
        };
        let refuse = |why: &str| {
            Err(RehearseError::NoLockFolder {
                dir: dir.clone(),
                why: why.to_string(),
            })
        };
        match std::fs::symlink_metadata(dir) {
            Err(_) => refuse("is not there"),
            Ok(meta) if !meta.is_dir() => refuse("is not a folder"),
            Ok(meta) if meta.uid() != own_uid() => refuse("belongs to another account"),
            Ok(_) => Ok(()),
        }
    }

    /// `look`: which cartridge is in the drive, by its own chip. The tape
    /// does not move. A drive another tapectl command has is
    /// [`RehearseError::DriveBusy`].
    pub fn look(&self, device: &str) -> Result<Chip, RehearseError> {
        use crate::staging::lock::{drive_lock_state, DriveLockState};
        let checked = find_on_path(MAM_TOOL, Some(&self.search_path(None)));
        if self.db_file.exists() {
            if let DriveLockState::Held = drive_lock_state(&self.db_file, device) {
                return Err(RehearseError::DriveBusy {
                    device: device.to_string(),
                });
            }
        }
        let Some(reader) = checked else {
            return Ok(Chip::Unreadable {
                said: format!("{MAM_TOOL} is not on this host"),
            });
        };
        Ok(self.read_chip(&reader, device))
    }

    fn read_chip(&self, reader: &Path, device: &str) -> Chip {
        let Some(node) = (self.sg_node)(device) else {
            return Chip::Unreadable {
                said: format!("the kernel names no sg node for {device}: is it a tape drive?"),
            };
        };
        judge_chip(|| {
            let out = Command::new(reader)
                .arg(&node)
                .stdin(Stdio::null())
                .output()?;
            Ok(ChipRead {
                status: exit_status(out.status),
                text: format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            })
        })
    }

    /// `run`: **erase the cartridge `serial`** in `device` and run the suite
    /// on it. The refusals come first, in this order, and none of them moves
    /// the tape: the suite and its programs ([`Side::check`]); the work folder
    /// ([`Side::check_work`]); another
    /// command has the drive; the chip cannot be read; its serial is not
    /// `serial`; the catalog knows it, or cannot be read.
    ///
    /// The production home's own drive lock is held from before the chip is
    /// read until this process ends, so no poll and no command reaches the
    /// drive meanwhile, and the cartridge checked is the one erased. The
    /// suite's tape lock is another file, and the suite takes that itself.
    pub fn run(
        &self,
        device: &str,
        serial: &str,
        work: &Path,
        suite: Option<&Path>,
    ) -> Result<Outcome, RehearseError> {
        let checked = self.check(suite)?;
        self.check_work(work)?;
        // Before the lock, which would make the folder of a catalog that is
        // not there (an unmounted disk's mount point).
        if let Err(e) = std::fs::metadata(&self.db_file) {
            return Err(RehearseError::CatalogUnreadable {
                catalog: self.db_file.clone(),
                why: e.to_string(),
            });
        }
        match crate::staging::lock::try_hold_drive(&self.db_file, device) {
            Ok(true) => {}
            Ok(false) => {
                return Err(RehearseError::DriveBusy {
                    device: device.to_string(),
                })
            }
            Err(e) => return Err(RehearseError::DriveLock { why: e.to_string() }),
        }
        let chip = match self.read_chip(&checked.chip_reader, device) {
            Chip::Serial { serial } => serial,
            Chip::NotReady { said } => return Err(RehearseError::DriveNotReady { said }),
            Chip::Unreadable { said } => return Err(RehearseError::ChipUnreadable { said }),
        };
        if chip != serial {
            return Err(RehearseError::AnotherCartridge {
                chip,
                typed: serial.to_string(),
            });
        }
        if let Some(known) = known_in_catalog(&self.db_file, &chip)? {
            return Err(RehearseError::KnownCartridge {
                serial: chip,
                known,
            });
        }
        let before = self.program_hash()?;
        let run = RunFolder::make(work)?;
        crate::signal::check(|| {
            "before the suite was started; the cartridge is as it was".to_string()
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&run.dir);
        })?;
        println!(
            "tapectl rehearse: the suite's folder is {}",
            run.dir.display()
        );
        let interrupted = crate::signal::is_interrupted;
        let status = match self.run_suite(&checked, device, &chip, &run, &interrupted) {
            Ok(status) => status,
            Err(e) => {
                if self.group.id().is_none() {
                    // It was never started.
                    run.remove();
                } else {
                    println!(
                        "tapectl rehearse: the suite's folder is kept: {}",
                        run.keep().display()
                    );
                }
                return Err(e);
            }
        };
        if status != 0 {
            let dir = run.keep();
            println!(
                "tapectl rehearse: not green (exit {status}); no record was written. The \
                 throwaway homes and the suite's report are in {}",
                dir.display()
            );
            return Ok(Outcome {
                status,
                kept: Some(dir),
                record: None,
            });
        }
        let recorded = self.record(&chip, &before);
        let kept = run.remove();
        let record = recorded?;
        println!(
            "tapectl rehearse: green. This build is recorded as rehearsed on this host: {}",
            record.display()
        );
        Ok(Outcome {
            status,
            kept,
            record: Some(record),
        })
    }

    fn program_hash(&self) -> Result<String, RehearseError> {
        sha256_of_file(&self.program).map_err(|e| RehearseError::SuiteNotRun {
            why: format!("{} cannot be read: {e}", self.program.display()),
        })
    }

    /// Start the suite in a process group of its own and wait until every
    /// process of it is gone. A signal here ends the group with SIGTERM
    /// (the shell stops at once, a tapectl at its next safe point); a second
    /// one kills it. A run that was interrupted never counts as green.
    fn run_suite(
        &self,
        checked: &Checked,
        device: &str,
        serial: &str,
        run: &RunFolder,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<i32, RehearseError> {
        let not_run = |why: String| RehearseError::SuiteNotRun { why };
        let made = |name: &str| -> Result<PathBuf, RehearseError> {
            let dir = run.dir.join(name);
            make_private_dir(&dir).map_err(|e| not_run(format!("{}: {e}", dir.display())))?;
            Ok(dir)
        };
        // Only the tar and the age that were checked: the folder of either
        // may hold other programs.
        let bin = made("bin")?;
        for (program, name) in [(&checked.tar, "tar"), (&checked.age, "age")] {
            std::os::unix::fs::symlink(program, bin.join(name))
                .map_err(|e| not_run(format!("{}: {e}", bin.display())))?;
        }
        let shell = &checked.bash;
        let mut command = Command::new(shell);
        command
            .arg(&checked.suite)
            .args(["--scenario", SCENARIO, "--device", device])
            .args(["--erase", "short", "--single-cartridge"])
            .args(["--i-will-lose-the-cartridge", serial])
            // Nothing is inherited that could name an archive, a config or a
            // device: no TAPECTL_ variable but these.
            .env_clear()
            .env("PATH", self.search_path(Some(&bin)))
            .env("HOME", made("home")?)
            .env("TMPDIR", made("scratch")?)
            .env("TAPECTL_BIN", &self.program)
            .env("TAPECTL_LIFECYCLE_OUT", made("suite")?)
            .current_dir(&run.dir)
            .stdin(Stdio::null())
            .process_group(0);
        for name in ["USER", "LOGNAME", "LANG", "LC_ALL", "TERM", "TZ"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if self.tape_lock == TapeLock::Own {
            command.env("TAPECTL_TAPE_LOCK", made("lock")?.join("tape.lock"));
        }
        // The hook is in place before the group exists, and the group is
        // told to it under its lock: a second signal at any moment finds
        // either no suite, or the whole of it.
        let group = self.group.clone();
        let _at_exit = crate::signal::before_exit_now(move || group.kill_and_wait());
        let mut child = self
            .group
            .start(&mut command)
            .map_err(|e| not_run(format!("{}: {e}", shell.display())))?;
        let mut asked_to_stop = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break exit_status(status),
                Ok(None) => {}
                // The second signal's hook killed it and collected it first
                // ([`SuiteGroup::kill_and_wait`]).
                Err(e) if e.raw_os_error() == Some(nix::libc::ECHILD) && interrupted() => {
                    break 128 + nix::libc::SIGKILL;
                }
                Err(e) => return Err(not_run(format!("waiting for it: {e}"))),
            }
            if interrupted() && !asked_to_stop {
                asked_to_stop = true;
                self.group.signal(nix::libc::SIGTERM);
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        // What the shell left behind may still have the tape.
        let interrupted = asked_to_stop || interrupted();
        if self.group.alive() {
            self.group.signal(nix::libc::SIGTERM);
            println!(
                "tapectl rehearse: waiting for the suite's last command to let go of the drive"
            );
            while self.group.alive() {
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        self.group.over();
        Ok(if interrupted && status == 0 {
            crate::signal::EXIT_SIGNALLED_TWICE
        } else {
            status
        })
    }

    /// Write the record of a green run, for the program that was run: one
    /// replaced meanwhile has none.
    fn record(&self, serial: &str, before: &str) -> Result<PathBuf, RehearseError> {
        let no_record = |why: String| RehearseError::NoRecord { why };
        if self.program_hash().ok().as_deref() != Some(before) {
            return Err(no_record(format!(
                "{} was replaced while the suite ran",
                self.program.display()
            )));
        }
        if !self.state_dir.is_dir() {
            return Err(no_record(format!(
                "the state folder {} is not there",
                self.state_dir.display()
            )));
        }
        let file = rehearsal_record_file(&self.state_dir, before);
        let dir = file.parent().unwrap_or(&self.state_dir);
        let record = RehearsalRecord {
            at: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            serial: serial.to_string(),
            version: self.version.clone(),
            host: self.host.clone(),
        };
        let write = || -> std::io::Result<()> {
            if !dir.is_dir() {
                std::fs::create_dir(dir)?;
            }
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(record.to_text().as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(&file).map_err(|e| e.error)?;
            std::fs::File::open(dir)?.sync_all()
        };
        write().map_err(|e| no_record(format!("{}: {e}", file.display())))?;
        Ok(file)
    }

    /// `old`: the folders earlier rehearsals left in `work`, but for the
    /// newest, oldest first. One whose rehearsal still runs is not among
    /// them. A work folder that is not there has none.
    pub fn old_runs(&self, work: &Path) -> Vec<OldRun> {
        let mut names = finished_runs(work);
        names.pop();
        names
            .into_iter()
            .map(|name| OldRun {
                bytes: bytes_below(&work.join(&name)),
                name,
            })
            .collect()
    }

    /// `tidy`: remove the folders `names` of `work`. Each must be one
    /// [`Side::old_runs`] would list now; one that is not stops it before
    /// anything is removed.
    pub fn tidy(&self, work: &Path, names: &[String]) -> Result<(), RehearseError> {
        let mut old = finished_runs(work);
        old.pop();
        if let Some(name) = names.iter().find(|name| !old.contains(name)) {
            return Err(RehearseError::NotARunFolder {
                name: name.clone(),
                work: work.to_path_buf(),
            });
        }
        for name in names {
            let dir = work.join(name);
            // Links are removed, never followed.
            std::fs::remove_dir_all(&dir).map_err(|e| RehearseError::WorkFolder {
                dir,
                why: e.to_string(),
            })?;
        }
        Ok(())
    }
}

/// How often the suite is looked at.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a killed group is waited for. A process inside a tape command
/// ends only when the drive answers.
const KILL_WAIT: Duration = Duration::from_secs(20);

fn own_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn exit_status(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// The process group the suite runs in, shared with the hook of a second
/// signal. `None`: there is none.
#[derive(Debug, Clone, Default)]
struct SuiteGroup(Arc<Mutex<Option<i32>>>);

impl SuiteGroup {
    fn id(&self) -> std::sync::MutexGuard<'_, Option<i32>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn start(&self, command: &mut Command) -> std::io::Result<std::process::Child> {
        let mut id = self.id();
        let child = command.spawn()?;
        *id = i32::try_from(child.id()).ok();
        Ok(child)
    }

    fn over(&self) {
        *self.id() = None;
    }

    /// Send `signal` to every process of the group; whether there was one.
    /// Signal 0 only asks.
    fn signal(&self, signal: i32) -> bool {
        match *self.id() {
            // SAFETY: kill(2) takes two integers and touches no memory. The
            // id is a group this process made, above 1.
            Some(group) if group > 1 => unsafe { nix::libc::kill(-group, signal) == 0 },
            _ => false,
        }
    }

    fn alive(&self) -> bool {
        self.signal(0)
    }

    /// For a second signal: this process ends next, and its drive lock with
    /// it, so the suite is ended first.
    fn kill_and_wait(&self) {
        let since = Instant::now();
        // The suite's shell stays a zombie of this process, whose main
        // thread may or may not collect it: collected here too.
        while self.signal(nix::libc::SIGKILL) {
            if let Some(group) = *self.id() {
                let mut status = 0;
                // SAFETY: waitpid(2) writes one integer, into `status`.
                unsafe { nix::libc::waitpid(group, &mut status, nix::libc::WNOHANG) };
            }
            if since.elapsed() > KILL_WAIT {
                let _ = writeln!(
                    std::io::stderr(),
                    "tapectl rehearse: the suite's last command is still inside the drive; it \
                     ends when the drive answers. Leave the drive alone until then"
                );
                return;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

/// `mkdir` with mode 0700: the throwaway homes hold keys, if only a test's.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

/// One run's own folder in the work folder.
struct RunFolder {
    dir: PathBuf,
    /// Held while the run lasts, so that no other one tidies it away.
    lock: Flock<std::fs::File>,
}

impl RunFolder {
    /// Make one in `work`, which is made too when only its last part is
    /// missing: a missing parent may be an unmounted disk.
    fn make(work: &Path) -> Result<RunFolder, RehearseError> {
        let refuse = |dir: &Path, why: String| RehearseError::WorkFolder {
            dir: dir.to_path_buf(),
            why,
        };
        if !work.exists() {
            make_private_dir(work).map_err(|e| {
                refuse(
                    work,
                    match e.kind() {
                        std::io::ErrorKind::NotFound => NO_PARENT.to_string(),
                        _ => e.to_string(),
                    },
                )
            })?;
        }
        let dir = work.join(format!(
            "{RUN_PREFIX}{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S%3f"),
            std::process::id()
        ));
        make_private_dir(&dir).map_err(|e| refuse(work, e.to_string()))?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(RUN_LOCK))
            .map_err(|e| refuse(&dir, e.to_string()))?;
        let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, e)| refuse(&dir, e.to_string()))?;
        Ok(RunFolder { dir, lock })
    }

    /// The run is over and its folder stays.
    fn keep(self) -> PathBuf {
        drop(self.lock);
        self.dir
    }

    /// The run is over and its folder goes. One that cannot be removed is
    /// named, and is what this returns.
    fn remove(self) -> Option<PathBuf> {
        match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => None,
            Err(e) => {
                println!(
                    "tapectl rehearse: {} could not be removed ({e}); remove it yourself",
                    self.dir.display()
                );
                Some(self.keep())
            }
        }
    }
}

/// Whether `name` is one [`RunFolder::make`] gives.
fn is_run_name(name: &str) -> bool {
    name.strip_prefix(RUN_PREFIX).is_some_and(|rest| {
        let parts: Vec<&str> = rest.split('-').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    })
}

/// The folders of rehearsals that are over in `work`, oldest first: a real
/// folder (no link), this account's own, with a run's name, that no running
/// rehearsal holds.
fn finished_runs(work: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(work) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            std::fs::symlink_metadata(entry.path())
                .is_ok_and(|meta| meta.is_dir() && meta.uid() == own_uid())
        })
        .filter(
            |entry| match std::fs::File::open(entry.path().join(RUN_LOCK)) {
                Ok(file) => Flock::lock(file, FlockArg::LockExclusiveNonblock).is_ok(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            },
        )
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_run_name(name))
        .collect();
    // The time comes first in a name.
    names.sort();
    names
}

/// The bytes of every file below `dir`; no link is followed, and what cannot
/// be read is not counted.
fn bytes_below(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = std::fs::symlink_metadata(entry.path()).ok()?;
            Some(if meta.is_dir() {
                bytes_below(&entry.path())
            } else {
                meta.len()
            })
        })
        .sum()
}

// ── The hidden command ───────────────────────────────────────────────────

/// What `tapectl setup-service rehearse ...` does: the lines the operator's
/// half sends, as the service user's half takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceAction {
    /// [`Side::check`] and [`Side::check_work`]. Prints nothing; exits 0 when
    /// all is there.
    Check {
        work: PathBuf,
        suite: Option<PathBuf>,
    },
    /// [`Side::look`]. Prints a [`Chip`] as JSON.
    Look { device: String },
    /// [`Side::run`]. **Erases the cartridge.** Its exit status is the
    /// suite's.
    Run {
        device: String,
        serial: String,
        work: PathBuf,
        suite: Option<PathBuf>,
    },
    /// [`Side::old_runs`]. Prints a list of [`OldRun`] as JSON.
    Old { work: PathBuf },
    /// [`Side::tidy`].
    Tidy { work: PathBuf, names: Vec<String> },
}

/// `action` as the arguments of tapectl that the operator's half sends.
pub fn service_args(action: &ServiceAction) -> Vec<String> {
    let mut args = vec!["setup-service".to_string(), "rehearse".to_string()];
    let mut push = |words: &[&str]| args.extend(words.iter().map(|w| w.to_string()));
    let text = |path: &Path| path.to_string_lossy().into_owned();
    match action {
        ServiceAction::Check { work, suite } => {
            push(&["check", "--work", &text(work)]);
            if let Some(suite) = suite {
                push(&["--suite", &text(suite)]);
            }
        }
        ServiceAction::Look { device } => push(&["look", "--device", device]),
        ServiceAction::Run {
            device,
            serial,
            work,
            suite,
        } => {
            push(&["run", "--device", device, "--serial", serial]);
            push(&["--work", &text(work)]);
            if let Some(suite) = suite {
                push(&["--suite", &text(suite)]);
            }
        }
        ServiceAction::Old { work } => push(&["old", "--work", &text(work)]),
        ServiceAction::Tidy { work, names } => {
            push(&["tidy", "--work", &text(work)]);
            for name in names {
                push(&[name]);
            }
        }
    }
    args
}

/// Do `action` as the account that has the archive: its exit status. An
/// answer goes to `out`.
pub fn serve(
    side: &Side,
    action: &ServiceAction,
    out: &mut dyn Write,
) -> Result<i32, RehearseError> {
    let mut answer = |text: String| {
        writeln!(out, "{text}")
            .map(|()| 0)
            .map_err(|e| RehearseError::Stopped(e.into()))
    };
    match action {
        ServiceAction::Check { work, suite } => {
            side.check(suite.as_deref())?;
            side.check_work(work).map(|()| 0)
        }
        ServiceAction::Look { device } => {
            let chip = side.look(device)?;
            answer(serde_json::to_string(&chip).expect("plain data is JSON"))
        }
        ServiceAction::Run {
            device,
            serial,
            work,
            suite,
        } => Ok(side.run(device, serial, work, suite.as_deref())?.status),
        ServiceAction::Old { work } => {
            answer(serde_json::to_string(&side.old_runs(work)).expect("plain data is JSON"))
        }
        ServiceAction::Tidy { work, names } => side.tidy(work, names).map(|()| 0),
    }
}

// ── Questions ────────────────────────────────────────────────────────────

/// Where a question's answer comes from: the terminal, or a test's list.
pub trait Answers {
    /// The next line typed, without its end; an error when there is none, or
    /// when a signal came first.
    fn line(&mut self) -> Result<String, TapectlError>;
}

/// Lines from a file descriptor, given up when a signal comes: a read of the
/// terminal would go on waiting through a first Ctrl-C, with the timer
/// stopped.
pub struct Typed(std::fs::File);

impl Typed {
    /// This process's stdin.
    pub fn stdin() -> std::io::Result<Typed> {
        use std::os::fd::AsFd;
        Ok(Typed(std::io::stdin().as_fd().try_clone_to_owned()?.into()))
    }
}

impl Answers for Typed {
    fn line(&mut self) -> Result<String, TapectlError> {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        let mut line = Vec::new();
        loop {
            crate::signal::check(|| "at a question; nothing was erased".to_string())?;
            let mut ready = nix::libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: nix::libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd, which outlives the call.
            let n = unsafe { nix::libc::poll(&mut ready, 1, 200) };
            if n <= 0 {
                // Nothing yet, or a signal cut the wait short.
                continue;
            }
            let mut byte = [0u8];
            match self.0.read(&mut byte) {
                Ok(0) => {
                    return Err(TapectlError::Other(
                        "stdin closed at a question; nothing was erased".to_string(),
                    ))
                }
                Ok(_) if byte[0] == b'\n' => {
                    return Ok(String::from_utf8_lossy(&line).trim().to_string())
                }
                Ok(_) => line.push(byte[0]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// The person at the terminal.
struct Person<'a> {
    answers: &'a mut dyn Answers,
    transcript: &'a Transcript,
}

impl Person<'_> {
    fn ask(&mut self, question: &str) -> Result<String, RehearseError> {
        print!("{question}: ");
        let _ = std::io::stdout().flush();
        let answer = self.answers.line()?;
        self.transcript.note(&format!("{question}: {answer}"));
        Ok(answer)
    }

    fn yes(&mut self, question: &str) -> Result<bool, RehearseError> {
        loop {
            match self
                .ask(&format!("{question} [Y/n]"))?
                .to_ascii_lowercase()
                .as_str()
            {
                "" | "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => self.transcript.say("  (y or n)"),
            }
        }
    }

    /// The serial of the cartridge to erase, typed. It has no default, and
    /// Enter alone is asked again.
    fn serial(&mut self) -> Result<Word, RehearseError> {
        loop {
            let typed = self.ask("Type the serial of the cartridge to erase")?;
            if typed.is_empty() {
                self.transcript
                    .say("  (the serial is needed; Ctrl-C stops here, with nothing erased)");
                continue;
            }
            return Ok(Word::new("the serial", &typed)?);
        }
    }
}

// ── The operator's half ──────────────────────────────────────────────────

/// What a rehearsal was asked for, each value checked by its type.
#[derive(Debug, Clone)]
pub struct Request {
    /// How answers are taken.
    pub mode: Mode,
    /// `--device`.
    pub device: CheckedPath,
    /// `--serial`: the answer under `--yes`. Without `--yes` the serial is
    /// typed all the same, and must be this one.
    pub serial: Option<Word>,
    /// `--work`.
    pub work: Option<CheckedPath>,
    /// `--suite`.
    pub suite: Option<CheckedPath>,
}

impl Request {
    /// What can be refused before anything is looked at.
    fn refuse_early(&self) -> Result<(), RehearseError> {
        if self.mode == Mode::Yes && self.serial.is_none() {
            return Err(RehearseError::SerialNotNamed);
        }
        Ok(())
    }

    fn suite(&self) -> Option<PathBuf> {
        self.suite.as_ref().map(|s| s.as_path().to_path_buf())
    }

    fn check(&self, work: &Path) -> ServiceAction {
        ServiceAction::Check {
            work: work.to_path_buf(),
            suite: self.suite(),
        }
    }

    fn look(&self) -> ServiceAction {
        ServiceAction::Look {
            device: self.device.as_str().to_string(),
        }
    }

    fn run(&self, serial: &str, work: &Path) -> ServiceAction {
        ServiceAction::Run {
            device: self.device.as_str().to_string(),
            serial: serial.to_string(),
            work: work.to_path_buf(),
            suite: self.suite(),
        }
    }
}

/// The half that has the archive, as the asking half reaches it.
trait Reach {
    fn look(&mut self, request: &Request) -> Result<Chip, RehearseError>;
    fn run(&mut self, request: &Request, serial: &str, work: &Path) -> Result<i32, RehearseError>;
    fn old(&mut self, work: &Path) -> Result<Vec<OldRun>, RehearseError>;
    fn tidy(&mut self, work: &Path, names: Vec<String>) -> Result<(), RehearseError>;
}

/// Through sudo, as the service user.
struct ThroughHost<'a>(&'a mut dyn Host);

impl ThroughHost<'_> {
    fn ok(&mut self, action: &ServiceAction) -> Result<String, RehearseError> {
        let args = service_args(action);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.0.service(&args)?;
        if !out.success() {
            return Err(RehearseError::ServiceRefused {
                line: self.0.service_line(&args),
                status: out.status,
            });
        }
        Ok(out.stdout)
    }

    fn answer<T: serde::de::DeserializeOwned>(
        &mut self,
        action: &ServiceAction,
    ) -> Result<T, RehearseError> {
        let text = self.ok(action)?;
        serde_json::from_str(text.trim()).map_err(|e| {
            let args = service_args(action);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            RehearseError::NotTheAnswer {
                line: self.0.service_line(&args),
                why: e.to_string(),
            }
        })
    }
}

impl Reach for ThroughHost<'_> {
    fn look(&mut self, request: &Request) -> Result<Chip, RehearseError> {
        self.answer(&request.look())
    }

    fn run(&mut self, request: &Request, serial: &str, work: &Path) -> Result<i32, RehearseError> {
        let args = service_args(&request.run(serial, work));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        Ok(self.0.service_terminal(&args)?)
    }

    fn old(&mut self, work: &Path) -> Result<Vec<OldRun>, RehearseError> {
        self.answer(&ServiceAction::Old {
            work: work.to_path_buf(),
        })
    }

    fn tidy(&mut self, work: &Path, names: Vec<String>) -> Result<(), RehearseError> {
        self.ok(&ServiceAction::Tidy {
            work: work.to_path_buf(),
            names,
        })
        .map(|_| ())
    }
}

/// In this process.
impl Reach for &Side {
    fn look(&mut self, request: &Request) -> Result<Chip, RehearseError> {
        Side::look(self, request.device.as_str())
    }

    fn run(&mut self, request: &Request, serial: &str, work: &Path) -> Result<i32, RehearseError> {
        let suite = request.suite();
        Ok(Side::run(
            self,
            request.device.as_str(),
            serial,
            work,
            suite.as_deref(),
        )?
        .status)
    }

    fn old(&mut self, work: &Path) -> Result<Vec<OldRun>, RehearseError> {
        Ok(self.old_runs(work))
    }

    fn tidy(&mut self, work: &Path, names: Vec<String>) -> Result<(), RehearseError> {
        Side::tidy(self, work, &names)
    }
}

fn stop_here(at: &str) -> Result<(), RehearseError> {
    Ok(crate::signal::check(|| {
        format!("{at}; nothing was erased")
    })?)
}

/// Look at the cartridge, have its serial typed, and run the suite.
fn name_and_run(
    reach: &mut dyn Reach,
    request: &Request,
    work: &Path,
    person: &mut Person,
) -> Result<i32, RehearseError> {
    let chip = match reach.look(request)? {
        Chip::Serial { serial } => {
            person.transcript.say(&format!(
                "The cartridge in the drive is {serial}, by its own chip."
            ));
            Some(serial)
        }
        Chip::NotReady { said } => return Err(RehearseError::DriveNotReady { said }),
        Chip::Unreadable { said } => {
            // It is read again before anything is erased, and refused there
            // if it still gives no serial.
            person.transcript.say(&format!(
                "The cartridge's chip could not be read now: {said}"
            ));
            None
        }
    };
    stop_here("before the serial was given")?;
    let given = request.serial.as_ref();
    let serial = match (request.mode, given) {
        (Mode::Yes, Some(serial)) => serial.clone(),
        (Mode::Ask, _) => {
            person.transcript.say(
                "EVERYTHING ON THIS CARTRIDGE WILL BE ERASED. Use a test cartridge this \
                 archive has never used.",
            );
            person.serial()?
        }
        _ => return Err(RehearseError::SerialNotNamed),
    };
    let mismatch = |other: &str| RehearseError::AnotherCartridge {
        chip: other.to_string(),
        typed: serial.as_str().to_string(),
    };
    if let Some(chip) = chip.filter(|chip| chip != serial.as_str()) {
        return Err(mismatch(&chip));
    }
    if let Some(given) = given.filter(|given| *given != &serial) {
        return Err(RehearseError::Stopped(TapectlError::Other(format!(
            "--serial says {} and the serial typed was {}: nothing was erased",
            given.as_str(),
            serial.as_str()
        ))));
    }
    stop_here("before the suite was started")?;
    reach.run(request, serial.as_str(), work)
}

/// List what earlier rehearsals left, and remove it on a typed word (the
/// guarantees ledger's G22); under `--yes` it is only listed. Nothing here
/// changes how the rehearsal ended.
fn offer_tidy(reach: &mut dyn Reach, mode: Mode, work: &Path, person: &mut Person) {
    let old = match reach.old(work) {
        Ok(old) if !old.is_empty() => old,
        _ => return,
    };
    let transcript = person.transcript;
    transcript.say(&format!(
        "Earlier rehearsals left these folders in {} (the newest is not listed):",
        work.display()
    ));
    for run in &old {
        let bytes = i64::try_from(run.bytes).unwrap_or(i64::MAX);
        transcript.say(&format!(
            "    {}  {}",
            run.name,
            crate::util::format_bytes_binary(bytes)
        ));
    }
    if mode != Mode::Ask {
        transcript.say("They stay: --yes never removes them.");
        return;
    }
    let answer = person.ask(&format!(
        "Type {TIDY_WORD} to remove them; Enter keeps them"
    ));
    if !matches!(&answer, Ok(word) if word == TIDY_WORD) {
        transcript.say("They stay.");
        return;
    }
    match reach.tidy(work, old.into_iter().map(|run| run.name).collect()) {
        Ok(()) => transcript.say("Removed."),
        Err(e) => transcript.say(&format!("Not removed: {e}")),
    }
}

/// The timer that was stopped and is owed a start, shared with the hook of a
/// second signal. Its lock is held while the start runs, so the process never
/// ends in the middle of one.
#[derive(Clone, Default)]
struct TimerOwed(Arc<Mutex<bool>>);

impl TimerOwed {
    fn lock(&self) -> std::sync::MutexGuard<'_, bool> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Start the timer with `start` when it is owed: `false` when it is still
    /// owed after that.
    fn settle(&self, start: impl FnOnce() -> bool) -> bool {
        let mut owed = self.lock();
        if *owed {
            *owed = !start();
        }
        !*owed
    }
}

/// Starts the timer that is still owed when the operator's half unwinds from a
/// panic (stdout on a full disk is one), which returns to no one who would.
struct StartWhenLost {
    owed: TimerOwed,
    start: Option<Box<dyn FnOnce() -> bool + Send>>,
}

impl Drop for StartWhenLost {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        if let Some(start) = self.start.take() {
            self.owed.settle(start);
        }
    }
}

/// What systemd says of `unit`: `active`, `inactive`, ....
fn is_active(host: &mut dyn Host, unit: &str) -> Result<String, HostError> {
    Ok(host
        .look(&["systemctl", "is-active", unit])?
        .stdout
        .trim()
        .to_string())
}

/// Whether a unit in `state` has work under way.
fn is_running(state: &str) -> bool {
    matches!(
        state,
        "active" | "activating" | "deactivating" | "reloading" | "refreshing"
    )
}

fn refuse_a_running_poll(host: &mut dyn Host) -> Result<(), RehearseError> {
    let unit = Unit::DrivePoll.service();
    let state = is_active(host, &unit)?;
    if is_running(&state) {
        return Err(RehearseError::PollRunning { unit, state });
    }
    Ok(())
}

/// The work folder on a host with a system archive: `--work`, else what
/// `/etc/default/tapectl` names, else the package's.
fn system_work(host: &dyn Host, request: &Request) -> Result<CheckedPath, RehearseError> {
    if let Some(work) = &request.work {
        return Ok(work.clone());
    }
    let places = host.places();
    let named = host
        .read(&places.defaults_file())
        .and_then(|text| defaults_value(&text, WORK_KEY))
        .filter(|value| !value.is_empty());
    Ok(match named {
        Some(value) => CheckedPath::new(WORK_KEY, &value)?,
        None => CheckedPath::new("--work", &places.rehearsal_work_dir().to_string_lossy())?,
    })
}

/// `tapectl rehearse` on a host with a system archive, run by an operator:
/// the exit status, which is the suite's when it ran.
///
/// The drive poll's timer is stopped only when it is running, and then is
/// started again however this ends: the suite's end, a refusal, an error, a
/// first signal (every wait here ends on one) and a second
/// ([`crate::signal::before_exit_now`]).
pub fn operate(
    host: &mut dyn Host,
    request: &Request,
    answers: &mut dyn Answers,
    transcript: &Transcript,
) -> Result<i32, RehearseError> {
    request.refuse_early()?;
    let side = service_side(host)?;
    if side != ServiceSide::Ready {
        return Err(RehearseError::ServiceSideNotReady { side });
    }
    let work = system_work(host, request)?;
    let work = work.as_path();
    let timer = Unit::DrivePoll.timer();
    let stop = ["systemctl", "stop", timer.as_str()];
    let start = ["systemctl", "start", timer.as_str()];
    let runs = is_running(&is_active(host, &timer)?);

    if request.mode == Mode::DryRun {
        let serial = request
            .serial
            .as_ref()
            .map_or("SERIAL-AS-TYPED", Word::as_str);
        let service = |action: &ServiceAction| {
            let args = service_args(action);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            host.service_line(&args)
        };
        let mut lines = vec![service(&request.check(work))];
        lines.extend(runs.then(|| host.root_line(&stop)));
        lines.push(service(&request.look()));
        lines.push(service(&request.run(serial, work)));
        lines.extend(runs.then(|| host.root_line(&start)));
        transcript.say("A dry run: nothing is run and nothing is erased. It would run, in order:");
        for line in lines {
            transcript.say(&format!("    {line}"));
        }
        return Ok(0);
    }

    let mut person = Person {
        answers,
        transcript,
    };
    ThroughHost(host).ok(&request.check(work))?;
    refuse_a_running_poll(host)?;
    if !runs {
        let status = name_and_run(&mut ThroughHost(host), request, work, &mut person)?;
        if !crate::signal::is_interrupted() {
            offer_tidy(&mut ThroughHost(host), request.mode, work, &mut person);
        }
        return Ok(status);
    }

    transcript.say(
        "The drive poll's timer is running. It is stopped for the rehearsal and started again \
         after it, however it ends:",
    );
    transcript.say(&format!("    {}", host.root_line(&stop)));
    transcript.say(&format!("    {}", host.root_line(&start)));
    if request.mode == Mode::Ask && !person.yes("Go on?")? {
        return Err(RehearseError::Declined);
    }
    stop_here("before the timer was stopped")?;

    let owed = TimerOwed::default();
    let start_line = host.root_line(&start);
    let _at_exit = {
        let owed = owed.clone();
        let start_it = host.root_at_exit(&start);
        let line = start_line.clone();
        crate::signal::before_exit_now(move || {
            if !owed.settle(start_it) {
                let _ = writeln!(
                    std::io::stderr(),
                    "tapectl rehearse: the drive poll's timer could not be started again. Start \
                     it yourself:\n    {line}"
                );
            }
        })
    };
    let _lost = StartWhenLost {
        owed: owed.clone(),
        start: Some(host.root_at_exit(&start)),
    };
    let _sudo = host.keep_sudo();
    // Owed before it is stopped: a stop that was cut short may have worked.
    *owed.lock() = true;
    let ended = stop_and_run(host, &stop, request, work, &mut person);
    // Still owed when this fails: a second signal that came meanwhile, and
    // ended this start with it, has the hook try once more.
    let mut why = String::new();
    let started = owed.settle(|| {
        why = match host.root(&start, "the drive poll goes on") {
            Ok(out) if out.success() => return true,
            Ok(out) => format!("systemctl exited {}", out.status),
            Err(e) => e.to_string(),
        };
        // A sudo that refused this start refused the stop too, as a rule, and
        // the timer never stopped. This needs no sudo.
        is_active(host, &timer).is_ok_and(|state| state == "active")
    });
    if !started {
        let before = match &ended {
            Ok(0) => "the rehearsal was green and is recorded; ".to_string(),
            Ok(status) => format!("the rehearsal was not green (exit {status}); "),
            Err(e) => format!("{e}\nand "),
        };
        return Err(RehearseError::TimerNotStarted {
            before,
            why,
            line: start_line,
        });
    }
    let status = ended?;
    if !crate::signal::is_interrupted() {
        offer_tidy(&mut ThroughHost(host), request.mode, work, &mut person);
    }
    Ok(status)
}

/// All that happens with the timer stopped. Whatever this returns, the
/// caller starts the timer again.
fn stop_and_run(
    host: &mut dyn Host,
    stop: &[&str],
    request: &Request,
    work: &Path,
    person: &mut Person,
) -> Result<i32, RehearseError> {
    let out = host.root(stop, "no poll may reach the drive during a rehearsal")?;
    if !out.success() {
        return Err(RehearseError::TimerNotStopped {
            line: host.root_line(stop),
            status: out.status,
        });
    }
    // The timer may have fired between the first look and the stop.
    refuse_a_running_poll(host)?;
    name_and_run(&mut ThroughHost(host), request, work, person)
}

/// `tapectl rehearse` in a home of one's own: the same checks and the same
/// suite in this process, with no sudo and no timer. `default_work` is the
/// work folder without `--work`.
pub fn alone(
    side: &Side,
    request: &Request,
    default_work: &Path,
    answers: &mut dyn Answers,
    transcript: &Transcript,
) -> Result<i32, RehearseError> {
    request.refuse_early()?;
    let work = request
        .work
        .as_ref()
        .map_or(default_work, CheckedPath::as_path);
    side.check(request.suite().as_deref())?;
    if request.work.is_some() {
        side.check_work(work)?;
    }
    if request.mode == Mode::DryRun {
        let serial = request
            .serial
            .as_ref()
            .map_or("the serial you type", Word::as_str);
        transcript.say(&format!(
            "A dry run: nothing is erased. It would read the chip of the cartridge in {}, \
             refuse it unless it is {serial} and the catalog {} does not know it, then ERASE it \
             and run the suite's {SCENARIO} scenario in {}",
            request.device.as_str(),
            side.db_file.display(),
            work.display()
        ));
        return Ok(0);
    }
    if let (None, Some(parent)) = (&request.work, default_work.parent()) {
        // An account's own cache folder may never have been made.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| RehearseError::WorkFolder {
                dir: parent.to_path_buf(),
                why: e.to_string(),
            })?;
        side.check_work(work)?;
    }
    let mut person = Person {
        answers,
        transcript,
    };
    let mut reach = side;
    let status = name_and_run(&mut reach, request, work, &mut person)?;
    if !crate::signal::is_interrupted() {
        offer_tidy(&mut reach, request.mode, work, &mut person);
    }
    Ok(status)
}

/// The tape lock of a home of one's own: the host's folder when it is this
/// account's, so that every tape script of the host is kept out, else one of
/// the run's own.
pub fn own_tape_lock(places: &SystemPlaces) -> TapeLock {
    let dir = places.run_dir();
    let ours = std::fs::symlink_metadata(&dir)
        .is_ok_and(|m| m.is_dir() && m.uid() == own_uid() && m.permissions().mode() & 0o022 == 0);
    if ours {
        TapeLock::Host(dir)
    } else {
        TapeLock::Own
    }
}

/// The work folder of an account with a home of its own:
/// `$XDG_CACHE_HOME/tapectl/rehearsal`, else `~/.cache/tapectl/rehearsal`.
pub fn own_work_dir(xdg_cache: Option<&OsStr>, home: &Path) -> PathBuf {
    xdg_cache
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home.join(".cache"))
        .join("tapectl")
        .join("rehearsal")
}

#[cfg(test)]
mod tests;
