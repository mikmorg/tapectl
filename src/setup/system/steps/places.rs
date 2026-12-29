//! Step 3 of 13, `places`: places.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: asks the state, logs, staging and backup folders (defaults of 3.2).
//! > For each: a folder whose **parent** is missing is refused as an unmounted
//! > filesystem; a missing last component is made, the service user's, 0700
//! > (logs 2750 with the group); an existing folder of another owner or mode is
//! > refused, never changed in silence (R2 2.3); each ancestor the service user
//! > cannot traverse gets `u:tapectl:x` after one yes. Refuses a backup folder
//! > inside the state folder; one on the state folder's filesystem is warned
//! > about and asked once, as `setup` does today (a one-disk host has no other).
//! > The staging default is `<state>/staging`, with how much room a unit needs
//! > said. Writes `[paths]`, `[staging] directory` and `[ops] group` into
//! > `/etc/tapectl/config.toml`, the drop-ins and `/etc/default/tapectl`
//! >
//! > Done when: config.toml names them and they pass the same checks
//! >
//! > Was: 5, 7, 14, home2-prep 3 to 5
//!
//! Everything is looked at before anything is made: the mount points the
//! answers file names, each folder and the ones above it, what the config and
//! `/etc/default/tapectl` name already. Then every line root runs is shown,
//! and there is one yes.
//!
//! The order of the work is the order a stopped run can go on from: the
//! folders come before the config that names them, since a folder the config
//! names and that is gone is never made again (the guarantees ledger's G1).
//!
//! Beyond that row, the operators get the same right to pass on the way to
//! the logs, which they read (plan 3.2; `first-run.sh`'s step 7 gave it), and
//! a right to pass is written so that an ACL's mask lets no one else in
//! unasked ([`Acl::opening`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::super::answers::{Answer, Source, DEFAULT_TAPE_IONICE};
use super::super::host::{Account, HostError, Output};
use super::super::host_files::{defaults_with, unit_dropin, PollPriority};
use super::super::places::{Unit, OPS_GROUP, SERVICE_GROUP, SERVICE_USER};
use super::super::service::DirProbe;
use super::super::state::{CatalogState, NotTheDocument};
use super::super::values::{backup_outside_state, CheckedPath, TapePriority, ValueError};
use super::super::{ServiceSide, SetupError};
use super::host::present;
use super::{Cx, Step, StepError, StepState};
use crate::config::{PathsConfig, TapectlPaths};
use crate::setup::Mode;

const BACKUP_KEY: &str = "TAPECTL_BACKUP_DIR";
const ANSWERS_KEY: &str = "TAPECTL_SETUP_ANSWERS";

/// Step 3, `places`.
pub struct Places;

// ── The four folders ─────────────────────────────────────────────────────

/// One of the folders this step sees to, in the order it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// The catalog and the keys.
    State,
    /// The session logs.
    Logs,
    /// The encrypted slices on their way to a tape.
    Staging,
    /// The daily copies of the catalog.
    Backup,
}

impl Role {
    const ALL: [Role; 4] = [Role::State, Role::Logs, Role::Staging, Role::Backup];

    fn noun(self) -> &'static str {
        match self {
            Role::State => "state folder",
            Role::Logs => "logs folder",
            Role::Staging => "staging folder",
            Role::Backup => "backup folder",
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Role::State => "--state",
            Role::Logs => "--logs",
            Role::Staging => "--staging",
            Role::Backup => "--backup-dir",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.noun())
    }
}

/// The group and the mode a folder is to have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Want {
    group: &'static str,
    mode: u32,
}

const PRIVATE: Want = Want {
    group: SERVICE_GROUP,
    mode: 0o700,
};
const SHARED: Want = Want {
    group: OPS_GROUP,
    mode: 0o2750,
};

/// Why step 3 stops before it changes anything (but [`PlaceRefusal::StillClosed`],
/// which is found after).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlaceRefusal {
    /// A `requires-mount` path of the answers file is no mount point.
    #[error(
        "{} {} not mounted, and the answers file says this host's folders need {}: nothing was \
         made, since it would be made on the filesystem below. Mount {}, then run setup again",
        list(mounts), if mounts.len() == 1 { "is" } else { "are" }, it(mounts), it(mounts)
    )]
    NotMounted {
        /// Every one that is not.
        mounts: Vec<PathBuf>,
    },

    /// A folder this host's own files name is gone (the ledger's G1).
    #[error(
        "{} names {} as this host's {role}, and {} is not there: is its filesystem mounted? Mount \
         it and run setup again. Setup never makes a folder the host names already. If it was \
         removed on purpose: `sudo install -d -m {mode:04o} -o {SERVICE_USER} -g {group} {}`",
        file.display(), dir.display(), missing.display(), dir.display()
    )]
    NamedFolderGone {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
        /// The first part of its path that is not there.
        missing: PathBuf,
        /// The file that names it.
        file: PathBuf,
        /// The group it should have.
        group: &'static str,
        /// The mode it should have.
        mode: u32,
    },

    /// More than the folder itself is missing.
    #[error(
        "the {role} {} cannot be made: {} is not there. Is its filesystem mounted? Mount it and \
         run setup again. If the folder belongs on this filesystem, make the one above it first \
         (`sudo mkdir -p {}`), or name another with {}",
        dir.display(), missing.display(), dir.parent().unwrap_or(dir).display(), role.flag()
    )]
    ParentMissing {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
        /// The first part of its path that is not there.
        missing: PathBuf,
    },

    /// Something that is no folder is in the way.
    #[error("the {role} {} cannot be used: {} is not a folder. Name another with {}", dir.display(), what.display(), role.flag())]
    NotAFolder {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
        /// The part of its path that is not one.
        what: PathBuf,
    },

    /// The folder is there with another owner, group or mode. It is never
    /// changed.
    #[error(
        "the {role} {} is there, {found}, and has to be {SERVICE_USER}:{group}, mode {mode:04o}. \
         Setup does not change a folder it did not make. Look at what is in it, then `sudo chown \
         {SERVICE_USER}:{group} {}` and `sudo chmod {mode:04o} {}`, or name another with {}",
        dir.display(), dir.display(), dir.display(), role.flag()
    )]
    AnotherOwnerOrMode {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
        /// What it has.
        found: String,
        /// The group it should have.
        group: &'static str,
        /// The mode it should have.
        mode: u32,
    },

    /// It is the service user's and cannot be written.
    #[error(
        "{SERVICE_USER} cannot write in the {role} {}, though it is {SERVICE_USER}'s: is its \
         filesystem mounted read-only? `findmnt -T {}` says",
        dir.display(), dir.display()
    )]
    ReadOnly {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
    },

    /// A link is on the way to a folder, where the service user or the
    /// operator cannot follow it.
    #[error(
        "the {role} {} is reached through the link {}, and what is behind it is closed: name the \
         folder by its own path with {} (`sudo readlink -f {}` gives it)",
        dir.display(), link.display(), role.flag(), dir.display()
    )]
    ThroughALink {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
        /// The link.
        link: PathBuf,
    },

    /// Two of the four are one folder.
    #[error("the {first} and the {second} are both {}: name another for one of them ({}, {})", dir.display(), first.flag(), second.flag())]
    SamePlace {
        /// The first.
        first: Role,
        /// The second.
        second: Role,
        /// The folder.
        dir: PathBuf,
    },

    /// The folder was made or opened, and the service user still cannot
    /// use it.
    #[error(
        "{SERVICE_USER} still cannot use the {role} {}: {found}. `sudo -u {SERVICE_USER} ls -ld \
         {}` shows what it sees. Put that right, then run setup again",
        dir.display(), dir.display()
    )]
    StillClosed {
        /// Which folder.
        role: Role,
        /// The folder.
        dir: PathBuf,
        /// What the probe said.
        found: String,
    },

    /// The host has an archive, and the answers ask for its state folder
    /// elsewhere.
    #[error(
        "this host's archive is, or may be, in {}, and {} was given as the state folder. Setup \
         does not move an archive. To leave it there, give no other state folder (`--state {}`). \
         To move it, by hand: stop the three tapectl timers; `sudo mv -T {} {}` (the new place \
         has to be absent or an empty folder); {}in {}, put the new place for the old one in {}; \
         then run setup again",
        had.display(), asked.display(), had.display(), had.display(), asked.display(),
        make_again(had, *packaged), config.display(), keys.join(", ")
    )]
    ArchiveWouldMove {
        /// The archive's state folder.
        had: PathBuf,
        /// The one asked for.
        asked: PathBuf,
        /// The config file.
        config: PathBuf,
        /// The keys of the config that name the folder, or one inside it.
        keys: Vec<&'static str>,
        /// Whether the package made `had`: step 1 looks for that folder,
        /// which is the service user's home too, wherever the archive is.
        packaged: bool,
    },

    /// The archive is in the config's own folder, which is the operators' to
    /// read in, where a state folder is the service user's alone.
    #[error(
        "this host's archive is in {}, beside its config. A system install keeps it in a folder \
         of its own, and setup does not move an archive. By hand, once: stop the three tapectl \
         timers; `sudo install -d -m 0700 -o {SERVICE_USER} -g {SERVICE_GROUP} {}`; move all \
         that is in {} into it but config.toml and an answers file (tapectl.db with its -wal and \
         -shm files, keys, and the other folders); in config.toml put `state = \"{}\"` under \
         `[paths]`, and change every other path that is in {}; then run setup again",
        dir.display(), new.display(), dir.display(), new.display(), dir.display()
    )]
    ArchiveBesideTheConfig {
        /// `/etc/tapectl`.
        dir: PathBuf,
        /// Where it could go.
        new: PathBuf,
    },

    /// One of the four is the config's own folder.
    #[error(
        "{} is the config's folder and cannot be the {role} too: name another with {}",
        dir.display(), role.flag()
    )]
    TheConfigFolder {
        /// Which folder.
        role: Role,
        /// `/etc/tapectl`.
        dir: PathBuf,
    },

    /// The state folder is a whole home of the older kind, its config in it.
    #[error(
        "{} is a whole archive of the older kind: its config.toml is in it. Setup does not take \
         it over by itself: {}, \"A host the old script installed\", has the move, done once by \
         hand. For a new archive, name another folder with --state",
        dir.display(), doc.display()
    )]
    HoldsAHome {
        /// The folder.
        dir: PathBuf,
        /// `docs/install.md` as the package has it.
        doc: PathBuf,
    },

    /// `--yes`, and an archive no config names is in the state folder.
    #[error(
        "an archive is in {} already, and no config names it: --yes takes it as this host's only \
         when the command line says so. Pass `--state {}`, or name another folder",
        dir.display(), dir.display()
    )]
    HoldsAnArchive {
        /// The folder.
        dir: PathBuf,
    },

    /// `--yes`, and only the answers file asks for another folder than the
    /// host has (#502).
    #[error(
        "this host's {role} is {had}, and the answers file says {asked}: --yes changes it only \
         when the command line says so. Pass `{} {asked}`, or `{} {had}` to leave it",
        role.flag(), role.flag()
    )]
    ChangedByFile {
        /// Which folder.
        role: Role,
        /// What the host has.
        had: String,
        /// What the file says.
        asked: String,
    },

    /// `--yes`, and the config names another operators' group.
    #[error(
        "`[ops] group` in {} is {had}, and a system install's is {OPS_GROUP}: --yes does not \
         change it. Run setup without --yes, which asks",
        config.display()
    )]
    OtherOpsGroup {
        /// The group it names.
        had: String,
        /// The config file.
        config: PathBuf,
    },
}

fn list(paths: &[PathBuf]) -> String {
    let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    names.join(", ")
}

fn make_again(had: &Path, packaged: bool) -> String {
    if !packaged {
        return String::new();
    }
    format!(
        "make the package's own folder again, empty (`sudo install -d -m 0700 -o {SERVICE_USER} -g \
         {SERVICE_GROUP} {}`); ",
        had.display()
    )
}

fn it(paths: &[PathBuf]) -> &'static str {
    if paths.len() == 1 {
        "it"
    } else {
        "them"
    }
}

/// Why nothing was found out, as in step 1.
enum Stop {
    Refused(PlaceRefusal),
    Failed(StepError),
}

impl From<PlaceRefusal> for Stop {
    fn from(why: PlaceRefusal) -> Stop {
        Stop::Refused(why)
    }
}

impl From<StepError> for Stop {
    fn from(e: StepError) -> Stop {
        Stop::Failed(e)
    }
}

impl From<HostError> for Stop {
    fn from(e: HostError) -> Stop {
        Stop::Failed(e.into())
    }
}

impl From<Stop> for StepError {
    fn from(stop: Stop) -> StepError {
        match stop {
            Stop::Refused(why) => StepError::refused(why),
            Stop::Failed(e) => e,
        }
    }
}

// ── What is asked for, and what the host has ─────────────────────────────

fn answer<'a>(cx: &'a Cx, role: Role) -> &'a Answer<CheckedPath> {
    match role {
        Role::State => &cx.answers.state,
        Role::Logs => &cx.answers.logs,
        Role::Staging => &cx.answers.staging,
        Role::Backup => &cx.answers.backup_dir,
    }
}

fn set_answer(cx: &mut Cx, role: Role, value: CheckedPath, source: Source) {
    let slot = match role {
        Role::State => &mut cx.answers.state,
        Role::Logs => &mut cx.answers.logs,
        Role::Staging => &mut cx.answers.staging,
        Role::Backup => &mut cx.answers.backup_dir,
    };
    *slot = Answer { value, source };
}

/// The folders this host's own files name. A config with no `[paths]` table
/// and no archive beside it names no state folder.
#[derive(Debug, Default)]
struct Had {
    dirs: BTreeMap<Role, String>,
    /// The archive's folder, when the config has no `[paths] state` and an
    /// archive is beside it.
    beside_the_config: bool,
}

impl Had {
    fn get(&self, role: Role) -> Option<&str> {
        self.dirs.get(&role).map(String::as_str)
    }
}

fn what_the_host_has(cx: &mut Cx) -> Result<Had, StepError> {
    let mut had = Had::default();
    if let Some(dir) = cx.answers.on_host.backup_dir.clone() {
        had.dirs.insert(Role::Backup, dir);
    }
    let Some(staging) = cx.state.config.facts().map(|c| c.staging_dir.clone()) else {
        return Ok(had);
    };
    let facts = cx.state.paths.clone().unwrap_or_default();
    let layout = PathsConfig {
        state: facts.state.clone(),
        logs: facts.logs.clone(),
    };
    let paths = TapectlPaths::with_layout(cx.places.config_file(), &layout);
    let text = |path: &Path| path.to_string_lossy().into_owned();
    had.beside_the_config = facts.state.is_none()
        && (cx.state.catalog != CatalogState::Absent
            || present(
                cx,
                std::slice::from_ref(&paths.keys_dir),
                "whether an archive's keys are beside the config",
            )?[0]);
    if facts.state.is_some() || had.beside_the_config {
        had.dirs.insert(Role::State, text(&paths.home));
        had.dirs.insert(Role::Logs, text(&paths.logs_dir));
    } else if let Some(logs) = &facts.logs {
        had.dirs.insert(Role::Logs, text(logs));
    }
    // Beside a config with no table, its own default says nothing.
    if had.get(Role::State).is_some() || Path::new(&staging) != paths.default_staging_dir() {
        had.dirs.insert(Role::Staging, staging);
    }
    Ok(had)
}

/// Where no one named a folder and the host has one, the host's is the
/// answer.
fn settle(cx: &mut Cx, had: &Had) -> Result<(), StepError> {
    for role in Role::ALL {
        if answer(cx, role).source != Source::Default {
            continue;
        }
        if let Some(dir) = had.get(role) {
            let dir = CheckedPath::new(&format!("the {role} this host has"), dir)?;
            set_answer(cx, role, dir, Source::Host);
        }
    }
    Ok(())
}

fn check_backup(cx: &Cx) -> Result<(), StepError> {
    backup_outside_state(
        Role::Backup.flag(),
        &cx.answers.backup_dir.value,
        &cx.answers.state.value,
    )
    .map_err(StepError::from)
}

/// Ask for each folder nothing answered yet.
fn ask(cx: &mut Cx) -> Result<(), StepError> {
    if cx.mode != Mode::Ask {
        return Ok(());
    }
    for role in Role::ALL {
        if answer(cx, role).source != Source::Default {
            continue;
        }
        cx.say(match role {
            Role::State => {
                "  The state folder holds the catalog and the only private keys: a disk that is \
                 encrypted and backed up is best."
            }
            Role::Logs => {
                "  The session logs: the operators read them, so they go outside the state folder."
            }
            Role::Staging => {
                "  Staging holds a unit's encrypted slices until its tapes are written: it needs \
                 as much room as the largest unit you archive, a whole tape's at most."
            }
            Role::Backup => {
                "  The daily copies of the catalog: another disk than the state folder's, when \
                 there is one."
            }
        });
        loop {
            let default = answer(cx, role).value.to_string();
            let question = format!("The {role}");
            let Some(typed) = cx.ask_text(&question, Some(&default), role.flag())? else {
                break;
            };
            let checked = CheckedPath::new(role.flag(), &typed).and_then(|dir| {
                if role == Role::Backup {
                    backup_outside_state(role.flag(), &dir, &cx.answers.state.value)?;
                }
                Ok(dir)
            });
            match checked {
                Ok(dir) => {
                    set_answer(cx, role, dir, Source::Flag);
                    break;
                }
                Err(why) => cx.say(&format!("  {why}.")),
            }
        }
        if role == Role::State && cx.answers.staging.source == Source::Default {
            let staging = cx.answers.state.value.child("--staging", "staging")?;
            set_answer(cx, Role::Staging, staging, Source::Default);
        }
    }
    Ok(())
}

// ── The mounts ───────────────────────────────────────────────────────────

/// A mounted filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    target: PathBuf,
    source: String,
    device: String,
}

const FINDMNT: [&str; 5] = ["findmnt", "-n", "-r", "-o", "TARGET,SOURCE,MAJ:MIN"];

/// Every mount of the host. The whole table, once: `findmnt -T` says nothing
/// of a folder that is not there yet, or that this account cannot reach.
fn mounts(cx: &mut Cx) -> Result<Vec<Mount>, StepError> {
    let out = cx.host.look(&FINDMNT)?;
    let mounts: Vec<Mount> = out
        .stdout
        .lines()
        .filter_map(|line| {
            let mut words = line.split(' ');
            Some(Mount {
                target: words.next()?.into(),
                source: words.next()?.to_string(),
                device: words.next()?.to_string(),
            })
        })
        .collect();
    if mounts.iter().all(|m| m.target != Path::new("/")) {
        return Err(StepError::CommandFailed {
            line: FINDMNT.join(" "),
            status: out.status,
        });
    }
    Ok(mounts)
}

/// The mount `dir` is, or will be, on: the deepest above it, and of several
/// at one place the last, which hides the others.
fn mount_of<'a>(mounts: &'a [Mount], dir: &Path) -> &'a Mount {
    mounts
        .iter()
        .filter(|m| dir.starts_with(&m.target))
        .max_by_key(|m| m.target.components().count())
        .expect("`/` is in the table")
}

fn check_required_mounts(cx: &Cx, mounts: &[Mount]) -> Result<(), PlaceRefusal> {
    let missing: Vec<PathBuf> = cx
        .answers
        .requires_mounts
        .iter()
        .map(|m| m.as_path().to_path_buf())
        .filter(|m| mounts.iter().all(|mount| mount.target != *m))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(PlaceRefusal::NotMounted { mounts: missing })
    }
}

/// `filesystem` or `disk (NAME)`, when `a` and `b`, as they are written, are
/// on one: what loses the one then loses the other. Every link is followed
/// here. Told from the mount table, since this account may not be able to
/// reach either.
pub(in crate::setup::system) fn shared_by(
    cx: &mut Cx,
    a: &Path,
    b: &Path,
) -> Result<Option<String>, StepError> {
    let mounts = mounts(cx)?;
    let (a, b) = (followed(cx, a)?, followed(cx, b)?);
    shared_mount(cx, &mounts, &a, &b)
}

/// `dir` with every link on the way followed, by root where this account is
/// stopped; what is not there yet stays as it is written.
fn followed(cx: &mut Cx, dir: &Path) -> Result<PathBuf, StepError> {
    let mut there = PathBuf::from("/");
    let (mut linked, mut hidden) = (false, false);
    for part in above(dir).into_iter().chain([dir.to_path_buf()]) {
        match cx.host.stat(&part) {
            Ok(Some(stat)) => {
                linked |= stat.symlink;
                there = part;
            }
            Ok(None) => {}
            Err(_) => hidden = true,
        }
    }
    if !hidden {
        if !linked {
            return Ok(dir.to_path_buf());
        }
        if let Some(real) = follow_links(cx, dir, &there)? {
            return Ok(real);
        }
    }
    let name = dir.display().to_string();
    let argv = ["readlink", "-m", &name];
    let out = cx.host.root_look(&argv, "which disk this folder is on")?;
    let real = out.stdout.trim_end_matches('\n');
    if !out.success() || !real.starts_with('/') {
        return Err(StepError::CommandFailed {
            line: cx.host.root_line(&argv),
            status: out.status,
        });
    }
    Ok(real.into())
}

/// `dir` by the real path of `there`, the part of it that is there; `None`
/// when this account cannot follow a link on the way.
fn follow_links(cx: &mut Cx, dir: &Path, there: &Path) -> Result<Option<PathBuf>, StepError> {
    let name = there.display().to_string();
    let out = cx.host.look(&["readlink", "-e", &name])?;
    let real = out.stdout.trim_end_matches('\n');
    if !out.success() || !real.starts_with('/') {
        return Ok(None);
    }
    let rest = dir.strip_prefix(there).unwrap_or(Path::new(""));
    // Joining nothing would leave a slash at the end.
    Ok(Some(Path::new(real).join(rest).components().collect()))
}

/// [`shared_by`] of real paths, from a table that was read.
fn shared_mount(
    cx: &mut Cx,
    mounts: &[Mount],
    a: &Path,
    b: &Path,
) -> Result<Option<String>, StepError> {
    let (a, b) = (mount_of(mounts, a), mount_of(mounts, b));
    if a.device == b.device {
        return Ok(Some("filesystem".to_string()));
    }
    let disks = disks_of(cx, a)?;
    let others = disks_of(cx, b)?;
    let one = others.intersection(&disks).next();
    Ok(one.map(|disk| format!("disk ({disk})")))
}

/// The disks under `mount`, by name.
fn disks_of(cx: &mut Cx, mount: &Mount) -> Result<BTreeSet<String>, StepError> {
    // btrfs puts the subvolume in brackets behind the device.
    let source = mount.source.split('[').next().unwrap_or_default();
    if !source.starts_with("/dev/") {
        return Ok(BTreeSet::new());
    }
    let out = cx
        .host
        .look(&["lsblk", "-s", "-n", "-r", "-o", "NAME,TYPE", source])?;
    Ok(out
        .stdout
        .lines()
        .filter_map(|line| line.strip_suffix(" disk"))
        .map(str::to_string)
        .collect())
}

// ── The folders ──────────────────────────────────────────────────────────

/// What a folder is, whoever could see it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Missing {
        first: PathBuf,
    },
    NotAFolder {
        what: PathBuf,
    },
    There {
        uid: u32,
        gid: u32,
        mode: u32,
        /// `None`: only root could look, so it is not known.
        writable: Option<bool>,
    },
}

pub(super) fn probe(cx: &mut Cx, dir: &str) -> Result<DirProbe, StepError> {
    let printed = cx.service_ok(&["setup-service", "probe-dir", dir])?;
    serde_json::from_str(&printed)
        .map_err(|e| SetupError::NotTheDocument(NotTheDocument::from(e)).into())
}

/// `dir`'s ancestors from `/` down, without itself.
fn above(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = dir.ancestors().skip(1).map(Path::to_path_buf).collect();
    all.reverse();
    all
}

/// One entry of `stat`'s, no link followed.
#[derive(Debug, Clone, Copy)]
struct Entry {
    kind: u32,
    mode: u32,
    uid: u32,
    gid: u32,
}

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

/// What root sees: each path that is there, who may pass each folder on the
/// way, and which of these the service user cannot pass through. Two looks,
/// whatever the number of folders.
#[derive(Default)]
struct RootView {
    entries: BTreeMap<PathBuf, Entry>,
    acls: BTreeMap<PathBuf, Acl>,
    closed: BTreeSet<PathBuf>,
}

/// `stat` of `paths` as root: the ones that are there.
fn root_entries(
    cx: &mut Cx,
    paths: &BTreeSet<PathBuf>,
    why: &str,
) -> Result<BTreeMap<PathBuf, Entry>, StepError> {
    let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    let mut argv = vec!["stat", "-c", "%f %u %g %n"];
    argv.extend(names.iter().map(String::as_str));
    let out = cx.host.root_look(&argv, why)?;
    let entries: BTreeMap<PathBuf, Entry> = out
        .stdout
        .lines()
        .filter_map(|line| {
            let mut words = line.splitn(4, ' ');
            let mode = u32::from_str_radix(words.next()?, 16).ok()?;
            let uid = words.next()?.parse().ok()?;
            let gid = words.next()?.parse().ok()?;
            let entry = Entry {
                kind: mode & S_IFMT,
                mode: mode & 0o7777,
                uid,
                gid,
            };
            Some((words.next()?.into(), entry))
        })
        .collect();
    // `stat` has one status for "not there" and for a sudo that failed: an
    // answer without `/` is no answer.
    if !entries.contains_key(Path::new("/")) {
        return Err(StepError::CommandFailed {
            line: cx.host.root_line(&argv),
            status: out.status,
        });
    }

    Ok(entries)
}

/// The ACL of each of `folders`, which are there. `getfacl` needs no more
/// than the way to a folder, so root is asked only for what this account
/// cannot reach.
fn acls_of(
    cx: &mut Cx,
    folders: &[PathBuf],
    as_root: bool,
) -> Result<BTreeMap<PathBuf, Acl>, StepError> {
    if folders.is_empty() {
        return Ok(BTreeMap::new());
    }
    let names: Vec<String> = folders.iter().map(|p| p.display().to_string()).collect();
    let mut argv = vec!["getfacl", "-p", "-n"];
    argv.extend(names.iter().map(String::as_str));
    let read = |out: &Output| {
        let blocks: Vec<Acl> = out
            .stdout
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(Acl::parse)
            .collect();
        (out.success() && blocks.len() == folders.len())
            .then(|| folders.iter().cloned().zip(blocks).collect())
    };
    if !as_root {
        if let Some(acls) = cx.host.look(&argv).ok().as_ref().and_then(read) {
            return Ok(acls);
        }
    }
    let out = cx
        .host
        .root_look(&argv, "who may pass on the way to the archive's folders")?;
    read(&out).ok_or_else(|| StepError::CommandFailed {
        line: cx.host.root_line(&argv),
        status: out.status,
    })
}

fn root_view(cx: &mut Cx, dirs: &[&CheckedPath], user: &Account) -> Result<RootView, StepError> {
    let ways: BTreeSet<PathBuf> = dirs.iter().flat_map(|dir| above(dir.as_path())).collect();
    let mut paths = ways.clone();
    paths.extend(dirs.iter().map(|dir| dir.as_path().to_path_buf()));
    let entries = root_entries(cx, &paths, &format!("what {SERVICE_USER} cannot reach"))?;
    let folders: Vec<PathBuf> = entries
        .iter()
        .filter(|(path, e)| e.kind == S_IFDIR && ways.contains(*path))
        .map(|(path, _)| path.clone())
        .collect();
    let acls = acls_of(cx, &folders, true)?;
    let groups = cx.host.look(&["id", "-G", SERVICE_USER])?;
    let groups: BTreeSet<u32> = groups
        .stdout
        .split_whitespace()
        .filter_map(|gid| gid.parse().ok())
        .chain([user.gid])
        .collect();
    let closed = acls
        .iter()
        .filter(|(_, acl)| !acl.lets_through(Some(user.uid), &groups))
        .map(|(path, _)| path.clone())
        .collect();
    Ok(RootView {
        entries,
        acls,
        closed,
    })
}

/// A folder's `getfacl -n`. Rights are `rwx` as a mode's digit; `default:`
/// entries are left out.
#[derive(Debug, Clone, Default)]
struct Acl {
    owner: Option<u32>,
    group: Option<u32>,
    owner_may: u8,
    group_may: u8,
    users: BTreeMap<u32, u8>,
    groups: BTreeMap<u32, u8>,
    mask: Option<u8>,
    other_may: u8,
}

const PASS: u8 = 1;

/// `setfacl`'s spelling of `rights`: `x`, `rx`.
fn letters(rights: u8) -> String {
    [(4, 'r'), (2, 'w'), (PASS, 'x')]
        .into_iter()
        .filter(|(bit, _)| rights & bit != 0)
        .map(|(_, letter)| letter)
        .collect()
}

impl Acl {
    fn parse(text: &str) -> Acl {
        let mut acl = Acl::default();
        for line in text.lines() {
            if let Some(id) = line.strip_prefix("# owner: ") {
                acl.owner = id.trim().parse().ok();
            } else if let Some(id) = line.strip_prefix("# group: ") {
                acl.group = id.trim().parse().ok();
            }
            let entry = line.split(['\t', '#']).next().unwrap_or_default().trim();
            let parts: Vec<&str> = entry.split(':').collect();
            let [kind, who, may] = parts[..] else {
                continue; // a comment, or a `default:` entry
            };
            let may = [('r', 4), ('w', 2), ('x', PASS)]
                .into_iter()
                .filter(|(letter, _)| may.contains(*letter))
                .map(|(_, bit)| bit)
                .sum();
            match (kind, who, who.parse()) {
                ("user", "", _) => acl.owner_may = may,
                ("group", "", _) => acl.group_may = may,
                ("mask", ..) => acl.mask = Some(may),
                ("other", ..) => acl.other_may = may,
                ("user", _, Ok(id)) => drop(acl.users.insert(id, may)),
                ("group", _, Ok(id)) => drop(acl.groups.insert(id, may)),
                _ => {}
            }
        }
        acl
    }

    /// Whether an account may pass through, by the order acl(5) judges in:
    /// the owner, the named user, the groups, everyone else. `uid` is `None`
    /// for a member of `groups` who is no one in particular.
    fn lets_through(&self, uid: Option<u32>, groups: &BTreeSet<u32>) -> bool {
        let mask = self.mask.unwrap_or(7);
        if uid.is_some() && self.owner == uid {
            return self.owner_may & PASS != 0;
        }
        if let Some(may) = uid.and_then(|uid| self.users.get(&uid)) {
            return may & mask & PASS != 0;
        }
        let own = self.group.map(|gid| (gid, self.group_may));
        let named = self.groups.iter().map(|(gid, may)| (*gid, *may));
        let mut mine = own
            .into_iter()
            .chain(named)
            .filter(|(gid, _)| groups.contains(gid))
            .map(|(_, may)| may)
            .peekable();
        if mine.peek().is_none() {
            return self.other_may & PASS != 0;
        }
        mine.any(|may| may & mask & PASS != 0)
    }

    /// The `setfacl` words that let the service user, the operators' group
    /// or both pass, and no one else more than they may now. Left to itself
    /// `setfacl` widens the mask to all that any entry names, and a folder
    /// closed by a `chmod` has entries its mask holds back.
    fn opening(&self, dir: &str, user: Option<u32>, ops: Option<u32>) -> Vec<String> {
        let mut entries = Vec::new();
        if let Some(uid) = user {
            let may = self.users.get(&uid).unwrap_or(&0) | PASS;
            entries.push(format!("u:{SERVICE_USER}:{}", letters(may)));
        }
        if let Some(gid) = ops {
            let may = self.groups.get(&gid).unwrap_or(&0) | PASS;
            entries.push(format!("g:{OPS_GROUP}:{}", letters(may)));
        }
        let mut argv = vec!["setfacl".to_string()];
        match self.mask {
            // Made from the group's own rights and these: no one gains.
            None => {}
            Some(mask) if mask & PASS != 0 => argv.push("-n".to_string()),
            Some(mask) => entries.push(format!("m::{}", letters(mask | PASS))),
        }
        argv.extend(["-m".to_string(), entries.join(","), dir.to_string()]);
        argv
    }

    /// Who else passes once [`Acl::opening`] has run: those whose own entry
    /// lets them and whom the mask holds back.
    fn others_let_in(&self, user: u32, ops: Option<u32>) -> Vec<String> {
        if self.mask.is_none_or(|mask| mask & PASS != 0) {
            return Vec::new();
        }
        let passes = |may: u8| may & PASS != 0;
        let users = self
            .users
            .iter()
            .filter(|(uid, may)| passes(**may) && **uid != user)
            .map(|(uid, _)| format!("uid {uid}"));
        let own = self.group.filter(|_| passes(self.group_may));
        let named = self
            .groups
            .iter()
            .filter(|(gid, may)| passes(**may) && Some(**gid) != ops)
            .map(|(gid, _)| *gid);
        users
            .chain(own.into_iter().chain(named).map(|gid| format!("gid {gid}")))
            .collect()
    }
}

/// A folder that is asked for, and what was found of it.
#[derive(Debug)]
struct Folder {
    role: Role,
    dir: CheckedPath,
    /// `dir` with every link followed: what is judged, never what is written.
    real: PathBuf,
    want: Want,
    seen: Seen,
}

impl Folder {
    /// Whether `dir`, which is `real`, is in this folder: by either path,
    /// since what is behind a link may be closed to this account.
    fn holds(&self, dir: &CheckedPath, real: &Path) -> bool {
        dir.is_inside(&self.dir) || real.starts_with(&self.real)
    }

    /// The folders above it that are there, by their real paths.
    fn ways(&self) -> Vec<PathBuf> {
        let mut ways = above(&self.real);
        if let Seen::Missing { first } = &self.seen {
            let gone = above(self.dir.as_path());
            let gone = gone.iter().filter(|p| p.starts_with(first)).count();
            ways.truncate(ways.len() - gone);
        }
        ways
    }
}

/// `dir` with every link on the way followed; what is not there yet stays as
/// it is written. A link this account cannot follow is refused, but for a
/// folder the host names already: that one is taken as it is written, since
/// naming an archive's folder in other words would be to move it.
fn real_path(
    cx: &mut Cx,
    role: Role,
    dir: &CheckedPath,
    seen: &Seen,
    named: bool,
) -> Result<PathBuf, Stop> {
    let dir = dir.as_path();
    // What is not there is no link.
    let parts: BTreeSet<PathBuf> = above(dir)
        .into_iter()
        .chain([dir.to_path_buf()])
        .filter(|part| !matches!(seen, Seen::Missing { first } if part.starts_with(first)))
        .collect();
    let stats: Vec<_> = parts.iter().map(|part| cx.host.stat(part)).collect();
    let hidden = stats.iter().any(Result::is_err);
    let linked = stats
        .iter()
        .any(|stat| matches!(stat, Ok(Some(stat)) if stat.symlink));
    if !hidden && !linked {
        return Ok(dir.to_path_buf());
    }
    if linked {
        let there = match seen {
            Seen::Missing { first } => first.parent().unwrap_or(first),
            _ => dir,
        };
        if let Some(real) = follow_links(cx, dir, there)? {
            return Ok(real);
        }
    }
    if named {
        return Ok(dir.to_path_buf());
    }
    let entries = root_entries(cx, &parts, "whether a link is on the way to a folder")?;
    match entries.into_iter().find(|(_, e)| e.kind == S_IFLNK) {
        Some((link, _)) => Err(Stop::Refused(PlaceRefusal::ThroughALink {
            role,
            dir: dir.to_path_buf(),
            link,
        })),
        None => Ok(dir.to_path_buf()),
    }
}

/// Look at the four folders: as the service user, and as root where that one
/// is stopped. Gives them, and what root saw: `closed` is then the ancestors
/// that stop it.
fn look_at_folders(
    cx: &mut Cx,
    had: &Had,
    user: &Account,
) -> Result<(Vec<Folder>, RootView), Stop> {
    let asked: Vec<(Role, CheckedPath)> = Role::ALL
        .into_iter()
        .map(|role| (role, answer(cx, role).value.clone()))
        .collect();
    let mut probes = Vec::new();
    for (_, dir) in &asked {
        probes.push(probe(cx, dir.as_str())?);
    }
    let stopped: Vec<&CheckedPath> = asked
        .iter()
        .zip(&probes)
        .filter(|(_, probe)| matches!(probe, DirProbe::NotTraversable { .. }))
        .map(|((_, dir), _)| dir)
        .collect();
    let view = if stopped.is_empty() {
        None
    } else {
        Some(root_view(cx, &stopped, user)?)
    };
    let mut closed = BTreeSet::new();
    let mut folders: Vec<Folder> = Vec::new();
    for ((role, dir), probe) in asked.iter().zip(&probes) {
        let there = |facts: &super::super::service::DirFacts, writable| Seen::There {
            uid: facts.uid,
            gid: facts.gid,
            mode: facts.mode,
            writable: Some(writable),
        };
        let seen = match (probe, &view) {
            (DirProbe::Missing { first_missing }, _) => Seen::Missing {
                first: first_missing.clone(),
            },
            (DirProbe::NotAFolder { what }, _) => Seen::NotAFolder { what: what.clone() },
            (DirProbe::ReadOnly(facts), _) => there(facts, false),
            (DirProbe::Writable(facts), _) => there(facts, true),
            (DirProbe::NotTraversable { ancestor }, Some(view)) => {
                let above = above(dir.as_path());
                closed.extend(above.iter().filter(|p| view.closed.contains(*p)).cloned());
                closed.insert(ancestor.clone());
                seen_by_root(view, *role, dir, &above)?
            }
            (DirProbe::NotTraversable { .. }, None) => unreachable!("root looked"),
        };
        let real = if matches!(probe, DirProbe::NotTraversable { .. }) {
            // Root found no link on the way.
            dir.as_path().to_path_buf()
        } else {
            let named = had.get(*role) == Some(dir.as_str());
            real_path(cx, *role, dir, &seen, named)?
        };
        // The state folder is the first of them.
        let inside = folders.first().is_some_and(|state| state.holds(dir, &real));
        folders.push(Folder {
            role: *role,
            dir: dir.clone(),
            real,
            want: if *role == Role::Logs && !inside {
                SHARED
            } else {
                PRIVATE
            },
            seen,
        });
    }
    let mut view = view.unwrap_or_default();
    view.closed = closed;
    Ok((folders, view))
}

fn seen_by_root(
    view: &RootView,
    role: Role,
    dir: &CheckedPath,
    above: &[PathBuf],
) -> Result<Seen, PlaceRefusal> {
    let whole = above.iter().cloned().chain([dir.as_path().to_path_buf()]);
    let mut last = None;
    for path in whole {
        let Some(entry) = view.entries.get(&path) else {
            return Ok(Seen::Missing { first: path });
        };
        if entry.kind == S_IFLNK {
            return Err(PlaceRefusal::ThroughALink {
                role,
                dir: dir.as_path().to_path_buf(),
                link: path,
            });
        }
        if entry.kind != S_IFDIR {
            return Ok(Seen::NotAFolder { what: path });
        }
        last = Some(entry);
    }
    let entry = last.expect("a path has a last part");
    Ok(Seen::There {
        uid: entry.uid,
        gid: entry.gid,
        mode: entry.mode,
        writable: None,
    })
}

/// A folder that is to be made.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Make {
    dir: String,
    /// `dir` with every link followed.
    real: PathBuf,
    /// `None`: a folder on the way, root's, 0755.
    role: Option<Role>,
    want: Want,
}

/// Judge one folder that is not there: what has to be made for it, after
/// what is `planned` already.
fn plan_missing(
    folder: &Folder,
    first: &Path,
    named_by: Option<PathBuf>,
    cx: &Cx,
    planned: &[Make],
) -> Result<Vec<Make>, PlaceRefusal> {
    let dir = folder.dir.as_path();
    if let Some(file) = named_by {
        return Err(PlaceRefusal::NamedFolderGone {
            role: folder.role,
            dir: dir.to_path_buf(),
            missing: first.to_path_buf(),
            file,
            group: folder.want.group,
            mode: folder.want.mode,
        });
    }
    let on_the_way: Vec<PathBuf> = above(dir)
        .into_iter()
        .filter(|path| path.starts_with(first))
        .filter(|path| planned.iter().all(|make| Path::new(&make.dir) != path))
        .collect();
    // Every required mount is mounted: that was checked before.
    let proven = cx
        .answers
        .requires_mounts
        .iter()
        .any(|mount| dir.starts_with(mount.as_path()));
    if let (Some(missing), false) = (on_the_way.first(), proven) {
        return Err(PlaceRefusal::ParentMissing {
            role: folder.role,
            dir: dir.to_path_buf(),
            missing: missing.clone(),
        });
    }
    // What is missing is no link: only the part above it may hold one.
    let real = |path: &Path| {
        let below = dir.components().count() - path.components().count();
        let real = folder.real.ancestors().nth(below);
        real.unwrap_or(path).to_path_buf()
    };
    let mut makes: Vec<Make> = on_the_way
        .iter()
        .map(|path| Make {
            dir: path.display().to_string(),
            real: real(path),
            role: None,
            want: PRIVATE,
        })
        .collect();
    makes.push(Make {
        dir: folder.dir.to_string(),
        real: folder.real.clone(),
        role: Some(folder.role),
        want: folder.want,
    });
    Ok(makes)
}

/// Judge a folder that is there.
fn check_there(cx: &Cx, folder: &Folder, user: &Account) -> Result<(), PlaceRefusal> {
    let dir = folder.dir.as_path().to_path_buf();
    let role = folder.role;
    let (uid, gid, mode, writable) = match &folder.seen {
        Seen::There {
            uid,
            gid,
            mode,
            writable,
        } => (*uid, *gid, *mode, *writable),
        Seen::NotAFolder { what } => {
            return Err(PlaceRefusal::NotAFolder {
                role,
                dir,
                what: what.clone(),
            })
        }
        Seen::Missing { .. } => return Ok(()),
    };
    // The setgid bit is not judged: tapectl itself keeps the logs folder's,
    // and one made inside a setgid folder has it.
    let mut right = uid == user.uid && mode & 0o1777 == folder.want.mode & 0o1777;
    if folder.want == SHARED {
        right &= cx.host.group(OPS_GROUP).is_some_and(|g| g.gid == gid);
    }
    if !right {
        return Err(PlaceRefusal::AnotherOwnerOrMode {
            role,
            dir,
            found: format!("uid {uid}, gid {gid}, mode {mode:04o}"),
            group: folder.want.group,
            mode: folder.want.mode,
        });
    }
    if writable == Some(false) {
        return Err(PlaceRefusal::ReadOnly { role, dir });
    }
    Ok(())
}

/// What a run stopped between the commands that make a folder left of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HalfMade {
    /// Root's still.
    NotGiven,
    /// The logs folder, the service user's, without its mode.
    NotShared,
}

/// Whether `folder` is as [`make_the_folders`] leaves one when it is stopped,
/// and empty. Never for one the host names: the folders come before what
/// names them, and an empty one may be where its filesystem belongs.
fn half_made(
    cx: &mut Cx,
    folder: &Folder,
    user: &Account,
    named: bool,
) -> Result<Option<HalfMade>, StepError> {
    let Seen::There { uid, gid, mode, .. } = &folder.seen else {
        return Ok(None);
    };
    // A setgid bit is from the folder above.
    if named || mode & 0o1777 != 0o700 {
        return Ok(None);
    }
    let ops = cx.host.group(OPS_GROUP).map(|g| g.gid);
    let half = if *uid == 0 {
        HalfMade::NotGiven
    } else if folder.want == SHARED && *uid == user.uid && Some(*gid) == ops {
        HalfMade::NotShared
    } else {
        return Ok(None);
    };
    let dir = folder.dir.as_str();
    let argv = ["find", dir, "-maxdepth", "0", "-empty"];
    let out = cx
        .host
        .root_look(&argv, "whether a stopped run left this folder")?;
    Ok((out.success() && out.stdout.trim_end() == dir).then_some(half))
}

// ── The plan ─────────────────────────────────────────────────────────────

/// One thing the step does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Root {
        argv: Vec<String>,
        why: &'static str,
    },
    /// Hold these folders to a probe as the service user, now that they are
    /// made or open.
    Recheck(Vec<(Role, CheckedPath)>),
    /// `setup-service write-config`.
    WriteConfig(Vec<String>),
    Install {
        dest: PathBuf,
        text: String,
    },
}

impl Action {
    fn root(argv: &[&str], why: &'static str) -> Action {
        Action::Root {
            argv: argv.iter().map(|w| w.to_string()).collect(),
            why,
        }
    }

    fn is(&self, program: &str) -> bool {
        matches!(self, Action::Root { argv, .. } if argv[0] == program)
    }

    fn line(&self, cx: &Cx) -> Option<String> {
        match self {
            Action::Root { argv, .. } => Some(cx.host.root_line(&strs(argv))),
            Action::Recheck(_) => None,
            Action::WriteConfig(args) => Some(cx.host.service_line(&strs(args))),
            Action::Install { dest, .. } => Some(cx.host.install_line(dest, 0o644, "root", "root")),
        }
    }

    fn apply(&self, cx: &mut Cx) -> Result<(), StepError> {
        match self {
            Action::Root { argv, why } => {
                cx.root_ok(&strs(argv), why)?;
            }
            Action::Recheck(folders) => {
                for (role, dir) in folders {
                    let found = match probe(cx, dir.as_str())? {
                        DirProbe::Writable(_) => continue,
                        DirProbe::NotTraversable { ancestor } => {
                            format!("{} does not let it through", ancestor.display())
                        }
                        DirProbe::ReadOnly(_) => "it cannot write there".to_string(),
                        DirProbe::Missing { first_missing } => {
                            format!("{} is not there", first_missing.display())
                        }
                        DirProbe::NotAFolder { what } => {
                            format!("{} is not a folder", what.display())
                        }
                    };
                    return Err(StepError::refused(PlaceRefusal::StillClosed {
                        role: *role,
                        dir: dir.as_path().to_path_buf(),
                        found,
                    }));
                }
            }
            Action::WriteConfig(args) => {
                cx.service_ok(&strs(args))?;
            }
            Action::Install { dest, text } => {
                cx.host.root_install(text, dest, 0o644, "root", "root")?;
            }
        }
        Ok(())
    }
}

fn strs(words: &[String]) -> Vec<&str> {
    words.iter().map(String::as_str).collect()
}

/// A value the host has and would lose, asked about by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Question {
    words: Vec<String>,
    question: String,
    default: bool,
    /// What a no leaves undone.
    declined: String,
}

/// Everything a run would do.
#[derive(Debug, Default)]
struct Plan {
    questions: Vec<Question>,
    words: Vec<String>,
    actions: Vec<Action>,
    /// What this step leaves as it is, said when nothing is left to do too.
    notes: Vec<String>,
    /// Whether all there is to do is the operators' way to the logs: a no to
    /// that stops nothing.
    only_the_operators_way: bool,
}

/// Look at the whole of it, and refuse what has to be refused. It changes
/// nothing.
fn look(cx: &mut Cx, had: &Had) -> Result<Plan, Stop> {
    let user = cx.host.user(SERVICE_USER).ok_or_else(|| {
        Stop::Failed(StepError::from(SetupError::ServiceSideNotReady {
            side: ServiceSide::NoAccount,
        }))
    })?;
    check_backup(cx)?;
    check_apart(cx)?;
    let mut plan = Plan::default();
    check_changes(cx, had, &mut plan)?;
    let mounts = mounts(cx)?;
    check_required_mounts(cx, &mounts)?;
    let (folders, mut view) = look_at_folders(cx, had, &user)?;
    check_backup_is_outside(&folders)?;

    let mut makes: Vec<Make> = Vec::new();
    let mut halves: Vec<(&Folder, HalfMade)> = Vec::new();
    for folder in &folders {
        let named = had.get(folder.role) == Some(folder.dir.as_str());
        if let Seen::Missing { first } = &folder.seen {
            let named_by = named.then(|| match folder.role {
                Role::Backup => cx.places.defaults_file(),
                _ => cx.places.config_file(),
            });
            let more = plan_missing(folder, first, named_by, cx, &makes)?;
            makes.extend(more);
        } else if let Some(half) = half_made(cx, folder, &user, named)? {
            halves.push((folder, half));
        } else {
            check_there(cx, folder, &user)?;
        }
    }
    // One that becomes the service user's lets it through then, and gets no
    // entry: that would show in its mode.
    view.closed
        .retain(|dir| halves.iter().all(|(half, _)| half.dir.as_path() != dir));
    check_what_the_state_folder_holds(cx, had, &folders[0], &mut plan)?;
    warn_about_the_backup(cx, had, &folders, &mounts, &mut plan)?;

    join_the_operators(cx, &user, &mut plan);
    let ways = closed_ways(cx, &folders, view)?;
    open_the_way(&folders, &ways, &user, &mut plan);
    let opened = plan.actions.len();
    finish_the_folders(&halves, &mounts, &mut plan);
    make_the_folders(&makes, &mounts, &mut plan);
    let recheck: Vec<(Role, CheckedPath)> = folders
        .iter()
        .filter(|f| {
            !matches!(
                f.seen,
                Seen::There {
                    writable: Some(true),
                    ..
                }
            )
        })
        .map(|f| (f.role, f.dir.clone()))
        .collect();
    if !recheck.is_empty() {
        plan.actions.push(Action::Recheck(recheck));
    }
    write_the_config(cx, had, &mut plan);
    write_the_host_files(cx, &mut plan)?;
    plan.only_the_operators_way = plan.actions.len() == opened
        && ways.iter().all(|way| !way.user)
        && plan.actions.iter().all(|a| a.is("setfacl"));
    Ok(plan)
}

/// [`check_backup`], for a folder a link leads to.
fn check_backup_is_outside(folders: &[Folder]) -> Result<(), StepError> {
    let state = &folders[Role::State as usize];
    let backup = &folders[Role::Backup as usize];
    if backup.real.starts_with(&state.real) {
        return Err(ValueError::BackupInsideState {
            flag: Role::Backup.flag().to_string(),
            value: format!("{} (that is {})", backup.dir, backup.real.display()),
            state: state.dir.to_string(),
        }
        .into());
    }
    Ok(())
}

fn check_apart(cx: &Cx) -> Result<(), PlaceRefusal> {
    for (i, first) in Role::ALL.into_iter().enumerate() {
        for second in Role::ALL.into_iter().skip(i + 1) {
            let dir = &answer(cx, first).value;
            if *dir == answer(cx, second).value {
                return Err(PlaceRefusal::SamePlace {
                    first,
                    second,
                    dir: dir.as_path().to_path_buf(),
                });
            }
        }
    }
    Ok(())
}

/// Name each folder of the host's that the answers would change (#502, the
/// ledger's G3), and refuse to move an archive.
fn check_changes(cx: &mut Cx, had: &Had, plan: &mut Plan) -> Result<(), Stop> {
    let config_dir = cx.places.config_dir();
    if had.get(Role::State).map(Path::new) == Some(&config_dir)
        && an_archive_would_move(cx, had, &config_dir)?
    {
        let asked = cx.answers.state.value.as_path().to_path_buf();
        return Err(Stop::Refused(PlaceRefusal::ArchiveBesideTheConfig {
            new: if asked == config_dir {
                cx.places.default_state_dir()
            } else {
                asked
            },
            dir: config_dir,
        }));
    }
    for role in Role::ALL {
        if answer(cx, role).value.as_path() == config_dir {
            return Err(Stop::Refused(PlaceRefusal::TheConfigFolder {
                role,
                dir: config_dir,
            }));
        }
    }
    for role in Role::ALL {
        let asked = answer(cx, role).clone();
        let Some(had_dir) = had.get(role).map(str::to_string) else {
            continue;
        };
        if had_dir == asked.value.as_str() {
            continue;
        }
        if role == Role::State && an_archive_would_move(cx, had, Path::new(&had_dir))? {
            let inside = |role| {
                had.get(role)
                    .is_some_and(|dir| Path::new(dir).starts_with(&had_dir))
            };
            let mut keys = vec!["`state` under `[paths]`"];
            if inside(Role::Logs) {
                keys.push("`logs` there");
            }
            if inside(Role::Staging) {
                keys.push("`directory` under `[staging]`");
            }
            return Err(Stop::Refused(PlaceRefusal::ArchiveWouldMove {
                packaged: Path::new(&had_dir) == cx.places.default_state_dir(),
                had: had_dir.into(),
                asked: asked.value.as_path().to_path_buf(),
                config: cx.places.config_file(),
                keys,
            }));
        }
        if cx.mode == Mode::Yes && asked.source != Source::Flag {
            return Err(Stop::Refused(PlaceRefusal::ChangedByFile {
                role,
                had: had_dir,
                asked: asked.value.to_string(),
            }));
        }
        let by = match asked.source {
            Source::File => "the answers file says",
            _ => "this run was given",
        };
        let mut words = vec![format!(
            "This host's {role} is {had_dir}, and {by} {}.",
            asked.value
        )];
        words.push(match role {
            Role::Backup => format!(
                "The daily copies go to {} from now on. The old ones stay in {had_dir}, and \
                 nothing deletes the oldest of them any more.",
                asked.value
            ),
            _ => format!("What is in {had_dir} stays there."),
        });
        plan.questions.push(Question {
            words,
            question: format!("Change the {role}?"),
            default: asked.source == Source::Flag,
            declined: format!(
                "the {role} is still {had_dir}. Run setup again with `{} {had_dir}` to leave it so",
                role.flag()
            ),
        });
    }
    let config = cx.places.config_file();
    let group = cx.state.config.facts().and_then(|c| c.ops_group.clone());
    if let Some(had) = group.filter(|group| group != OPS_GROUP) {
        if cx.mode == Mode::Yes {
            return Err(Stop::Refused(PlaceRefusal::OtherOpsGroup { had, config }));
        }
        plan.questions.push(Question {
            words: vec![format!(
                "`[ops] group` in {} is {had}. A system install's operators are {OPS_GROUP}: with \
                 it, members of {had} no longer read the session logs.",
                config.display()
            )],
            question: format!("Change it to {OPS_GROUP}?"),
            default: false,
            declined: format!("`[ops] group` is still {had}, and setup needs it to be {OPS_GROUP}"),
        });
    }
    Ok(())
}

/// Whether the state folder the config names holds an archive, or may: one
/// that is not there may be on a filesystem that is not mounted.
fn an_archive_would_move(cx: &mut Cx, had: &Had, dir: &Path) -> Result<bool, StepError> {
    if had.beside_the_config
        || cx.state.catalog != CatalogState::Absent
        || !cx.state.state_dir_exists
    {
        return Ok(true);
    }
    let keys = dir.join("keys");
    Ok(present(cx, &[keys], "whether an archive's keys are there")?[0])
}

/// A state folder no config names yet, with an archive in it.
fn check_what_the_state_folder_holds(
    cx: &mut Cx,
    had: &Had,
    folder: &Folder,
    plan: &mut Plan,
) -> Result<(), Stop> {
    let dir = folder.dir.as_path();
    if had.get(Role::State) == Some(folder.dir.as_str())
        || !matches!(folder.seen, Seen::There { .. })
    {
        return Ok(());
    }
    let asked = [
        // The config of a single-folder home, which is what is looked for.
        crate::config::TapectlPaths::new(dir.to_path_buf()).config_file,
        dir.join("tapectl.db"),
        dir.join("keys"),
    ];
    let there = present(cx, &asked, "whether an archive is in the state folder")?;
    if there[0] {
        return Err(Stop::Refused(PlaceRefusal::HoldsAHome {
            dir: dir.to_path_buf(),
            doc: cx.places.doc_dir().join("install.md"),
        }));
    }
    if !there[1] && !there[2] {
        return Ok(());
    }
    if cx.mode == Mode::Yes && cx.answers.state.source != Source::Flag {
        return Err(Stop::Refused(PlaceRefusal::HoldsAnArchive {
            dir: dir.to_path_buf(),
        }));
    }
    plan.questions.push(Question {
        words: vec![format!(
            "{} holds an archive already (a catalog or keys), and no config of this host names it.",
            dir.display()
        )],
        question: "Is that this host's archive?".to_string(),
        default: cx.mode == Mode::Yes,
        declined: format!(
            "{} is not taken over. Name another folder with --state",
            dir.display()
        ),
    });
    Ok(())
}

/// A backup folder on the disk that holds the state folder: warned about and
/// asked once, when it is new or changed.
fn warn_about_the_backup(
    cx: &mut Cx,
    had: &Had,
    folders: &[Folder],
    mounts: &[Mount],
    plan: &mut Plan,
) -> Result<(), StepError> {
    let backup = cx.answers.backup_dir.value.clone();
    let state = cx.answers.state.value.clone();
    if had.get(Role::Backup) == Some(backup.as_str()) {
        return Ok(());
    }
    let real = |role: Role| &folders[role as usize].real;
    let Some(shared) = shared_mount(cx, mounts, real(Role::State), real(Role::Backup))? else {
        return Ok(());
    };
    plan.questions.push(Question {
        words: vec![format!(
            "The backup folder {backup} is on the same {shared} as the state folder {state}: when \
             that is lost, the catalog and its copies are lost together."
        )],
        question: "Keep the copies there all the same?".to_string(),
        default: true,
        declined: "no backup folder. Name one on another disk with --backup-dir".to_string(),
    });
    Ok(())
}

/// The service user has to be in the operators' group itself: only a member
/// may give a folder that group's setgid mode, and tapectl does so to the
/// logs folder at every command.
fn join_the_operators(cx: &Cx, user: &Account, plan: &mut Plan) {
    let member = cx
        .host
        .group(OPS_GROUP)
        .is_some_and(|g| g.gid == user.gid || g.members.iter().any(|m| m == SERVICE_USER));
    if member {
        return;
    }
    plan.words.push(format!(
        "{SERVICE_USER} joins {OPS_GROUP}, so that the logs it writes are the group's to read."
    ));
    plan.actions.push(Action::root(
        &["usermod", "-aG", OPS_GROUP, SERVICE_USER],
        "the session logs are the operators' to read",
    ));
}

/// A folder on the way that stops the service user, or the operators on
/// their way to the logs.
#[derive(Debug)]
struct Way {
    dir: PathBuf,
    acl: Acl,
    user: bool,
    ops: Option<u32>,
}

/// The folder of the four, the service user's alone, that the logs are in.
fn logs_are_within(folders: &[Folder]) -> Option<&Folder> {
    let logs = &folders[Role::Logs as usize];
    folders
        .iter()
        .find(|f| f.role != Role::Logs && f.holds(&logs.dir, &logs.real))
}

/// Every folder that has to be opened, from `/` down.
fn closed_ways(cx: &mut Cx, folders: &[Folder], view: RootView) -> Result<Vec<Way>, StepError> {
    let mut acls = view.acls;
    let mut ways: BTreeMap<PathBuf, Way> = BTreeMap::new();
    for dir in view.closed {
        let acl = acls.get(&dir).cloned().unwrap_or_default();
        let way = Way {
            dir: dir.clone(),
            acl,
            user: true,
            ops: None,
        };
        ways.insert(dir, way);
    }
    // Inside a folder of the service user's alone the logs are its alone.
    let ops = cx.host.group(OPS_GROUP).map(|g| g.gid);
    let (Some(ops), None) = (ops, logs_are_within(folders)) else {
        return Ok(ways.into_values().collect());
    };
    let to_the_logs = folders[Role::Logs as usize].ways();
    let unknown: Vec<PathBuf> = to_the_logs
        .iter()
        .filter(|dir| !acls.contains_key(*dir))
        // Open to everyone; or gone since, which the folder's own look tells.
        .filter(|dir| match cx.host.stat(dir) {
            Ok(Some(stat)) => stat.mode & 0o001 == 0,
            Ok(None) => false,
            Err(_) => true,
        })
        .cloned()
        .collect();
    acls.extend(acls_of(cx, &unknown, false)?);
    for dir in to_the_logs {
        let Some(acl) = acls.remove(&dir) else {
            continue;
        };
        if acl.lets_through(None, &BTreeSet::from([ops])) {
            continue;
        }
        let way = ways.entry(dir.clone()).or_insert(Way {
            dir,
            acl,
            user: false,
            ops: None,
        });
        way.ops = Some(ops);
    }
    Ok(ways.into_values().collect())
}

fn open_the_way(folders: &[Folder], ways: &[Way], user: &Account, plan: &mut Plan) {
    let logs = &folders[Role::Logs as usize].dir;
    for way in ways {
        let name = way.dir.display().to_string();
        let uid = way.user.then_some(user.uid);
        let argv = way.acl.opening(&name, uid, way.ops);
        let others = way.acl.others_let_in(user.uid, way.ops);
        if !others.is_empty() {
            let line = argv.join(" ");
            let others = others.join(", ");
            if !way.user {
                plan.notes.push(format!(
                    "members of {OPS_GROUP} may not get through {name} to the logs in {logs}, and \
                     what lets them lets others in too that a mask holds back now ({others}), so \
                     setup leaves it: `sudo {line}`, if that is right"
                ));
                continue;
            }
            plan.questions.push(Question {
                words: vec![format!(
                    "{name} does not let {SERVICE_USER} through. Its ACL has entries that its \
                     mask holds back, and what lets {SERVICE_USER} pass lets these pass too: \
                     {others}."
                )],
                question: format!("Let them all pass through {name}?"),
                default: false,
                declined: format!(
                    "{name} is as it was, and {SERVICE_USER} cannot get through it. If all may \
                     pass: `sudo {line}`. If not, first take out each entry that should not \
                     count, with -n so that the mask stays (`sudo setfacl -n -x u:ID {name}`, or \
                     g:ID; for the folder's own group `sudo setfacl -n -m g::--- {name}`). Then \
                     run setup again; or name folders elsewhere"
                ),
            });
        }
        let who = match (way.user, way.ops.is_some()) {
            (true, false) => SERVICE_USER.to_string(),
            (true, true) => format!("{SERVICE_USER} or members of {OPS_GROUP}"),
            _ => format!("members of {OPS_GROUP}"),
        };
        let mut words = format!(
            "{name} does not let {who} through: they get the right to pass, there alone, and none \
             to list it."
        );
        if way.ops.is_some() {
            words.push_str(&format!(
                " The operators read the logs in {logs}; if they should not pass there, name \
                 another folder with --logs."
            ));
        }
        plan.words.push(words);
        plan.actions.push(Action::Root {
            argv,
            why: "the way to the archive's folders",
        });
    }
    if let Some(within) = logs_are_within(folders) {
        plan.words.push(format!(
            "The logs folder {logs} is inside the {}, so the operators cannot read the logs.",
            within.role
        ));
    }
}

/// What [`make_the_folders`] had left to do on each of `halves`.
fn finish_the_folders(halves: &[(&Folder, HalfMade)], mounts: &[Mount], plan: &mut Plan) {
    for (folder, half) in halves {
        let mount = mount_of(mounts, &folder.real);
        plan.words.push(format!(
            "The {} {} is there, empty, on {} ({}), as a stopped run of setup leaves one: it \
             becomes {SERVICE_USER}:{}, mode {:04o}.",
            folder.role,
            folder.dir,
            mount.target.display(),
            mount.source,
            folder.want.group,
            folder.want.mode
        ));
        give_the_folder(folder.dir.as_str(), folder.want, *half, plan);
    }
}

/// The owner and the mode of a folder `mkdir` made, from where it stands.
fn give_the_folder(dir: &str, want: Want, from: HalfMade, plan: &mut Plan) {
    if from == HalfMade::NotGiven {
        plan.actions.push(Action::root(
            &["chown", &format!("{SERVICE_USER}:{}", want.group), dir],
            "it is the service user's",
        ));
    }
    if want == SHARED {
        plan.actions.push(Action::root(
            &["chmod", "2750", dir],
            "and the operators read in it",
        ));
    }
}

fn make_the_folders(makes: &[Make], mounts: &[Mount], plan: &mut Plan) {
    for make in makes {
        let Make {
            dir,
            real,
            role,
            want,
        } = make;
        let mount = mount_of(mounts, real);
        let on = format!("on {} ({})", mount.target.display(), mount.source);
        let Some(role) = role else {
            plan.words
                .push(format!("New: {dir}, root's, mode 0755, {on}."));
            plan.actions.push(Action::root(
                &["mkdir", "-m", "0755", dir],
                "a folder on the way, on a filesystem that is mounted",
            ));
            continue;
        };
        plan.words.push(format!(
            "New: the {role} {dir}, {SERVICE_USER}:{}, mode {:04o}, {on}.",
            want.group, want.mode
        ));
        // Without -p: it makes this one folder, and fails when the one above
        // it went away since it was looked at.
        plan.actions.push(Action::root(
            &["mkdir", "-m", "0700", dir],
            "one of the archive's folders",
        ));
        give_the_folder(dir, *want, HalfMade::NotGiven, plan);
    }
}

fn write_the_config(cx: &Cx, had: &Had, plan: &mut Plan) {
    let folders = [Role::State, Role::Logs, Role::Staging];
    let named = folders
        .iter()
        .all(|role| had.get(*role) == Some(answer(cx, *role).value.as_str()));
    let group = cx.state.config.facts().and_then(|c| c.ops_group.as_deref());
    if named && group == Some(OPS_GROUP) {
        return;
    }
    let file = cx.places.config_file();
    let file = file.display();
    plan.words.push(if cx.state.config.facts().is_some() {
        format!("{file} gets this host's folders and the group {OPS_GROUP}; its other lines stay.")
    } else {
        format!("{file} is written, with this host's folders and the group {OPS_GROUP}.")
    });
    let mut args = vec!["setup-service".to_string(), "write-config".to_string()];
    for role in folders {
        args.push(role.flag().to_string());
        args.push(answer(cx, role).value.to_string());
    }
    plan.actions.push(Action::WriteConfig(args));
}

/// The priority the host's own file records, else the answers': step 6 names
/// a change of it, and writes the poll's drop-in again.
fn poll_priority(cx: &Cx) -> Result<PollPriority, StepError> {
    let on_host = &cx.answers.on_host;
    let priority = match &on_host.tape_nice {
        None => cx.answers.tape_priority.value,
        Some(nice) => TapePriority::new(
            "TAPECTL_TAPE_NICE",
            nice,
            "TAPECTL_TAPE_IONICE",
            on_host
                .tape_ionice
                .as_deref()
                .unwrap_or(DEFAULT_TAPE_IONICE),
        )?,
    };
    Ok(PollPriority {
        nice: priority.nice(),
        ionice: priority.ionice().map(|io| (io.class(), io.level())),
    })
}

const RELOAD: [&str; 2] = ["systemctl", "daemon-reload"];

/// Whether systemd has not read a unit's files since they changed: a run
/// stopped between the drop-ins and the reload.
fn reload_is_owed(cx: &mut Cx) -> bool {
    let units = Unit::ALL.map(Unit::service);
    let mut argv = vec![
        "systemctl",
        "show",
        "--property=NeedDaemonReload",
        "--value",
    ];
    argv.extend(units.iter().map(String::as_str));
    cx.host
        .look(&argv)
        .is_ok_and(|out| out.stdout.lines().any(|line| line == "yes"))
}

fn write_the_host_files(cx: &mut Cx, plan: &mut Plan) -> Result<(), StepError> {
    let file = cx.places.defaults_file();
    let current = cx.host.read(&file);
    let backup = cx.answers.backup_dir.value.to_string();
    let answers_file = cx.answers.answers_file.as_ref().map(|f| f.to_string());
    let mut set = vec![(BACKUP_KEY, backup.as_str())];
    if let Some(answers_file) = &answers_file {
        set.push((ANSWERS_KEY, answers_file));
    }
    let (text, changes) = defaults_with(current.as_deref(), &set);
    for change in &changes {
        let was = match &change.old {
            Some(old) => format!(" (it was {old})"),
            None => String::new(),
        };
        plan.words.push(format!(
            "{} will say: {}={}{was}",
            file.display(),
            change.key,
            change.new
        ));
    }
    if !changes.is_empty() {
        plan.actions.push(Action::Install { dest: file, text });
    }

    let folders: Vec<String> = Role::ALL
        .into_iter()
        .map(|role| answer(cx, role).value.to_string())
        .collect();
    let priority = poll_priority(cx)?;
    let mut changed = false;
    for unit in Unit::ALL {
        let dest = cx.places.unit_dropin(unit);
        let text = unit_dropin(
            &strs(&folders),
            (unit == Unit::DrivePoll).then_some(priority),
        );
        if cx.host.read(&dest).as_deref() == Some(text.as_str()) {
            continue;
        }
        changed = true;
        let dir = cx.places.unit_dropin_dir(unit);
        if cx.host.stat(&dir)?.is_none() {
            plan.actions.push(Action::root(
                &[
                    "install",
                    "-d",
                    "-m",
                    "0755",
                    "-o",
                    "root",
                    "-g",
                    "root",
                    &dir.display().to_string(),
                ],
                "the folder of a unit's own settings",
            ));
        }
        plan.actions.push(Action::Install { dest, text });
    }
    if changed {
        plan.words.push(
            "The three scheduled jobs are told these folders, so that none runs while one is not \
             mounted."
                .to_string(),
        );
    }
    let owed = !changed && reload_is_owed(cx);
    if owed {
        plan.words
            .push("The units' settings changed and systemd has not read them yet.".to_string());
    }
    if (changed || owed) && cx.systemd_runs()? {
        plan.actions
            .push(Action::root(&RELOAD, "systemd reads the units' settings"));
    }
    Ok(())
}

/// Each folder asked for, in a line.
fn the_places(cx: &Cx) -> Vec<String> {
    Role::ALL
        .into_iter()
        .map(|role| {
            let answer = answer(cx, role);
            let asked = if answer.source == Source::Default {
                " (the default; a run without --yes asks)"
            } else {
                ""
            };
            format!("the {role}: {}{asked}", answer.value)
        })
        .collect()
}

fn not_known_yet(cx: &mut Cx) -> Result<Vec<String>, StepError> {
    let mut lines = the_places(cx);
    if !cx.answers.requires_mounts.is_empty() {
        let mounts = mounts(cx)?;
        if let Err(why) = check_required_mounts(cx, &mounts) {
            return Ok(vec![format!("stop here: {why}")]);
        }
    }
    lines.push(
        "make and check them, and write the config and the units' settings: which of it is done \
         already is not known until step 1 has run"
            .to_string(),
    );
    Ok(lines)
}

impl Step for Places {
    fn name(&self) -> &'static str {
        "places"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            return not_known_yet(cx).map(StepState::Todo);
        }
        let had = what_the_host_has(cx)?;
        settle(cx, &had)?;
        let plan = match look(cx, &had) {
            Ok(plan) => plan,
            Err(Stop::Refused(why)) => {
                return Ok(StepState::Todo(vec![format!("stop here: {why}")]))
            }
            Err(Stop::Failed(e)) => return Err(e),
        };
        if plan.questions.is_empty() && plan.actions.is_empty() {
            let named: Vec<String> = Role::ALL
                .into_iter()
                .map(|role| format!("the {role} {}", answer(cx, role).value))
                .collect();
            let note = std::iter::once(named.join(", ")).chain(plan.notes);
            return Ok(StepState::Done(note.collect::<Vec<_>>().join("; ")));
        }
        let mut lines = the_places(cx);
        for question in plan.questions {
            lines.extend(question.words);
            lines.push(format!("ask: {}", question.question));
        }
        lines.extend(plan.words);
        lines.extend(plan.notes);
        lines.extend(plan.actions.iter().filter_map(|a| a.line(cx)));
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let had = what_the_host_has(cx)?;
        settle(cx, &had)?;
        ask(cx)?;
        let plan = look(cx, &had)?;
        for question in &plan.questions {
            for line in &question.words {
                cx.say(&format!("  {line}"));
            }
            if !cx.confirm(&question.question, question.default)? {
                return Err(StepError::Declined {
                    what: question.declined.clone(),
                });
            }
        }
        for line in &plan.words {
            cx.say(&format!("  {line}"));
        }
        for note in &plan.notes {
            cx.say(&format!("  note: {note}."));
        }
        let lines: Vec<String> = plan.actions.iter().filter_map(|a| a.line(cx)).collect();
        if lines.is_empty() {
            return Ok(());
        }
        if !cx.consent(&lines, "Do all this?")? {
            if plan.only_the_operators_way {
                cx.say("  Not done: the operators cannot read the logs. Nothing else needs it.");
                return Ok(());
            }
            return Err(StepError::Declined {
                what: "nothing was made and nothing was written, and no later step can go on \
                       without these folders"
                    .to_string(),
            });
        }
        plan.actions.iter().try_for_each(|action| action.apply(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::answers::{Answers, OnHost, Resolved, SystemFlags};
    use super::super::super::host::{Call, FakeHost, FileStat, GroupEntry, Host};
    use super::super::super::places::SystemPlaces;
    use super::super::super::service::DirFacts;
    use super::super::super::state::{ArchiveState, ConfigFacts, ConfigState, PathsFacts};
    use super::super::super::transcript::Transcript;
    use super::super::super::{drive, STATE_ARGS};
    use super::*;
    use crate::setup::{Ask, Facts};

    const ONE_DISK: &str = "/ /dev/vda1 254:1\n";
    const RELOAD_LOOK: [&str; 7] = [
        "systemctl",
        "show",
        "--property=NeedDaemonReload",
        "--value",
        "tapectl-audit.service",
        "tapectl-backup.service",
        "tapectl-drive-poll.service",
    ];
    const UNITS: [&str; 3] = ["tapectl-audit", "tapectl-backup", "tapectl-drive-poll"];

    struct World {
        host: FakeHost,
        state: ArchiveState,
        flags: SystemFlags,
        file: Option<String>,
        mode: Mode,
        input: &'static str,
        said: Transcript,
    }

    fn facts(gid: u32, mode: u32) -> DirFacts {
        DirFacts {
            uid: 990,
            gid,
            mode,
            readable: true,
        }
    }

    fn private() -> DirProbe {
        DirProbe::Writable(facts(990, 0o700))
    }

    fn shared() -> DirProbe {
        DirProbe::Writable(facts(989, 0o2750))
    }

    fn missing(first: &str) -> DirProbe {
        DirProbe::Missing {
            first_missing: first.into(),
        }
    }

    impl World {
        /// A host whose mounts are `mounts`, with the accounts, and nothing
        /// else: no folder has been probed.
        fn new(mounts: &str) -> World {
            let said = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(said.clone());
            host.with_user(Account {
                name: "tapectl".into(),
                uid: 990,
                gid: 990,
                home: "/".into(),
                shell: "/bin/sh".into(),
            });
            for (name, gid, members) in [
                ("tapectl", 990, vec![]),
                ("tapectl-ops", 989, vec!["tapectl"]),
            ] {
                host.with_group(GroupEntry {
                    name: name.into(),
                    gid,
                    members: members.into_iter().map(String::from).collect(),
                });
            }
            host.with_file("/usr/bin/tapectl", "");
            host.with_stat("/run/systemd/system", FileStat::dir(0, 0, 0o755));
            host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            host.script_look(&FINDMNT, Output::ok(mounts));
            host.script_look(&RELOAD_LOOK, Output::ok("no\n\nno\n\nno\n"));
            host.script_root(&RELOAD, Output::ok(""));
            for unit in UNITS {
                let dir = format!("/etc/systemd/system/{unit}.service.d");
                host.script_root(
                    &[
                        "install", "-d", "-m", "0755", "-o", "root", "-g", "root", &dir,
                    ],
                    Output::ok(""),
                );
            }
            World {
                host,
                state: ArchiveState::default(),
                flags: SystemFlags::default(),
                file: None,
                mode: Mode::Ask,
                input: "\n\n\n\n\n\n",
                said,
            }
        }

        /// The package was installed on a host of one disk, and steps 1 and
        /// 2 ran.
        fn stock() -> World {
            let mut world = World::new(ONE_DISK);
            world.probes("/var/lib/tapectl", &[private()]);
            world.probes("/var/log/tapectl", &[shared()]);
            for dir in ["/var/lib/tapectl/staging", "/var/backups/tapectl"] {
                world.is_made(dir, "tapectl", false);
            }
            world.writes_config(
                "/var/lib/tapectl",
                "/var/log/tapectl",
                "/var/lib/tapectl/staging",
            );
            world
        }

        /// The step is done there.
        fn finished() -> World {
            let mut world = World::stock();
            world.state = configured(
                Some("/var/lib/tapectl"),
                Some("/var/log/tapectl"),
                "/var/lib/tapectl/staging",
            );
            let folders = [
                "/var/lib/tapectl",
                "/var/log/tapectl",
                "/var/lib/tapectl/staging",
                "/var/backups/tapectl",
            ];
            world.now_there("/var/lib/tapectl/staging");
            world.now_there("/var/backups/tapectl");
            world.host.with_file(
                "/etc/default/tapectl",
                "# mine\nTAPECTL_BACKUP_DIR=/var/backups/tapectl\nTAPECTL_TAPE_NICE=-5\n\
                 TAPECTL_TAPE_IONICE=-c2 -n1\n",
            );
            for unit in UNITS {
                let priority = (unit == "tapectl-drive-poll").then_some(PollPriority {
                    nice: Some(-5),
                    ionice: Some((2, Some(1))),
                });
                world.host.with_file(
                    format!("/etc/systemd/system/{unit}.service.d/10-paths.conf"),
                    unit_dropin(&folders, priority),
                );
                world.host.with_stat(
                    format!("/etc/systemd/system/{unit}.service.d"),
                    FileStat::dir(0, 0, 0o755),
                );
            }
            world
        }

        fn probes(&mut self, dir: &str, answers: &[DirProbe]) {
            for answer in answers {
                self.host.script_service(
                    &["setup-service", "probe-dir", dir],
                    Output::ok(answer.to_json()),
                );
            }
        }

        /// `dir` is missing until root made it: seen so by the step's state
        /// and by its run.
        fn is_made(&mut self, dir: &str, group: &str, ops: bool) {
            let there = if ops { shared() } else { private() };
            self.probes(dir, &[missing(dir), missing(dir), there]);
            self.may_make(dir, group);
        }

        fn may_make(&mut self, dir: &str, group: &str) {
            self.root(&["mkdir", "-m", "0700", dir]);
            self.root(&["chown", &format!("tapectl:{group}"), dir]);
            self.root(&["chmod", "2750", dir]);
        }

        /// Forget the missing answers of [`World::is_made`].
        fn now_there(&mut self, dir: &str) {
            for _ in 0..2 {
                self.host
                    .service(&["setup-service", "probe-dir", dir])
                    .unwrap();
            }
        }

        fn root(&mut self, argv: &[&str]) {
            self.host.script_root(argv, Output::ok(""));
        }

        fn writes_config(&mut self, state: &str, logs: &str, staging: &str) {
            self.host.script_service(
                &[
                    "setup-service",
                    "write-config",
                    "--state",
                    state,
                    "--logs",
                    logs,
                    "--staging",
                    staging,
                ],
                Output::ok("{\"changed\":true}\n"),
            );
        }

        fn with<T>(&mut self, body: impl FnOnce(&mut Cx) -> T) -> T {
            self.host.set_non_interactive(self.mode == Mode::Yes);
            self.host
                .script_service(&STATE_ARGS, Output::ok(self.state.to_json()));
            let places = SystemPlaces::host();
            let defaults = self.host.read(&places.defaults_file());
            let path = CheckedPath::new("--answers", "/etc/tapectl/host.toml").unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let answers = self.file.as_ref().map(|text| {
                let file = tmp.path().join("host.toml");
                std::fs::write(&file, text).unwrap();
                Answers::load(&file).unwrap()
            });
            let answers = Resolved::resolve(
                &self.flags,
                answers.as_ref().map(|a| (&path, a)),
                &OnHost::read(&self.state, defaults.as_deref()),
                &places,
                "op",
            )
            .unwrap();
            let facts = Facts {
                user: "op".into(),
                euid: 1000,
                user_home: "/home/op".into(),
                groups: vec![],
                path_var: "".into(),
                unit_dir: "/nonexistent".into(),
                by_id_dir: "/nonexistent".into(),
                tapectl_exe: "/usr/bin/tapectl".into(),
                stdin_is_terminal: true,
                linger: false,
            };
            let service_side = super::super::super::service_side(&self.host).unwrap();
            let mut input = self.input.as_bytes();
            body(&mut Cx {
                mode: self.mode,
                answers,
                host: &mut self.host,
                ask: Ask {
                    mode: self.mode,
                    input: &mut input,
                },
                places,
                facts: &facts,
                state: self.state.clone(),
                service_side,
                transcript: self.said.clone(),
                version: "2.6.0".into(),
            })
        }

        /// The step, as the driver runs it.
        fn run(&mut self) -> Result<(), StepError> {
            self.with(|cx| drive(&[Box::new(Places)], cx, None))
                .map_err(|e| match e {
                    SetupError::Step { source, .. } => source,
                    other => panic!("{other}"),
                })
        }

        fn state(&mut self) -> StepState {
            self.with(|cx| Places.state(cx)).unwrap()
        }

        /// The refusal of a run that changed nothing, which the step's state
        /// says too.
        fn refused(&mut self) -> PlaceRefusal {
            let err = self.run().unwrap_err();
            let refusal = err
                .refusal::<PlaceRefusal>()
                .unwrap_or_else(|| panic!("{err}"))
                .clone();
            assert_eq!(self.changes(), Vec::<String>::new());
            refusal
        }

        fn declined(&mut self) -> String {
            let StepError::Declined { what } = self.run().unwrap_err() else {
                panic!("not a no");
            };
            assert_eq!(self.changes(), Vec::<String>::new());
            what
        }

        /// The lines that change something, in order.
        fn changes(&self) -> Vec<String> {
            let lines = self.host.lines();
            self.host
                .calls()
                .iter()
                .zip(lines)
                .filter(|(call, _)| match call {
                    Call::Root { .. } | Call::RootInstall { .. } => true,
                    Call::Service { args } => args[1] == "write-config",
                    _ => false,
                })
                .map(|(_, line)| line)
                .collect()
        }

        fn says(&self, words: &str) -> bool {
            self.said.text().contains(words)
        }

        fn text(&self, file: &str) -> String {
            self.host.read(Path::new(file)).unwrap()
        }
    }

    fn configured(state: Option<&str>, logs: Option<&str>, staging: &str) -> ArchiveState {
        ArchiveState {
            config: ConfigState::Loaded(Box::new(ConfigFacts {
                staging_dir: staging.into(),
                ops_group: Some("tapectl-ops".into()),
                ..ConfigFacts::default()
            })),
            paths: (state.is_some() || logs.is_some()).then(|| PathsFacts {
                state: state.map(Into::into),
                logs: logs.map(Into::into),
            }),
            state_dir_exists: true,
            ..ArchiveState::default()
        }
    }

    const CONFIG_LINE: &str = "sudo -u tapectl -H /usr/bin/tapectl --config \
                               /etc/tapectl/config.toml setup-service write-config --state \
                               /var/lib/tapectl --logs /var/log/tapectl --staging \
                               /var/lib/tapectl/staging";
    const DEFAULTS_LINE: &str =
        "sudo install -m 0644 -o root -g root <temporary file> /etc/default/tapectl";

    /// The three drop-ins' lines, and the reload's.
    fn unit_lines() -> Vec<String> {
        let mut lines = Vec::new();
        for unit in UNITS {
            let dir = format!("/etc/systemd/system/{unit}.service.d");
            lines.push(format!("sudo install -d -m 0755 -o root -g root {dir}"));
            lines.push(format!(
                "sudo install -m 0644 -o root -g root <temporary file> {dir}/10-paths.conf"
            ));
        }
        lines.push("sudo systemctl daemon-reload".into());
        lines
    }

    fn stock_lines() -> Vec<String> {
        let mut lines: Vec<String> = [
            "sudo mkdir -m 0700 /var/lib/tapectl/staging",
            "sudo chown tapectl:tapectl /var/lib/tapectl/staging",
            "sudo mkdir -m 0700 /var/backups/tapectl",
            "sudo chown tapectl:tapectl /var/backups/tapectl",
            CONFIG_LINE,
            DEFAULTS_LINE,
        ]
        .map(String::from)
        .to_vec();
        lines.extend(unit_lines());
        lines
    }

    #[test]
    fn a_fresh_host_gets_its_folders_its_config_and_the_units_settings_in_order() {
        let mut world = World::stock();
        world.run().unwrap();
        assert_eq!(world.changes(), stock_lines());
        // Shown whole before the first ran, behind one yes.
        let said = world.said.lines();
        let ran = said
            .iter()
            .position(|l| l == "+ sudo mkdir -m 0700 /var/lib/tapectl/staging")
            .unwrap();
        for line in stock_lines() {
            let shown = said.iter().position(|l| l == &format!("    {line}"));
            assert!(shown.unwrap() < ran, "{line}");
        }
        assert_eq!(
            said.iter().filter(|l| l.contains("Do all this?")).count(),
            1
        );
        // The four questions, and the one about the one disk.
        for asked in [
            "The state folder: /var/lib/tapectl",
            "The logs folder: /var/log/tapectl",
            "The staging folder: /var/lib/tapectl/staging",
            "The backup folder: /var/backups/tapectl",
            "Keep the copies there all the same?: yes",
        ] {
            assert!(world.says(asked), "{asked}");
        }
        assert!(world.says("mode 0700, on / (/dev/vda1)."));
        // What was written.
        assert!(world
            .text("/etc/default/tapectl")
            .ends_with("\nTAPECTL_BACKUP_DIR=/var/backups/tapectl\n"));
        let folders = "/var/lib/tapectl /var/log/tapectl /var/lib/tapectl/staging \
                       /var/backups/tapectl";
        for unit in UNITS {
            let text = world.text(&format!(
                "/etc/systemd/system/{unit}.service.d/10-paths.conf"
            ));
            assert!(text.contains(&format!("\nRequiresMountsFor={folders}\n")));
            assert_eq!(text.contains("\nNice=-10\n"), unit == "tapectl-drive-poll");
        }
    }

    #[test]
    fn under_yes_the_defaults_are_taken_and_the_one_disk_is_said() {
        let mut world = World::stock();
        world.mode = Mode::Yes;
        world.run().unwrap();
        let lines: Vec<String> = stock_lines()
            .iter()
            .map(|line| line.replacen("sudo", "sudo -n", 1))
            .collect();
        assert_eq!(world.changes(), lines);
        assert!(world.says("on the same filesystem as the state folder /var/lib/tapectl"));
    }

    #[test]
    fn a_dry_run_says_all_of_it_and_changes_nothing() {
        let mut world = World::stock();
        world.mode = Mode::DryRun;
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        for line in stock_lines() {
            assert!(world.says(&format!("  would: {line}\n")), "{line}");
        }
        assert!(world.says("would: the state folder: /var/lib/tapectl (the default;"));
        assert!(world.says("would: ask: Keep the copies there all the same?"));
    }

    #[test]
    fn a_dry_run_before_step_1_ran_does_not_say_there_is_nothing() {
        let mut world = World::stock();
        world.mode = Mode::DryRun;
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(0, 0, 0o755));
        world.run().unwrap();
        assert_eq!(world.host.calls(), []);
        assert!(world.says("not known until step 1 has run"));
        assert!(world.says("the state folder: /var/lib/tapectl"));
        // The mount points can be asked about all the same.
        world.file = Some("requires-mount = [\"/srv/a\"]\n".into());
        world.run().unwrap();
        assert!(world.says("would: stop here: /srv/a is not mounted"));
    }

    #[test]
    fn a_no_changes_nothing_and_says_what_is_left_undone() {
        let mut world = World::stock();
        world.input = "\n\n\n\n\nn\n";
        assert!(world.declined().starts_with("nothing was made"));
        let mut world = World::stock();
        world.input = "\n\n\n\nn\n";
        assert!(world.declined().contains("--backup-dir"));
    }

    #[test]
    fn a_finished_host_is_done_in_one_line_and_changes_nothing() {
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            let mut world = World::finished();
            world.mode = mode;
            world.input = "";
            world.run().unwrap();
            assert_eq!(world.changes(), Vec::<String>::new());
            assert!(world.says(
                "already done: the state folder /var/lib/tapectl, the logs folder \
                 /var/log/tapectl, the staging folder /var/lib/tapectl/staging, the backup \
                 folder /var/backups/tapectl\n"
            ));
        }
        // A logs folder tapectl itself left without its setgid bit is right.
        let mut world = World::finished();
        world.host.script_service(
            &["setup-service", "probe-dir", "/var/log/tapectl"],
            Output::ok(DirProbe::Writable(facts(989, 0o750)).to_json()),
        );
        world.probe_once("/var/log/tapectl");
        assert!(matches!(world.state(), StepState::Done(_)));
    }

    impl World {
        fn probe_once(&mut self, dir: &str) {
            self.host
                .service(&["setup-service", "probe-dir", dir])
                .unwrap();
        }
    }

    #[test]
    fn a_half_done_host_gets_what_is_left() {
        // Stopped after the folders: no config yet.
        let mut world = World::stock();
        world.now_there("/var/lib/tapectl/staging");
        world.now_there("/var/backups/tapectl");
        world.run().unwrap();
        assert_eq!(world.changes(), stock_lines()[4..]);

        // Stopped after the first of the drop-ins.
        let mut world = World::finished();
        for unit in ["tapectl-backup", "tapectl-drive-poll"] {
            let dir = format!("/etc/systemd/system/{unit}.service.d");
            world.host.remove(Path::new(&dir));
            world
                .host
                .remove(Path::new(&format!("{dir}/10-paths.conf")));
        }
        world.run().unwrap();
        assert_eq!(world.changes(), unit_lines()[2..]);
        // The priority is the host's own, for step 6 to change.
        let poll = "/etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf";
        assert!(world.text(poll).contains("\nNice=-5\n"));

        // Stopped before the reload.
        let mut world = World::finished();
        world.host.look(&RELOAD_LOOK).unwrap();
        world
            .host
            .script_look(&RELOAD_LOOK, Output::ok("no\n\nyes\n\nno\n"));
        world.host.look(&RELOAD_LOOK).unwrap();
        world.run().unwrap();
        assert_eq!(world.changes(), ["sudo systemctl daemon-reload"]);
    }

    /// A container: the drop-ins are made all the same, and nothing is asked
    /// to read them.
    #[test]
    fn a_host_where_systemd_does_not_run_is_not_reloaded() {
        let mut world = World::stock();
        world.host.remove(Path::new("/run/systemd/system"));
        world.run().unwrap();
        let mut lines = unit_lines();
        assert_eq!(lines.pop().unwrap(), "sudo systemctl daemon-reload");
        let changes = world.changes();
        assert!(changes.ends_with(&lines), "{changes:?}");
    }

    #[test]
    fn the_service_user_joins_the_operators_group_first() {
        let mut world = World::stock();
        world.host.with_group(GroupEntry {
            name: "tapectl-ops".into(),
            gid: 989,
            members: vec!["op".into()],
        });
        world.root(&["usermod", "-aG", "tapectl-ops", "tapectl"]);
        world.run().unwrap();
        assert_eq!(world.changes()[0], "sudo usermod -aG tapectl-ops tapectl");
        assert_eq!(world.changes()[1..], stock_lines());
    }

    // ── home2: closed folders and folders on the way ─────────────────────

    const HOME2: &str = "/ /dev/sda2 8:2\n/srv/archive_meta /dev/mapper/meta 254:1\n\
                         /srv/acache /dev/md5 9:5\n/srv/local_backup /dev/mapper/backup 254:3\n";

    fn acl(dir: &str, group_bits: &str, more: &str) -> String {
        format!(
            "# file: {dir}\n# owner: 0\n# group: 0\nuser::rwx\n{more}group::{group_bits}\n\
             other::---\n\n"
        )
    }

    /// The host of `contrib/hosts/home2.toml` before anything was made.
    fn home2() -> World {
        home2_with(&acl("/srv/acache", "--x", ""), "")
    }

    /// The same, with `acache_acl` for the ACL of `/srv/acache`, and `there` for
    /// what root sees besides the ways.
    fn home2_with(acache_acl: &str, there: &str) -> World {
        let mut world = World::new(HOME2);
        world.file = Some(include_str!("../../../../contrib/hosts/home2.toml").to_string());
        let closed = |ancestor: &str| DirProbe::NotTraversable {
            ancestor: ancestor.into(),
        };
        let meta = closed("/srv/archive_meta");
        let acache = closed("/srv/acache");
        for (dir, probe, after) in [
            ("/srv/archive_meta/tapectl", &meta, private()),
            ("/srv/archive_meta/tapectl-logs", &meta, shared()),
            ("/srv/acache/tapectl/staging", &acache, private()),
        ] {
            world.probes(dir, &[probe.clone(), probe.clone(), after]);
        }
        world.is_made("/srv/local_backup/tapectl", "tapectl", false);
        world.may_make("/srv/archive_meta/tapectl", "tapectl");
        world.may_make("/srv/archive_meta/tapectl-logs", "tapectl-ops");
        world.may_make("/srv/acache/tapectl/staging", "tapectl");
        world.root(&["mkdir", "-m", "0755", "/srv/acache/tapectl"]);
        world.root(&["setfacl", "-m", "u:tapectl:x", "/srv/acache"]);
        let both = "u:tapectl:x,g:tapectl-ops:x";
        world.root(&["setfacl", "-m", both, "/srv/archive_meta"]);
        world.root_sees(&format!(
            "41ed 0 0 /\n41ed 0 0 /srv\n41c8 0 0 /srv/acache\n41e8 0 0 /srv/archive_meta\n{there}"
        ));
        world.host.script_root_look(
            &[
                "getfacl",
                "-p",
                "-n",
                "/",
                "/srv",
                "/srv/acache",
                "/srv/archive_meta",
            ],
            Output::ok(format!(
                "{}{}{}{}",
                acl("/", "r-x", "").replace("other::---", "other::r-x"),
                acl("/srv", "r-x", "").replace("other::---", "other::r-x"),
                acache_acl,
                acl("/srv/archive_meta", "r-x", ""),
            )),
        );
        world
            .host
            .script_look(&["id", "-G", "tapectl"], Output::ok("990 6 989\n"));
        world.host.script_look(
            &[
                "lsblk",
                "-s",
                "-n",
                "-r",
                "-o",
                "NAME,TYPE",
                "/dev/mapper/meta",
            ],
            Output::ok("meta crypt\nsda1 part\nsda disk\n"),
        );
        world.host.script_look(
            &[
                "lsblk",
                "-s",
                "-n",
                "-r",
                "-o",
                "NAME,TYPE",
                "/dev/mapper/backup",
            ],
            Output::ok("backup crypt\nmd3 raid1\nsdc1 part\nsdc disk\nsdd1 part\nsdd disk\n"),
        );
        world.writes_config(
            "/srv/archive_meta/tapectl",
            "/srv/archive_meta/tapectl-logs",
            "/srv/acache/tapectl/staging",
        );
        world
    }

    const ROOT_STAT: [&str; 11] = [
        "stat",
        "-c",
        "%f %u %g %n",
        "/",
        "/srv",
        "/srv/acache",
        "/srv/acache/tapectl",
        "/srv/acache/tapectl/staging",
        "/srv/archive_meta",
        "/srv/archive_meta/tapectl",
        "/srv/archive_meta/tapectl-logs",
    ];

    impl World {
        fn root_sees(&mut self, lines: &str) {
            // It exits 1 for the ones that are not there.
            self.host
                .script_root_look(&ROOT_STAT, Output::exited(1, lines));
        }
    }

    #[test]
    fn home2_gets_the_right_to_pass_the_folder_on_the_way_and_its_own() {
        let mut world = home2();
        world.input = "\n";
        world.run().unwrap();
        let folders = "--state /srv/archive_meta/tapectl --logs /srv/archive_meta/tapectl-logs \
                       --staging /srv/acache/tapectl/staging";
        let mut lines: Vec<String> = [
            "sudo setfacl -m u:tapectl:x /srv/acache",
            "sudo setfacl -m u:tapectl:x,g:tapectl-ops:x /srv/archive_meta",
            "sudo mkdir -m 0700 /srv/archive_meta/tapectl",
            "sudo chown tapectl:tapectl /srv/archive_meta/tapectl",
            "sudo mkdir -m 0700 /srv/archive_meta/tapectl-logs",
            "sudo chown tapectl:tapectl-ops /srv/archive_meta/tapectl-logs",
            "sudo chmod 2750 /srv/archive_meta/tapectl-logs",
            "sudo mkdir -m 0755 /srv/acache/tapectl",
            "sudo mkdir -m 0700 /srv/acache/tapectl/staging",
            "sudo chown tapectl:tapectl /srv/acache/tapectl/staging",
            "sudo mkdir -m 0700 /srv/local_backup/tapectl",
            "sudo chown tapectl:tapectl /srv/local_backup/tapectl",
        ]
        .map(String::from)
        .to_vec();
        lines.push(format!(
            "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml setup-service \
             write-config {folders}"
        ));
        lines.push(DEFAULTS_LINE.into());
        lines.extend(unit_lines());
        assert_eq!(world.changes(), lines);
        // The filesystem of each, and no question but the one yes.
        assert!(world.says("0700, on /srv/archive_meta (/dev/mapper/meta)."));
        assert!(world.says("root's, mode 0755, on /srv/acache (/dev/md5)."));
        assert!(!world.says("Keep the copies"));
        // The operators' way is to the logs alone, and it is said why.
        assert!(
            world.says("/srv/archive_meta does not let tapectl or members of tapectl-ops through")
        );
        assert!(world.says("read the logs in /srv/archive_meta/tapectl-logs"));
        // The answers file is recorded.
        assert!(world
            .text("/etc/default/tapectl")
            .contains("\nTAPECTL_SETUP_ANSWERS=/etc/tapectl/host.toml\n"));
    }

    #[test]
    fn a_volume_that_is_not_mounted_stops_it_before_anything_is_looked_for() {
        let without = HOME2.replace("/srv/archive_meta /dev/mapper/meta 254:1\n", "");
        let mut unmounted = World::new(&without);
        unmounted.file = home2().file;
        assert_eq!(
            unmounted.refused(),
            PlaceRefusal::NotMounted {
                mounts: vec!["/srv/archive_meta".into()]
            }
        );
        // No folder was even probed.
        assert!(!unmounted.says("probe-dir"));
    }

    #[test]
    fn a_missing_parent_is_refused_unless_a_mount_proves_it() {
        // The control is `home2_gets_the_right_to_pass_...`: the same folders,
        // with the mount named.
        let mut world = home2();
        let text = world.file.take().unwrap();
        world.file = Some(text.replace("\"/srv/acache\", ", ""));
        assert_eq!(
            world.refused(),
            PlaceRefusal::ParentMissing {
                role: Role::Staging,
                dir: "/srv/acache/tapectl/staging".into(),
                missing: "/srv/acache/tapectl".into(),
            }
        );
        // On a host with no answers file, the same.
        let mut world = World::stock();
        world.flags.backup_dir = Some("/mnt/usb/tapectl".into());
        world.probes("/mnt/usb/tapectl", &[missing("/mnt/usb")]);
        assert!(matches!(
            world.refused(),
            PlaceRefusal::ParentMissing { missing, .. } if missing == Path::new("/mnt/usb")
        ));
    }

    #[test]
    fn a_state_folder_made_now_is_a_parent_that_is_there() {
        let mut world = World::stock();
        world.input = "\n\n\n\n\n\n";
        world.flags.state = Some("/data/tapectl".into());
        world.is_made("/data/tapectl", "tapectl", false);
        world.may_make("/data/tapectl/staging", "tapectl");
        world.probes(
            "/data/tapectl/staging",
            &[
                missing("/data/tapectl"),
                missing("/data/tapectl"),
                private(),
            ],
        );
        world.writes_config("/data/tapectl", "/var/log/tapectl", "/data/tapectl/staging");
        world.run().unwrap();
        assert_eq!(
            world.changes()[..3],
            [
                "sudo mkdir -m 0700 /data/tapectl",
                "sudo chown tapectl:tapectl /data/tapectl",
                "sudo mkdir -m 0700 /data/tapectl/staging",
            ]
        );
    }

    #[test]
    fn a_way_that_stays_closed_and_a_link_on_it_are_refused() {
        let dir = "/srv/acache/tapectl/staging";
        let closed = DirProbe::NotTraversable {
            ancestor: "/srv/acache".into(),
        };
        // It answers "closed" to the state's look, the run's, and after.
        let mut still = home2();
        still.input = "\n";
        still.probes(dir, &[closed.clone(), closed.clone(), closed]);
        for _ in 0..3 {
            still.probe_once(dir);
        }
        let err = still.run().unwrap_err();
        assert_eq!(
            err.refusal::<PlaceRefusal>(),
            Some(&PlaceRefusal::StillClosed {
                role: Role::Staging,
                dir: dir.into(),
                found: "/srv/acache does not let it through".into(),
            })
        );
        // Nothing names it: the config was not written.
        assert!(!still.changes().iter().any(|l| l.contains("write-config")));

        let mut linked = World::new(HOME2);
        linked.file = still.file.clone();
        let meta = DirProbe::NotTraversable {
            ancestor: "/srv/archive_meta".into(),
        };
        linked.probes("/srv/archive_meta/tapectl", std::slice::from_ref(&meta));
        linked.probes("/srv/archive_meta/tapectl-logs", &[shared()]);
        linked.probes(dir, &[private()]);
        linked.probes("/srv/local_backup/tapectl", &[private()]);
        linked.host.script_root_look(
            &[
                "stat",
                "-c",
                "%f %u %g %n",
                "/",
                "/srv",
                "/srv/archive_meta",
                "/srv/archive_meta/tapectl",
            ],
            Output::ok(
                "41ed 0 0 /\n41ed 0 0 /srv\n41e8 0 0 /srv/archive_meta\n\
                 a1ff 0 0 /srv/archive_meta/tapectl\n",
            ),
        );
        linked.host.script_root_look(
            &["getfacl", "-p", "-n", "/", "/srv", "/srv/archive_meta"],
            Output::ok(format!(
                "{}{}{}",
                acl("/", "r-x", ""),
                acl("/srv", "r-x", ""),
                acl("/srv/archive_meta", "r-x", "")
            )),
        );
        linked
            .host
            .script_look(&["id", "-G", "tapectl"], Output::ok("990\n"));
        assert!(matches!(
            linked.refused(),
            PlaceRefusal::ThroughALink { link, .. } if link == Path::new("/srv/archive_meta/tapectl")
        ));
    }

    #[test]
    fn who_may_pass_is_judged_as_the_kernel_does() {
        let groups = BTreeSet::from([990, 989]);
        let may = |text: &str| Acl::parse(text).lets_through(Some(990), &groups);
        let head = "# file: /x\n# owner: 0\n# group: 0\nuser::rwx\n";
        for (rest, passes) in [
            ("group::r-x\nother::---\n", false),
            ("group::---\nother::--x\n", true),
            ("user:990:--x\ngroup::---\nmask::--x\nother::---\n", true),
            ("user:990:--x\ngroup::---\nmask::r--\nother::--x\n", false),
            ("user:990:---\ngroup::---\nmask::--x\nother::--x\n", false),
            ("user:991:--x\ngroup::---\nmask::--x\nother::---\n", false),
            ("group::---\ngroup:989:r-x\nmask::r-x\nother::---\n", true),
            (
                "group::---\ngroup:989:r-x\t#effective:r--\nmask::r--\nother::--x\n",
                false,
            ),
            (
                "group::r-x\nother::---\ndefault:user:990:rwx\ndefault:other::rwx\n",
                false,
            ),
        ] {
            assert_eq!(may(&format!("{head}{rest}")), passes, "{rest}");
        }
        // Its own folder, and one of its group.
        assert!(!may(
            "# owner: 990\n# group: 0\nuser::rw-\ngroup::r-x\nother::r-x\n"
        ));
        assert!(may(
            "# owner: 0\n# group: 990\nuser::---\ngroup::--x\nother::---\n"
        ));
        assert!(!may(
            "# owner: 0\n# group: 990\nuser::--x\ngroup::---\nother::--x\n"
        ));
    }

    /// A finished host whose `/var/log` is closed to everyone but root and
    /// the service user, as `getfacl` says it: `more` is the ACL's other lines.
    fn closed_logs(more: &str) -> World {
        let mut world = World::finished();
        world.host.with_stat("/var/log", FileStat::dir(0, 0, 0o750));
        world.host.script_look(
            &["getfacl", "-p", "-n", "/var/log"],
            Output::ok(acl("/var/log", "r-x", &format!("user:990:--x\n{more}"))),
        );
        world.root(&["setfacl", "-n", "-m", "g:tapectl-ops:x", "/var/log"]);
        world
    }

    #[test]
    fn the_operators_get_through_to_the_logs_where_only_they_are_stopped() {
        const LINE: &str = "setfacl -n -m g:tapectl-ops:x /var/log";
        for (mode, sudo) in [(Mode::Ask, "sudo"), (Mode::Yes, "sudo -n")] {
            let mut world = closed_logs("mask::r-x\n");
            world.mode = mode;
            world.input = "\n";
            world.run().unwrap();
            assert_eq!(world.changes(), [format!("{sudo} {LINE}")]);
            assert!(world.says("/var/log does not let members of tapectl-ops through"));
        }
        let mut world = closed_logs("mask::r-x\n");
        world.mode = Mode::DryRun;
        world.run().unwrap();
        assert!(world.says(&format!("would: sudo {LINE}\n")));
        // A no stops nothing else.
        let mut world = closed_logs("mask::r-x\n");
        world.input = "n\n";
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says("Not done: the operators cannot read the logs"));
        // With the entry it is done.
        let mut world = closed_logs("group:989:--x\nmask::r-x\n");
        world.run().unwrap();
        assert!(world.says("already done: the state folder"));
        // What a mask holds back is not let loose for this: it is said.
        let mut world = closed_logs("user:1001:rwx\nmask::---\n");
        world.mode = Mode::Yes;
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says("already done: the state folder"));
        assert!(world.says("(uid 1001, gid 0), so setup leaves it"));
        assert!(world.says("`sudo setfacl -m g:tapectl-ops:x,m::x /var/log`"));
        // The operator cannot reach it: root looks.
        let mut world = closed_logs("");
        let look = ["getfacl", "-p", "-n", "/var/log"];
        world.host = {
            let mut fresh = World::finished().host;
            fresh.set_transcript(world.said.clone());
            fresh.with_stat("/var/log", FileStat::dir(0, 0, 0o750));
            fresh.script_look(&look, Output::exited(1, ""));
            fresh.script_root_look(
                &look,
                Output::ok(acl("/var/log", "r-x", "group:989:--x\nmask::r-x\n")),
            );
            fresh
        };
        assert!(matches!(world.state(), StepState::Done(_)));
    }

    /// An entry on one of the four would show in its mode, and the next run
    /// would refuse it.
    #[test]
    fn logs_in_a_private_folder_open_nothing() {
        let mut world = World::stock();
        world.flags.logs = Some("/var/backups/tapectl/logs".into());
        world.probes(
            "/var/backups/tapectl/logs",
            &[
                missing("/var/backups/tapectl/logs"),
                missing("/var/backups/tapectl/logs"),
                shared(),
            ],
        );
        world.may_make("/var/backups/tapectl/logs", "tapectl-ops");
        world.now_there("/var/backups/tapectl");
        world
            .host
            .with_stat("/var/backups/tapectl", FileStat::dir(990, 990, 0o700));
        world.writes_config(
            "/var/lib/tapectl",
            "/var/backups/tapectl/logs",
            "/var/lib/tapectl/staging",
        );
        world.run().unwrap();
        assert!(!world.changes().iter().any(|l| l.contains("setfacl")));
        assert!(world.says("is inside the backup folder, so the operators cannot read"));
    }

    #[test]
    fn the_right_to_pass_gives_no_one_else_more() {
        let head = "# owner: 0\n# group: 0\nuser::rwx\n";
        for (rest, line, others) in [
            // No ACL: the mask is made of the group's rights and this one.
            (
                "group::r-x\nother::---\n",
                "-m u:tapectl:x,g:tapectl-ops:x",
                "",
            ),
            (
                "user:7:rwx\ngroup::r-x\nmask::--x\nother::---\n",
                "-n -m u:tapectl:x,g:tapectl-ops:x",
                "",
            ),
            // Closed by a chmod: its entries stay held back but for this.
            (
                "user:7:rwx\nuser:8:rw-\ngroup::rwx\ngroup:2:r-x\nmask::r--\nother::---\n",
                "-m u:tapectl:x,g:tapectl-ops:x,m::rx",
                "uid 7, gid 0, gid 2",
            ),
            // Its own entries are no one else's, and keep what they have.
            (
                "user:990:r-x\ngroup::---\ngroup:989:r--\nmask::---\nother::---\n",
                "-m u:tapectl:rx,g:tapectl-ops:rx,m::x",
                "",
            ),
        ] {
            let acl = Acl::parse(&format!("{head}{rest}"));
            assert_eq!(
                acl.opening("/x", Some(990), Some(989)).join(" "),
                format!("setfacl {line} /x")
            );
            assert_eq!(acl.others_let_in(990, Some(989)).join(", "), others);
        }
    }

    #[test]
    fn who_a_mask_holds_back_is_let_in_only_after_a_typed_yes() {
        let held = acl("/srv/acache", "--x", "user:1001:rwx\nmask::---\n");
        let line = ["setfacl", "-m", "u:tapectl:x,m::x", "/srv/acache"];
        for (mode, input) in [(Mode::Ask, "\n"), (Mode::Yes, "")] {
            let mut world = home2_with(&held, "");
            world.mode = mode;
            world.input = input;
            let left = world.declined();
            for way_out in [
                "`sudo setfacl -m u:tapectl:x,m::x /srv/acache`",
                "`sudo setfacl -n -x u:ID /srv/acache`",
                "`sudo setfacl -n -m g::--- /srv/acache`",
            ] {
                assert!(left.contains(way_out), "{left}");
            }
            assert!(world.says("lets these pass too: uid 1001, gid 0."));
        }
        let mut world = home2_with(&held, "");
        world.root(&line);
        world.input = "y\n\n";
        world.run().unwrap();
        assert_eq!(world.changes()[0], format!("sudo {}", line.join(" ")));
    }

    #[test]
    fn home2s_state_folder_with_an_open_mode_is_refused_with_the_way_out() {
        // The service user's home there was moved with the mode it had.
        let there = "41ed 990 990 /srv/archive_meta/tapectl\n";
        let mut world = home2_with(&acl("/srv/acache", "--x", ""), there);
        let refusal = world.refused();
        assert!(matches!(
            &refusal,
            PlaceRefusal::AnotherOwnerOrMode { role: Role::State, found, .. }
                if found == "uid 990, gid 990, mode 0755"
        ));
        assert!(refusal
            .to_string()
            .contains("`sudo chmod 0700 /srv/archive_meta/tapectl`"));
        // The file's own words name it first.
        assert!(include_str!("../../../../contrib/hosts/home2.toml")
            .contains("sudo chmod 0700 /srv/archive_meta/tapectl"));
    }

    // ── A run that was stopped between a folder's commands ───────────────

    /// A stock host asked for its state in `/data/tapectl`.
    fn state_in_data() -> World {
        let mut world = World::stock();
        world.flags.state = Some("/data/tapectl".into());
        world.may_make("/data/tapectl", "tapectl");
        world.may_make("/data/tapectl/staging", "tapectl");
        world.writes_config("/data/tapectl", "/var/log/tapectl", "/data/tapectl/staging");
        world
    }

    fn is_empty(world: &mut World, dir: &str, empty: bool) {
        world.host.script_root_look(
            &["find", dir, "-maxdepth", "0", "-empty"],
            Output::ok(if empty {
                format!("{dir}\n")
            } else {
                String::new()
            }),
        );
    }

    fn roots(mode: u32) -> DirProbe {
        DirProbe::ReadOnly(DirFacts {
            uid: 0,
            ..facts(0, mode)
        })
    }

    #[test]
    fn a_folder_left_after_its_mkdir_is_finished_and_not_opened() {
        let stopped = |empty| {
            let mut world = state_in_data();
            // Root's still: it stops the service user on the way to staging.
            let closed = DirProbe::NotTraversable {
                ancestor: "/data/tapectl".into(),
            };
            for (dir, probe) in [
                ("/data/tapectl", roots(0o2700)),
                ("/data/tapectl/staging", closed),
            ] {
                world.probes(dir, &[probe.clone(), probe, private()]);
            }
            world.host.script_root_look(
                &[
                    "stat",
                    "-c",
                    "%f %u %g %n",
                    "/",
                    "/data",
                    "/data/tapectl",
                    "/data/tapectl/staging",
                ],
                Output::exited(1, "41ed 0 0 /\n41ed 0 0 /data\n41c0 0 0 /data/tapectl\n"),
            );
            let open = |dir| acl(dir, "r-x", "").replace("other::---", "other::r-x");
            world.host.script_root_look(
                &["getfacl", "-p", "-n", "/", "/data", "/data/tapectl"],
                Output::ok(format!(
                    "{}{}{}",
                    open("/"),
                    open("/data"),
                    acl("/data/tapectl", "---", "")
                )),
            );
            world
                .host
                .script_look(&["id", "-G", "tapectl"], Output::ok("990 989\n"));
            is_empty(&mut world, "/data/tapectl", empty);
            world
        };
        let mut world = stopped(true);
        world.run().unwrap();
        assert_eq!(
            world.changes()[..3],
            [
                "sudo chown tapectl:tapectl /data/tapectl",
                "sudo mkdir -m 0700 /data/tapectl/staging",
                "sudo chown tapectl:tapectl /data/tapectl/staging",
            ]
        );
        assert!(!world.says("setfacl"));
        assert!(world.says("empty, on / (/dev/vda1), as a stopped run of setup leaves one"));
        // With something in it, it is someone's.
        assert!(matches!(
            stopped(false).refused(),
            PlaceRefusal::AnotherOwnerOrMode {
                role: Role::State,
                ..
            }
        ));
    }

    #[test]
    fn a_logs_folder_left_half_made_is_finished() {
        const LOGS: &str = "/data/logs";
        for (probe, lines) in [
            (
                roots(0o700),
                vec![
                    "sudo chown tapectl:tapectl-ops /data/logs",
                    "sudo chmod 2750 /data/logs",
                ],
            ),
            (
                DirProbe::Writable(facts(989, 0o700)),
                vec!["sudo chmod 2750 /data/logs"],
            ),
        ] {
            let mut world = World::stock();
            world.flags.logs = Some(LOGS.into());
            world.probes(LOGS, &[probe.clone(), probe, shared()]);
            world.may_make(LOGS, "tapectl-ops");
            is_empty(&mut world, LOGS, true);
            world.writes_config("/var/lib/tapectl", LOGS, "/var/lib/tapectl/staging");
            world.run().unwrap();
            assert_eq!(world.changes()[..lines.len()], lines);
            assert_eq!(world.changes()[lines.len()..][..2], stock_lines()[..2]);
        }
        // One the host names may be a bare mount point: not looked at twice.
        let mut world = World::finished();
        world.probes("/var/backups/tapectl", &[roots(0o700)]);
        world.probe_once("/var/backups/tapectl");
        assert!(matches!(
            world.refused(),
            PlaceRefusal::AnotherOwnerOrMode {
                role: Role::Backup,
                ..
            }
        ));
    }

    // ── A folder a link leads to ─────────────────────────────────────────

    /// A stock host of two disks asked for its backups in `/backup/tapectl`,
    /// where `/backup` is a link to `to`.
    fn linked_backup(to: &str) -> World {
        let mut world = World::stock();
        world.host = {
            let mut two = World::new("/ /dev/vda1 254:1\n/data /dev/sdb1 8:17\n");
            two.said = world.said.clone();
            two.host.set_transcript(world.said.clone());
            two.probes("/data/tapectl", &[private()]);
            two.probes("/var/log/tapectl", &[shared()]);
            two.is_made("/data/tapectl/staging", "tapectl", false);
            two.is_made("/backup/tapectl", "tapectl", false);
            two.writes_config("/data/tapectl", "/var/log/tapectl", "/data/tapectl/staging");
            let mut link = FileStat::dir(0, 0, 0o755);
            link.symlink = true;
            two.host.with_stat("/backup", link);
            two.host.script_look(
                &["readlink", "-e", "/backup"],
                Output::ok(format!("{to}\n")),
            );
            two.host
        };
        world.flags.state = Some("/data/tapectl".into());
        world.flags.backup_dir = Some("/backup/tapectl".into());
        world
    }

    #[test]
    fn a_folder_behind_a_link_is_judged_by_where_it_is() {
        let mut world = linked_backup("/data/bk");
        world.run().unwrap();
        assert!(world.says("on the same filesystem as the state folder"));
        assert!(world.says(
            "New: the backup folder /backup/tapectl, tapectl:tapectl, mode 0700, on /data \
             (/dev/sdb1)."
        ));
        // Inside the state folder, by the link's way.
        let mut world = linked_backup("/data/tapectl/bk");
        assert!(matches!(
            world.run(),
            Err(StepError::Value(ValueError::BackupInsideState { value, .. }))
                if value == "/backup/tapectl (that is /data/tapectl/bk/tapectl)"
        ));
        assert_eq!(world.changes(), Vec::<String>::new());
    }

    /// The operator sees where the state folder is and not what is in it.
    #[test]
    fn logs_in_a_state_folder_behind_a_link_are_still_inside_it() {
        let mut world = World::new(ONE_DISK);
        let folders = [
            "/srv/t",
            "/srv/t/logs",
            "/srv/t/staging",
            "/var/backups/tapectl",
        ];
        world.state = configured(Some(folders[0]), Some(folders[1]), folders[2]);
        for dir in folders {
            world.probes(dir, &[private()]);
        }
        world.host.with_file(
            "/etc/default/tapectl",
            "TAPECTL_BACKUP_DIR=/var/backups/tapectl\n",
        );
        for unit in UNITS {
            let priority = (unit == "tapectl-drive-poll").then_some(PollPriority {
                nice: Some(-10),
                ionice: Some((2, Some(0))),
            });
            let file = format!("/etc/systemd/system/{unit}.service.d/10-paths.conf");
            world.host.with_file(file, unit_dropin(&folders, priority));
        }
        let mut link = FileStat::dir(0, 0, 0o755);
        link.symlink = true;
        world.host.with_stat("/srv", link);
        world
            .host
            .with_stat("/srv/t", FileStat::dir(990, 990, 0o700));
        world.host.close_dir("/srv/t");
        world
            .host
            .script_look(&["readlink", "-e", "/srv/t"], Output::ok("/data/t\n"));
        for dir in &folders[1..3] {
            world
                .host
                .script_look(&["readlink", "-e", dir], Output::exited(1, ""));
        }
        world.run().unwrap();
        assert!(world.says("already done: the state folder /srv/t, the logs folder /srv/t/logs"));
        assert!(!world.says("setfacl"));
    }

    #[test]
    fn a_link_the_operator_cannot_follow_is_refused_and_no_link_is_fine() {
        for (kind, refused) in [("a1ff", true), ("41c0", false)] {
            let mut world = World::stock();
            world.flags.backup_dir = Some("/shut/b/tapectl".into());
            world.is_made("/shut/b/tapectl", "tapectl", false);
            world.host.close_dir("/shut");
            world.host.script_root_look(
                &["stat", "-c", "%f %u %g %n", "/", "/shut", "/shut/b"],
                Output::ok(format!("41ed 0 0 /\n41c0 0 0 /shut\n{kind} 0 0 /shut/b\n")),
            );
            if refused {
                assert!(matches!(
                    world.refused(),
                    PlaceRefusal::ThroughALink { role: Role::Backup, link, .. }
                        if link == Path::new("/shut/b")
                ));
            } else {
                world.run().unwrap();
            }
        }
        // One the host names already is taken as it is written.
        let mut world = World::finished();
        world.host.close_dir("/var/backups");
        world.run().unwrap();
        assert!(world.says("already done"));
    }

    // ── A folder the host names, or would change ─────────────────────────

    #[test]
    fn a_folder_the_host_names_and_that_is_gone_is_never_made() {
        for (dir, first, role, file) in [
            (
                "/var/lib/tapectl",
                "/var/lib/tapectl",
                Role::State,
                "/etc/tapectl/config.toml",
            ),
            (
                "/var/backups/tapectl",
                "/var/backups",
                Role::Backup,
                "/etc/default/tapectl",
            ),
        ] {
            for mode in [Mode::Ask, Mode::Yes] {
                let mut world = World::finished();
                world.mode = mode;
                world.probes(dir, &[missing(first)]);
                world.probe_once(dir);
                let refusal = world.refused();
                assert!(
                    matches!(
                        &refusal,
                        PlaceRefusal::NamedFolderGone { role: r, missing, file: f, .. }
                            if *r == role && missing == Path::new(first) && f == Path::new(file)
                    ),
                    "{refusal:?}"
                );
                assert!(refusal.to_string().contains("is its filesystem mounted?"));
            }
        }
    }

    /// A finished host that is asked for its backups in `/mnt/usb/tapectl`,
    /// a disk of its own.
    fn other_backup() -> World {
        let mut world = World::finished();
        world.probe_once("/var/backups/tapectl");
        let mut moved = World::new("/ /dev/vda1 254:1\n/mnt/usb /dev/sdb1 8:17\n");
        std::mem::swap(&mut moved.state, &mut world.state);
        let defaults = "/etc/default/tapectl";
        moved.host.with_file(defaults, world.text(defaults));
        moved.probes("/var/lib/tapectl", &[private()]);
        moved.probes("/var/log/tapectl", &[shared()]);
        moved.probes("/var/lib/tapectl/staging", &[private()]);
        moved.is_made("/mnt/usb/tapectl", "tapectl", false);
        for (disk, lines) in [
            ("/dev/vda1", "vda1 part\nvda disk\n"),
            ("/dev/sdb1", "sdb1 part\nsdb disk\n"),
        ] {
            moved.host.script_look(
                &["lsblk", "-s", "-n", "-r", "-o", "NAME,TYPE", disk],
                Output::ok(lines),
            );
        }
        moved
    }

    #[test]
    fn a_changed_backup_folder_is_named_and_asked_about() {
        // The command line, without --yes: Enter is yes.
        let mut world = other_backup();
        world.flags.backup_dir = Some("/mnt/usb/tapectl".into());
        world.run().unwrap();
        assert_eq!(
            world.changes()[..2],
            [
                "sudo mkdir -m 0700 /mnt/usb/tapectl",
                "sudo chown tapectl:tapectl /mnt/usb/tapectl"
            ]
        );
        assert!(world.says("backup folder is /var/backups/tapectl, and this run was given"));
        assert!(world.says("nothing deletes the oldest of them any more"));
        assert!(world.says("TAPECTL_BACKUP_DIR=/mnt/usb/tapectl (it was /var/backups/tapectl)"));
        assert!(world
            .text("/etc/default/tapectl")
            .starts_with("# mine\nTAPECTL_BACKUP_DIR=/mnt/usb/tapectl\n"));
        // Another disk: no warning.
        assert!(!world.says("on the same"));

        // Under --yes from the command line: taken, and said.
        let mut world = other_backup();
        world.flags.backup_dir = Some("/mnt/usb/tapectl".into());
        world.mode = Mode::Yes;
        world.run().unwrap();
        assert!(world.says("backup folder is /var/backups/tapectl"));

        // A no.
        let mut world = other_backup();
        world.flags.backup_dir = Some("/mnt/usb/tapectl".into());
        world.input = "n\n";
        assert!(world.declined().contains("still /var/backups/tapectl"));
    }

    #[test]
    fn a_change_only_the_answers_file_asks_for_is_not_taken_under_yes() {
        let file = "backup-dir = \"/mnt/usb/tapectl\"\n";
        let mut world = other_backup();
        world.file = Some(file.into());
        world.mode = Mode::Yes;
        assert_eq!(
            world.refused(),
            PlaceRefusal::ChangedByFile {
                role: Role::Backup,
                had: "/var/backups/tapectl".into(),
                asked: "/mnt/usb/tapectl".into(),
            }
        );
        // Asked, Enter is no.
        let mut world = other_backup();
        world.file = Some(file.into());
        world.declined();
        // The same value as the host's is no change, --yes or not.
        let mut world = World::finished();
        world.file = Some("backup-dir = \"/var/backups/tapectl\"\n".into());
        world.mode = Mode::Yes;
        world.run().unwrap();
        assert!(!world.says("Change the"));
    }

    #[test]
    fn two_filesystems_on_one_disk_are_warned_about() {
        let mut world = World::new("/ /dev/vda1 254:1\n/data /dev/vda2[/sub] 254:2\n");
        world.flags.backup_dir = Some("/data/tapectl".into());
        world.mode = Mode::Yes;
        world.probes("/var/lib/tapectl", &[private()]);
        world.probes("/var/log/tapectl", &[shared()]);
        world.is_made("/var/lib/tapectl/staging", "tapectl", false);
        world.is_made("/data/tapectl", "tapectl", false);
        world.writes_config(
            "/var/lib/tapectl",
            "/var/log/tapectl",
            "/var/lib/tapectl/staging",
        );
        for part in ["vda1", "vda2"] {
            let device = format!("/dev/{part}");
            world.host.script_look(
                &["lsblk", "-s", "-n", "-r", "-o", "NAME,TYPE", &device],
                Output::ok(format!("{part} part\nvda disk\n")),
            );
        }
        world.run().unwrap();
        assert!(world.says("on the same disk (vda) as the state folder"));
    }

    #[test]
    fn an_archive_is_never_moved() {
        for (what, change) in [
            (
                "a catalog",
                (|w: &mut World| w.state.catalog = CatalogState::Current { schema: 3 })
                    as fn(&mut World),
            ),
            ("a folder that is not there", |w| {
                w.state.state_dir_exists = false
            }),
            ("keys", |w| {
                w.host
                    .with_stat("/var/lib/tapectl/keys", FileStat::dir(990, 990, 0o700))
            }),
        ] {
            let mut world = World::finished();
            world.flags.state = Some("/data/tapectl".into());
            world.mode = Mode::Yes;
            change(&mut world);
            let refusal = world.refused();
            assert!(
                matches!(
                    &refusal,
                    PlaceRefusal::ArchiveWouldMove { had, .. } if had == Path::new("/var/lib/tapectl")
                ),
                "{what}"
            );
            // Its staging folder is inside, and moves with it.
            let said = refusal.to_string();
            assert!(said.contains("`sudo mv -T /var/lib/tapectl /data/tapectl`"));
            assert!(said.contains("`state` under `[paths]`, `directory` under `[staging]`;"));
            // Step 1 looks for the package's folder wherever the archive is
            // (`the_packages_state_folder_is_needed_wherever_the_archive_is`).
            let again = "`sudo install -d -m 0700 -o tapectl -g tapectl /var/lib/tapectl`";
            assert!(said.find(again) > said.find("mv -T"), "{said}");
        }
        // Another folder than the package's is only moved.
        let mut world = World::stock();
        world.state = configured(
            Some("/srv/t"),
            Some("/var/log/tapectl"),
            "/var/lib/tapectl/staging",
        );
        world.state.catalog = CatalogState::Current { schema: 3 };
        world.flags.state = Some("/data/tapectl".into());
        let said = world.refused().to_string();
        assert!(said.contains("`sudo mv -T /srv/t /data/tapectl`"));
        assert!(!said.contains("install -d"), "{said}");
        // Control: with no archive there it is a change like another.
        let mut world = World::finished();
        world.flags.state = Some("/data/tapectl".into());
        world.is_made("/data/tapectl", "tapectl", false);
        world.writes_config(
            "/data/tapectl",
            "/var/log/tapectl",
            "/var/lib/tapectl/staging",
        );
        world.run().unwrap();
        assert!(world.says("This host's state folder is /var/lib/tapectl"));
    }

    #[test]
    fn a_config_with_no_paths_names_the_archive_beside_it() {
        // An archive beside it: not moved, and its folder is not closed to
        // the operators, whatever was asked for.
        for (asked, new) in [
            (None, "/var/lib/tapectl"),
            (Some("/etc/tapectl"), "/var/lib/tapectl"),
            (Some("/data/tapectl"), "/data/tapectl"),
        ] {
            let mut world = World::stock();
            world.state = configured(None, None, "/etc/tapectl/staging");
            world.state.catalog = CatalogState::Current { schema: 3 };
            world.flags.state = asked.map(String::from);
            assert_eq!(
                world.refused(),
                PlaceRefusal::ArchiveBesideTheConfig {
                    dir: "/etc/tapectl".into(),
                    new: new.into()
                }
            );
        }
        // Nor is it made one.
        let mut world = World::stock();
        world.flags.state = Some("/etc/tapectl".into());
        assert_eq!(
            world.refused(),
            PlaceRefusal::TheConfigFolder {
                role: Role::State,
                dir: "/etc/tapectl".into()
            }
        );
        // None: a config a person put there gets its folders.
        let mut world = World::stock();
        world.state = configured(None, None, "/etc/tapectl/staging");
        world.run().unwrap();
        assert_eq!(world.changes(), stock_lines());
        assert!(world.says("its other lines stay"));
        assert!(!world.says("Change the"));
    }

    #[test]
    fn an_archive_in_the_state_folder_is_named_before_it_is_taken() {
        let with = |name: &str| {
            let mut world = World::stock();
            world.host.with_stat(
                format!("/var/lib/tapectl/{name}"),
                FileStat::file(990, 990, 0o600),
            );
            world
        };
        assert!(matches!(
            with("config.toml").refused(),
            PlaceRefusal::HoldsAHome { .. }
        ));
        let mut world = with("tapectl.db");
        world.mode = Mode::Yes;
        assert_eq!(
            world.refused(),
            PlaceRefusal::HoldsAnArchive {
                dir: "/var/lib/tapectl".into()
            }
        );
        // The command line's own word is one.
        let mut world = with("tapectl.db");
        world.mode = Mode::Yes;
        world.flags.state = Some("/var/lib/tapectl".into());
        world.run().unwrap();
        // Asked, Enter is no.
        assert!(with("keys").declined().contains("not taken over"));
        // Closed to the operator: root looks.
        let mut world = with("tapectl.db");
        world.host.close_dir("/var/lib/tapectl");
        world.host.script_root_look(
            &[
                "stat",
                "-c",
                "%n",
                "/",
                "/var/lib/tapectl/config.toml",
                "/var/lib/tapectl/tapectl.db",
                "/var/lib/tapectl/keys",
            ],
            Output::exited(1, "/\n/var/lib/tapectl/tapectl.db\n"),
        );
        world.declined();
    }

    // ── A folder that will not do ────────────────────────────────────────

    #[test]
    fn a_folder_of_another_owner_or_mode_is_named_and_never_changed() {
        for (facts, found) in [
            (
                DirFacts {
                    uid: 0,
                    ..facts(0, 0o755)
                },
                "uid 0, gid 0, mode 0755",
            ),
            (facts(990, 0o755), "uid 990, gid 990, mode 0755"),
        ] {
            let mut world = World::stock();
            world.now_there("/var/lib/tapectl/staging");
            let probe = DirProbe::ReadOnly(facts);
            world.probes("/var/lib/tapectl/staging", &[probe]);
            world.probe_once("/var/lib/tapectl/staging");
            let refusal = world.refused();
            assert!(
                matches!(&refusal, PlaceRefusal::AnotherOwnerOrMode { role: Role::Staging, found: f, .. }
                    if f == found),
                "{refusal:?}"
            );
            assert!(refusal
                .to_string()
                .contains("has to be tapectl:tapectl, mode 0700"));
        }
        // The logs folder's group is judged too.
        let mut world = World::stock();
        world.probes(
            "/var/log/tapectl",
            &[DirProbe::Writable(facts(990, 0o2750))],
        );
        world.probe_once("/var/log/tapectl");
        assert!(matches!(
            world.refused(),
            PlaceRefusal::AnotherOwnerOrMode {
                role: Role::Logs,
                group: "tapectl-ops",
                ..
            }
        ));
    }

    #[test]
    fn a_read_only_disk_a_file_and_one_folder_for_two_are_refused() {
        let mut world = World::stock();
        world.probes("/var/lib/tapectl", &[DirProbe::ReadOnly(facts(990, 0o700))]);
        world.probe_once("/var/lib/tapectl");
        assert!(matches!(
            world.refused(),
            PlaceRefusal::ReadOnly {
                role: Role::State,
                ..
            }
        ));

        let mut world = World::stock();
        world.flags.staging = Some("/data/file/staging".into());
        world.probes(
            "/data/file/staging",
            &[DirProbe::NotAFolder {
                what: "/data/file".into(),
            }],
        );
        assert!(matches!(
            world.refused(),
            PlaceRefusal::NotAFolder { what, .. } if what == Path::new("/data/file")
        ));

        let mut world = World::stock();
        world.flags.staging = Some("/data/one".into());
        world.flags.backup_dir = Some("/data/one/".into());
        assert_eq!(
            world.refused(),
            PlaceRefusal::SamePlace {
                first: Role::Staging,
                second: Role::Backup,
                dir: "/data/one".into()
            }
        );
    }

    #[test]
    fn a_typed_folder_is_checked_and_asked_for_again() {
        let mut world = World::stock();
        world.input = "tapes\n/data/t\n\n\n/data/t/backup\n\n\n\n\n";
        world.is_made("/data/t", "tapectl", false);
        world.may_make("/data/t/staging", "tapectl");
        world.probes("/data/t/staging", &[missing("/data/t"), private()]);
        world.writes_config("/data/t", "/var/log/tapectl", "/data/t/staging");
        // The state's look is of the defaults: `/data/t` is probed by the
        // run alone.
        world.probe_once("/data/t");
        world.run().unwrap();
        assert!(world.says("tapes"));
        // Staging follows the state folder that was typed.
        assert!(world.says("The staging folder: /data/t/staging"));
        assert_eq!(world.changes()[0], "sudo mkdir -m 0700 /data/t");
    }

    #[test]
    fn another_operators_group_is_asked_about_and_never_changed_under_yes() {
        let other = || {
            let mut world = World::finished();
            if let ConfigState::Loaded(facts) = &mut world.state.config {
                facts.ops_group = Some("archivists".into());
            }
            world
        };
        let mut world = other();
        world.mode = Mode::Yes;
        assert!(matches!(
            world.refused(),
            PlaceRefusal::OtherOpsGroup { had, .. } if had == "archivists"
        ));
        assert!(other().declined().contains("archivists"));
        let mut world = other();
        world.input = "y\ny\n";
        world.run().unwrap();
        assert_eq!(world.changes(), [CONFIG_LINE]);
    }

    #[test]
    fn logs_inside_the_state_folder_are_private_and_it_says_so() {
        let mut world = World::stock();
        world.flags.logs = Some("/var/lib/tapectl/logs".into());
        world.is_made("/var/lib/tapectl/logs", "tapectl", false);
        world.writes_config(
            "/var/lib/tapectl",
            "/var/lib/tapectl/logs",
            "/var/lib/tapectl/staging",
        );
        world.run().unwrap();
        assert!(world
            .changes()
            .contains(&"sudo chown tapectl:tapectl /var/lib/tapectl/logs".to_string()));
        assert!(!world.changes().iter().any(|l| l.contains("chmod")));
        assert!(world.says("the operators cannot read the logs"));
    }
}
