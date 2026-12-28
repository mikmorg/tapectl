//! The actions of the hidden command `setup-service`, as library functions
//! (`docs/design/v2.6-install-plan.md` 5.1, 6.1 and 15): `state`,
//! `probe-dir`, `probe-device`, `probe-tar`, `probe-kit`,
//! `write-config`, `add-drive`, `drive-room`, `escrow-mark set|clear`,
//! `upgrade-record`, `keep-schema-copy`, `rehearse`, `log` and `sessions`. Its
//! command line, with the one list of what each action calls, is
//! `src/cli/setup.rs`.
//!
//! **Side: the service user's.** The operator's process never calls these
//! (`sessions` is asked by the package's `preinst`): it asks for them through [`super::host::Host::service`], since "can the
//! service user reach this folder" has only one account that can answer it,
//! and reads the answer back ([`DirProbe`], [`DeviceProbe`] and [`TarProbe`]
//! are JSON, as [`super::state::ArchiveState`] is).
//!
//! Each needs no archive to exist, and none opens a catalog in a way that
//! migrates or sweeps it. The command refuses unless it runs as the owner of
//! the config's folder ([`require_config_owner`]), and works on this host's
//! system archive alone ([`archive`]).

use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::unistd::{access, AccessFlags};
use serde::{Deserialize, Serialize};

use super::places::{SystemPlaces, OPS_GROUP, SERVICE_USER};
use super::state::{
    collect, escrow_mark_file, open_leaving_no_trace, read_heir_kit, schema_copy_file,
    upgrade_record_file, HeirKitFacts, NotTheDocument, Surroundings,
};
use crate::config::{LayoutRefusal, TapectlPaths};
use crate::error::TapectlError;
use crate::startup::{resolve_from, resolve_from_host, HomeSource, Startup, SystemConfigFile};
use crate::tar::AclSupport;

/// Why an action was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The config's folder is not there: the package is not installed.
    #[error("{} is not there: `setup-service` is for a host the tapectl package is installed on", dir.display())]
    NoConfigFolder { dir: PathBuf },

    /// Another account than the config folder's owner ran it.
    #[error(
        "`setup-service` is the own command of `tapectl setup --system`, and runs only as \
         the owner of {} (uid {owner}); this is uid {euid}",
        dir.display()
    )]
    NotTheOwner { dir: PathBuf, owner: u32, euid: u32 },

    /// A path to probe that does not start with `/`.
    #[error("{} is not an absolute path", path.display())]
    NotAbsolute { path: PathBuf },

    /// The state folder the mark belongs in is not there. It is never made
    /// here: a missing one may be an unmounted filesystem.
    #[error("the state folder {} is not there: is its filesystem mounted?", dir.display())]
    NoStateFolder { dir: PathBuf },

    /// A file could not be written or removed, or what is there could not be
    /// told.
    #[error("{}: {why}", path.display())]
    Io { path: PathBuf, why: String },

    /// An edit of `config.toml` was refused, by the rules of `tapectl config
    /// set` and `tapectl drive add`. The file is as it was.
    #[error(transparent)]
    Config(TapectlError),

    /// The config has no drive of that name.
    #[error("{} has no drive named {drive}", file.display())]
    NoSuchDrive { file: PathBuf, drive: String },

    /// The drive has another `post_warning_bytes` already (ADR-0012 item
    /// 200): it is never replaced here.
    #[error("drive {drive} has post_warning_bytes = {has} already, and {asked} was given: the file is as it was")]
    DriveRoomSet {
        drive: String,
        has: String,
        asked: String,
    },

    /// Root ran it. Nothing runs tapectl as root against an archive.
    #[error("`setup-service` is never run as root: run it as the service user, {SERVICE_USER}")]
    AsRoot,

    /// It was pointed at another archive than this host's.
    #[error(
        "`setup-service` works on this host's one system archive, whose config is {}, and {named} \
         names another: leave it out",
        config.display()
    )]
    AnotherArchive {
        /// What named it: `--home`, or `--config` and its file.
        named: String,
        config: PathBuf,
    },

    /// There is no config, so where this host's archive is is not known.
    #[error(
        "{} is not there, so where this host's archive is is not known: `tapectl setup --system` \
         makes it",
        config.display()
    )]
    NoConfig { config: PathBuf },

    /// The config does not say where the archive is, or names a state folder
    /// that is not there.
    #[error("{}", one_line(.0))]
    Layout(LayoutRefusal),

    /// The state folder holds an archive's keys and no catalog.
    #[error(
        "{} holds an archive's keys and no catalog, so its write sessions cannot be told: put the \
         catalog back from a backup (`tapectl-op db import BACKUP`)",
        dir.display()
    )]
    NoCatalog { dir: PathBuf },

    /// The state folder is empty and is another account's: it may be the
    /// mount point of a filesystem that is not mounted.
    #[error(
        "the state folder {} holds no archive and belongs to uid {owner}, not to {SERVICE_USER}: \
         is its filesystem mounted?",
        dir.display()
    )]
    StateFolderNotOwned { dir: PathBuf, owner: u32 },

    /// What a stopped command wrote last is in a file that only an ordinary
    /// open reads, so the catalog alone may be out of date.
    #[error(
        "{} holds changes a stopped command left, so the catalog cannot be read without changing \
         it: run `tapectl-op status` once, then this again",
        wal.display()
    )]
    UnreadChanges { wal: PathBuf },

    /// It is no catalog this program reads.
    #[error("{} {why}", file.display())]
    NotThisPrograms { file: PathBuf, why: String },

    /// Reading the catalog failed (a busy one keeps its own exit code).
    #[error("the catalog {} could not be read", file.display())]
    Catalog {
        file: PathBuf,
        #[source]
        source: TapectlError,
    },
}

/// `text` on one line: `sessions` says why it could not tell on one.
fn one_line(text: &impl std::fmt::Display) -> String {
    text.to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn io_error(path: &Path, why: impl std::fmt::Display) -> ServiceError {
    ServiceError::Io {
        path: path.to_path_buf(),
        why: why.to_string(),
    }
}

/// Refuse to go on unless `euid` owns the config's folder of `places`
/// ([`ServiceError::NoConfigFolder`], [`ServiceError::NotTheOwner`]). The
/// command asks this before any action.
pub fn require_config_owner(places: &SystemPlaces, euid: u32) -> Result<(), ServiceError> {
    let dir = places.config_dir();
    let Ok(meta) = std::fs::metadata(&dir) else {
        return Err(ServiceError::NoConfigFolder { dir });
    };
    if meta.uid() != euid {
        return Err(ServiceError::NotTheOwner {
            dir,
            owner: meta.uid(),
            euid,
        });
    }
    Ok(())
}

/// This host's system archive, as the service user `euid` finds it: the one
/// `places`' config names, whatever `TAPECTL_HOME`, `~/.tapectl` or an older
/// install's pointer say. Resolved as the system config's rung is
/// ([`crate::startup`]), so a config that cannot be read, or a state folder
/// that is not there, is in [`Startup::layout_fault`]. With no config yet, the
/// source is [`HomeSource::ConfigFlag`] and nothing else is known.
///
/// `home_flag` and `config_flag` are the command line's: the config's own
/// file may be named (each call of [`super::host::Host::service`] does), and
/// nothing else ([`ServiceError::AnotherArchive`]).
pub fn archive(
    places: &SystemPlaces,
    euid: u32,
    home_flag: Option<&str>,
    config_flag: Option<&str>,
) -> Result<Startup, ServiceError> {
    let config = places.config_file();
    let another = |named: String| ServiceError::AnotherArchive {
        named,
        config: config.clone(),
    };
    if home_flag.is_some() {
        return Err(another("--home".to_string()));
    }
    if let Some(given) = config_flag.filter(|given| Path::new(given) != config) {
        return Err(another(format!("--config {given}")));
    }
    if euid == 0 {
        return Err(ServiceError::AsRoot);
    }
    let gone =
        matches!(config.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let resolved = if gone {
        resolve_from(None, Some(&config.to_string_lossy()), None, None, None)
    } else {
        let system = SystemConfigFile {
            path: config.clone(),
            euid,
        };
        resolve_from_host(None, None, None, None, None, Some(&system))
    };
    resolved.map_err(|e| io_error(&config, e))
}

/// What `state` is told of this process: its program, its `PATH`, the host's
/// name and the fixed places.
pub fn surroundings(places: &SystemPlaces) -> Surroundings {
    Surroundings {
        program: std::env::current_exe().unwrap_or_else(|_| places.program()),
        version: crate::build_info::PKG_VERSION.to_string(),
        host: host_name(),
        path_var: std::env::var_os("PATH").unwrap_or_default(),
        heir_kit_dir: places.heir_kit_dir(),
        upgrade_pending: places.upgrade_pending(),
        old_pointer: places.old_pointer(),
    }
}

/// This host's name as the kernel has it: what a rehearsal's record names.
/// Empty when it cannot be read, which is no record's host.
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_string())
        .unwrap_or_default()
}

/// Refuse unless the config says where the archive is and its state folder
/// is there: for an action that a guess would send to the wrong folder.
fn require_known(archive: &Startup) -> Result<(), ServiceError> {
    if !matches!(archive.source, HomeSource::SystemConfig(_)) {
        return Err(ServiceError::NoConfig {
            config: archive.paths.config_file.clone(),
        });
    }
    match &archive.layout_fault {
        Some(fault) => Err(ServiceError::Layout(fault.clone())),
        None => Ok(()),
    }
}

/// `escrow-mark set|clear` on the archive [`archive`] found, once where it is
/// is known.
pub fn escrow_mark(archive: &Startup, set: bool) -> Result<(), ServiceError> {
    require_known(archive)?;
    if set {
        escrow_mark_set(&archive.paths)
    } else {
        escrow_mark_clear(&archive.paths).map(|_| ())
    }
}

/// `state`: the document of [`collect`] as JSON.
pub fn state(paths: &TapectlPaths, around: &Surroundings) -> String {
    collect(paths, around).to_json()
}

// ── probe-dir ────────────────────────────────────────────────────────────

/// A folder's owner and mode, and whether this account may list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirFacts {
    /// Its owner's uid.
    pub uid: u32,
    /// Its group's gid.
    pub gid: u32,
    /// Its permission bits, the setgid bit included (`mode & 0o7777`).
    pub mode: u32,
    /// Whether this account may list it and enter it.
    pub readable: bool,
}

/// What `probe-dir` found, asked as the account that runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum DirProbe {
    /// It is not there.
    Missing {
        /// The first part of the path that is not there: the folder itself
        /// when only it is missing, an ancestor when that is missing too
        /// ("is its filesystem mounted?").
        first_missing: PathBuf,
    },
    /// The path, or an ancestor in it, is there and is not a folder.
    NotAFolder {
        /// The part that is not one.
        what: PathBuf,
    },
    /// This account cannot get to it. Whether it exists is not known.
    NotTraversable {
        /// The first ancestor this account cannot enter.
        ancestor: PathBuf,
    },
    /// It is there and this account cannot write in it.
    ReadOnly(DirFacts),
    /// This account can make files in it.
    Writable(DirFacts),
}

impl DirProbe {
    /// The folder's owner and mode, when it is there.
    pub fn facts(&self) -> Option<&DirFacts> {
        match self {
            DirProbe::ReadOnly(facts) | DirProbe::Writable(facts) => Some(facts),
            _ => None,
        }
    }

    /// The answer as the command prints it.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data is JSON")
    }
}

/// `probe-dir DIR`: whether this account can reach and write `dir`, by
/// `access(2)` on each ancestor from `/` down and then on the folder.
/// Nothing is made or written.
pub fn probe_dir(dir: &Path) -> Result<DirProbe, ServiceError> {
    if !dir.is_absolute() {
        return Err(ServiceError::NotAbsolute {
            path: dir.to_path_buf(),
        });
    }
    let mut parts: Vec<&Path> = dir.ancestors().collect();
    parts.reverse();
    for part in parts {
        let meta = match std::fs::metadata(part) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DirProbe::Missing {
                    first_missing: part.to_path_buf(),
                })
            }
            // Every ancestor passed, so it is a link into a folder this
            // account cannot enter: the link is where the way ends.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Ok(DirProbe::NotTraversable {
                    ancestor: part.to_path_buf(),
                })
            }
            Err(e) => return Err(io_error(part, e)),
        };
        if !meta.is_dir() {
            return Ok(DirProbe::NotAFolder {
                what: part.to_path_buf(),
            });
        }
        if part != dir && access(part, AccessFlags::X_OK).is_err() {
            return Ok(DirProbe::NotTraversable {
                ancestor: part.to_path_buf(),
            });
        }
    }
    let meta = std::fs::metadata(dir).map_err(|e| io_error(dir, e))?;
    let may = |flags| access(dir, flags).is_ok();
    let facts = DirFacts {
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode() & 0o7777,
        readable: may(AccessFlags::R_OK | AccessFlags::X_OK),
    };
    Ok(if may(AccessFlags::W_OK | AccessFlags::X_OK) {
        DirProbe::Writable(facts)
    } else {
        DirProbe::ReadOnly(facts)
    })
}

// ── probe-device ─────────────────────────────────────────────────────────

/// What `probe-device` found, asked as the account that runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum DeviceProbe {
    /// No node is there (links followed), or it cannot be reached.
    Missing,
    /// What is there is not a character device, so it is no tape drive.
    NotADevice,
    /// This account may not both read and write it: it is not in the node's
    /// group.
    NoAccess {
        /// The node's owner's uid.
        uid: u32,
        /// Its group's gid: the group to join.
        gid: u32,
        /// Its permission bits.
        mode: u32,
    },
    /// This account may open it for reading and writing.
    Usable,
}

impl DeviceProbe {
    /// The answer as the command prints it.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data is JSON")
    }
}

/// `probe-device PATH`: whether this account may open the node for reading
/// and writing, by `access(2)`. **The node is never opened**: an open would
/// touch the tape.
pub fn probe_device(node: &Path) -> DeviceProbe {
    let Ok(meta) = std::fs::metadata(node) else {
        return DeviceProbe::Missing;
    };
    if !meta.file_type().is_char_device() {
        return DeviceProbe::NotADevice;
    }
    if access(node, AccessFlags::R_OK | AccessFlags::W_OK).is_ok() {
        return DeviceProbe::Usable;
    }
    DeviceProbe::NoAccess {
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode() & 0o7777,
    }
}

// ── config.toml ──────────────────────────────────────────────────────────

/// The text of the file `path`; `None` when it is not there.
fn text_of(path: &Path) -> Result<Option<String>, ServiceError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path, e)),
    }
}

/// `text` as a TOML string, for an edit of `config.toml`.
fn quoted(text: &str) -> String {
    toml_edit::Value::from(text).to_string().trim().to_string()
}

/// `write-config --state DIR --logs DIR --staging DIR`: make `config.toml`
/// name this host's folders and the operators' group. `false` when it did
/// already.
///
/// A config that is there keeps every other line and comment, and is replaced
/// once and whole ([`crate::config_edit`]). Where there is none it is written
/// as `init` writes one, 0640 and of the operators' group, never over one that
/// appeared meanwhile; `init` then keeps it. No archive is needed: this comes
/// before `init`, whose folders it names, so `config set` cannot do it.
pub fn write_config(
    places: &SystemPlaces,
    state: &Path,
    logs: &Path,
    staging: &Path,
) -> Result<bool, ServiceError> {
    use crate::config_edit::{plan, replace_file, Edit};

    for path in [state, logs, staging] {
        if !path.is_absolute() {
            return Err(ServiceError::NotAbsolute {
                path: path.to_path_buf(),
            });
        }
    }
    let file = places.config_file();
    let Some(original) = text_of(&file)? else {
        return write_first_config(&file, state, logs, staging).map(|()| true);
    };
    let mut text = original.clone();
    for (key, value) in [
        ("paths.state", state.to_string_lossy().as_ref()),
        ("paths.logs", logs.to_string_lossy().as_ref()),
        ("staging.directory", staging.to_string_lossy().as_ref()),
        ("ops.group", OPS_GROUP),
    ] {
        let edit = Edit::Set {
            key: key.to_string(),
            value: quoted(value),
        };
        text = plan(&text, &file, &edit)
            .map_err(ServiceError::Config)?
            .new_text;
    }
    if text == original {
        return Ok(false);
    }
    replace_file(&file, &original, &text).map_err(ServiceError::Config)?;
    Ok(true)
}

fn write_first_config(
    file: &Path,
    state: &Path,
    logs: &Path,
    staging: &Path,
) -> Result<(), ServiceError> {
    use crate::config::{Config, OpsConfig, PathsConfig};

    let mut config = Config {
        paths: Some(PathsConfig {
            state: Some(state.to_path_buf()),
            logs: Some(logs.to_path_buf()),
        }),
        ops: Some(OpsConfig {
            group: OPS_GROUP.to_string(),
        }),
        ..Config::default()
    };
    config.staging.directory = staging.to_string_lossy().into_owned();
    let mut text = toml::to_string_pretty(&config).map_err(|e| io_error(file, e))?;
    // As `init` does: the tables a person fills in, commented out.
    text.push_str(crate::config::LTO_BACKEND_EXAMPLE);
    text.push_str(crate::config::HOST_CHECK_EXAMPLE);

    let dir = file.parent().unwrap_or(Path::new("/"));
    let mut tmp = tempfile::Builder::new()
        .prefix(".config-")
        .suffix(".tmp")
        .tempfile_in(dir)
        .map_err(|e| io_error(dir, e))?;
    tmp.write_all(text.as_bytes())
        .and_then(|()| {
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o640))
        })
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|e| io_error(file, e))?;
    // Its group is the folder's, which is setgid: the operators'.
    tmp.persist_noclobber(file)
        .map_err(|e| io_error(file, e.error))?;
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// A drive to put in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewDrive<'a> {
    /// Its name.
    pub name: &'a str,
    /// Its by-id node.
    pub device: &'a str,
    /// The generation it writes.
    pub generation: &'a str,
    /// Its `post_warning_bytes`, when it was measured.
    pub room: Option<&'a str>,
}

/// `add-drive --name NAME --device-tape NODE --generation GEN
/// [--post-warning-bytes SIZE]`: `drive add`, on a host whose archive `init`
/// has not made yet, which the public command needs. The same table, by the
/// same editor and the same refusals; a name or a node that is configured
/// already is refused.
pub fn add_drive(places: &SystemPlaces, drive: &NewDrive) -> Result<(), ServiceError> {
    use crate::config::{device_matches, validate_drive_generation, Config};

    let refuse = |why: String| ServiceError::Config(TapectlError::Other(why));
    crate::naming::validate_backend_name(drive.name).map_err(ServiceError::Config)?;
    validate_drive_generation(drive.generation).map_err(refuse)?;
    let generation = crate::media::Generation::parse(drive.generation)
        .map_or(drive.generation, |generation| generation.as_str());
    let file = places.config_file();
    let original = text_of(&file)?.ok_or_else(|| io_error(&file, "it is not there"))?;
    let config = Config::load(&file).map_err(ServiceError::Config)?;
    if let Some(had) = config
        .backends
        .lto
        .iter()
        .find(|had| had.name == drive.name || device_matches(&had.device_tape, drive.device))
    {
        return Err(refuse(format!(
            "{} has the drive {} at {} already",
            file.display(),
            had.name,
            had.device_tape
        )));
    }
    let mut fields =
        crate::cli::backend::backend_fields(drive.name, drive.device, None, generation, None, None);
    if let Some(room) = drive.room {
        fields.push(format!("post_warning_bytes={}", quoted(room)));
    }
    let planned =
        crate::cli::backend::plan_add(&original, &file, fields).map_err(ServiceError::Config)?;
    crate::config_edit::replace_file(&file, &original, &planned.new_text)
        .map_err(ServiceError::Config)
}

/// `drive-room NAME SIZE`: give the drive NAME its `post_warning_bytes` when
/// it has none (ADR-0012 item 200). `false` when it has that amount already;
/// another amount is refused ([`ServiceError::DriveRoomSet`]).
pub fn set_drive_room(places: &SystemPlaces, name: &str, room: &str) -> Result<bool, ServiceError> {
    use crate::config_edit::{plan, replace_file, Edit};
    use crate::media::parse_capacity_to_bytes;

    let file = places.config_file();
    let original = text_of(&file)?.ok_or_else(|| io_error(&file, "it is not there"))?;
    let config = crate::config::Config::load(&file).map_err(ServiceError::Config)?;
    let at = config.backends.lto.iter().position(|had| had.name == name);
    let Some(at) = at else {
        return Err(ServiceError::NoSuchDrive {
            file,
            drive: name.to_string(),
        });
    };
    if let Some(has) = config.backends.lto[at].post_warning_bytes.as_deref() {
        let asked = parse_capacity_to_bytes(room).map_err(ServiceError::Config)?;
        if parse_capacity_to_bytes(has).is_ok_and(|has| has == asked) {
            return Ok(false);
        }
        return Err(ServiceError::DriveRoomSet {
            drive: name.to_string(),
            has: has.to_string(),
            asked: room.to_string(),
        });
    }
    let edit = Edit::Set {
        // By its place: a drive may be named `2024`, which would be one.
        key: format!("backends.lto[{at}].post_warning_bytes"),
        value: quoted(room),
    };
    let planned = plan(&original, &file, &edit).map_err(ServiceError::Config)?;
    replace_file(&file, &original, &planned.new_text).map_err(ServiceError::Config)?;
    Ok(true)
}

// ── probe-tar ────────────────────────────────────────────────────────────

/// What `probe-tar` found, asked as the account that runs it: the account
/// that stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum TarProbe {
    /// It is not there: no such file, or no such name on this account's
    /// `PATH`.
    Missing,
    /// It is there and could not be run.
    CannotRun {
        /// Why.
        why: String,
    },
    /// It ran.
    Found(TarFacts),
}

/// A tar that ran, held to the writer's floor (ADR-0012 item 274).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TarFacts {
    /// The file that was run.
    pub path: PathBuf,
    /// The first line of its `--version`.
    pub first_line: String,
    /// The version that line gives, when it gives one.
    pub version: Option<String>,
    /// Whether it is GNU tar at or above the floor.
    pub meets_floor: bool,
    /// Whether it stores an ACL by number, found by archiving a file with one
    /// and reading the member back.
    pub acl: AclFacts,
    /// Why `stage create` would refuse it, in the words it uses; `None` when
    /// it would not. An ACL that could not be proven ([`AclFacts::Unknown`])
    /// is no refusal there, so it is to be asked of [`TarFacts::acl`].
    pub refusal: Option<String>,
}

/// The ACL proof's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum AclFacts {
    /// It stores one.
    Yes,
    /// It does not (a tar built without ACL support prints the same version).
    No {
        /// What was seen.
        why: String,
    },
    /// It could not be told: the filesystem of the temporary folder refuses
    /// ACLs, or this is no GNU tar.
    Unknown {
        /// What stood in the way.
        why: String,
    },
}

impl TarProbe {
    /// The answer as the command prints it.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data is JSON")
    }
}

/// `probe-tar PATH-or-NAME`: the tar `binary` held to the writer's floor by
/// `stage create`'s own probe ([`crate::tar::probe`]): its version, and a real
/// ACL written and read back (plan 4.3). `binary` is a bare name, looked for
/// on this account's `PATH`, or an absolute path ([`ServiceError::NotAbsolute`]
/// otherwise), as `[tar] binary` takes it.
///
/// The proof needs a file with an ACL: it is made in a folder of its own
/// inside `scratch` (the command gives the temporary folder) and is gone when
/// this returns. Nothing else is written.
pub fn probe_tar(binary: &str, scratch: &Path) -> Result<TarProbe, ServiceError> {
    if binary.is_empty() || (binary.contains('/') && !binary.starts_with('/')) {
        return Err(ServiceError::NotAbsolute {
            path: PathBuf::from(binary),
        });
    }
    let check = match crate::tar::probe(binary, scratch) {
        Ok(check) => check,
        Err(TapectlError::TarNotFound(_)) => return Ok(TarProbe::Missing),
        Err(e) => return Ok(TarProbe::CannotRun { why: e.to_string() }),
    };
    let refusal = check.refusal();
    Ok(TarProbe::Found(TarFacts {
        path: check.path,
        first_line: check.first_line,
        version: check.version.map(|v| v.to_string()),
        meets_floor: check.meets_floor,
        acl: match check.acl {
            AclSupport::Yes => AclFacts::Yes,
            AclSupport::No(why) => AclFacts::No { why },
            AclSupport::Unknown(why) => AclFacts::Unknown { why },
        },
        refusal,
    }))
}

// ── probe-kit ────────────────────────────────────────────────────────────

/// `probe-kit DIR`: the Heir Kit in `dir`, known by the program every kit
/// carries. `None`: there is no kit there, or this account cannot list the
/// folder (`probe-dir` says which). For a host that keeps its kit elsewhere
/// (`--kit-out`) than the folder [`super::state::ArchiveState::heir_kit`] is
/// about.
pub fn probe_kit(dir: &Path) -> Result<Option<HeirKitFacts>, ServiceError> {
    if !dir.is_absolute() {
        return Err(ServiceError::NotAbsolute {
            path: dir.to_path_buf(),
        });
    }
    Ok(read_heir_kit(dir))
}

/// [`probe_kit`]'s answer as the command prints it: the facts, or `null`.
pub fn kit_to_json(kit: &Option<HeirKitFacts>) -> String {
    serde_json::to_string(kit).expect("plain data is JSON")
}

/// Read what `probe-kit` printed.
pub fn kit_from_json(text: &str) -> Result<Option<HeirKitFacts>, NotTheDocument> {
    Ok(serde_json::from_str(text)?)
}

// ── escrow-mark ──────────────────────────────────────────────────────────

/// `escrow-mark set`: put the mark `<state>/escrow-not-confirmed` in place,
/// 0600, and on stable storage before this returns, since what follows it is
/// a secret shown once. A mark already there stays. The state folder is
/// never made ([`ServiceError::NoStateFolder`]).
pub fn escrow_mark_set(paths: &TapectlPaths) -> Result<(), ServiceError> {
    if !paths.home.is_dir() {
        return Err(ServiceError::NoStateFolder {
            dir: paths.home.clone(),
        });
    }
    let mark = escrow_mark_file(&paths.home);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&mark)
        .map_err(|e| io_error(&mark, e))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| io_error(&mark, e))?;
    crate::staging::make_durable(&file, &mark).map_err(|e| io_error(&mark, e))
}

/// `escrow-mark clear`: take the mark away. `false` when there was none.
pub fn escrow_mark_clear(paths: &TapectlPaths) -> Result<bool, ServiceError> {
    let mark = escrow_mark_file(&paths.home);
    match std::fs::remove_file(&mark) {
        Ok(()) => {
            // Best effort: a mark that a crash brings back asks once more,
            // which is the safe way to be wrong.
            let _ = std::fs::File::open(&paths.home).and_then(|dir| dir.sync_all());
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(&mark, e)),
    }
}

// ── rehearse ─────────────────────────────────────────────────────────────

/// `rehearse check|look|run|old|tidy`: the service user's half of `tapectl
/// rehearse` (plan section 8), for the archive at `paths`. `run` ERASES the
/// cartridge it is given the serial of, after the refusals of
/// [`crate::rehearse::Side::run`]. An answer goes to `out`; the exit status
/// is what this returns (the suite's own, for `run`).
pub fn rehearse(
    places: &SystemPlaces,
    paths: &TapectlPaths,
    action: &crate::rehearse::ServiceAction,
    out: &mut dyn Write,
) -> Result<i32, crate::rehearse::RehearseError> {
    use crate::rehearse::{serve, Side, TapeLock};
    let side = Side::of_process(paths, places, TapeLock::Host(places.run_dir()))?;
    serve(&side, action, out)
}

// ── The finish of an upgrade ─────────────────────────────────────────────

/// `upgrade-record`: put `text` (the command's stdin) in place as
/// `<state>/upgrade-<version>`, the record of what an upgrade's finish has
/// done (plan 7.1), 0600, whole or not at all, and on stable storage before
/// this returns. `version` is this program's own. The state folder is never
/// made ([`ServiceError::NoStateFolder`]).
pub fn upgrade_record_write(
    paths: &TapectlPaths,
    version: &str,
    text: &str,
) -> Result<(), ServiceError> {
    if !paths.home.is_dir() {
        return Err(ServiceError::NoStateFolder {
            dir: paths.home.clone(),
        });
    }
    let record = upgrade_record_file(&paths.home, version);
    put_in_place(&mut text.as_bytes(), &record)
}

/// Where `keep-schema-copy` puts its copy: `<dir>/tapectl-pre-<version>.db`,
/// a name the daily backup's prune does not match (the ledger's G2).
pub fn kept_schema_copy_file(dir: &Path, version: &str) -> PathBuf {
    dir.join(format!("tapectl-pre-{version}.db"))
}

/// `keep-schema-copy SCHEMA DIR`: copy the catalog's copy from before its
/// schema `schema` was changed ([`schema_copy_file`]) into the backup folder
/// `dir`, which is another disk than the catalog's where the host has one
/// (the ledger's G2), and give the file's name. 0600, whole or not at all. An
/// earlier one of this `version` (this program's own) is replaced. No folder
/// is made.
pub fn keep_schema_copy(
    paths: &TapectlPaths,
    version: &str,
    schema: i64,
    dir: &Path,
) -> Result<PathBuf, ServiceError> {
    if !dir.is_absolute() {
        return Err(ServiceError::NotAbsolute {
            path: dir.to_path_buf(),
        });
    }
    let copy = schema_copy_file(&paths.home, schema);
    let mut source = std::fs::File::open(&copy).map_err(|e| io_error(&copy, e))?;
    let kept = kept_schema_copy_file(dir, version);
    put_in_place(&mut source, &kept)?;
    Ok(kept)
}

/// Write `content` to a new file, 0600, beside `file` and rename it over
/// `file`, so that a stop leaves the old one or the new one and no link
/// under the name is followed.
fn put_in_place(content: &mut dyn Read, file: &Path) -> Result<(), ServiceError> {
    let dir = file.parent().unwrap_or(file);
    let mut new = tempfile::NamedTempFile::new_in(dir).map_err(|e| io_error(file, e))?;
    std::io::copy(content, &mut new).map_err(|e| io_error(file, e))?;
    new.as_file().sync_all().map_err(|e| io_error(file, e))?;
    let new = new.persist(file).map_err(|e| io_error(file, e.error))?;
    crate::staging::make_durable(&new, file).map_err(|e| io_error(file, e))
}

// ── sessions ─────────────────────────────────────────────────────────────

/// What `sessions` prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sessions {
    /// The volumes whose write session is not finished, by label.
    pub interrupted: Vec<String>,
}

impl Sessions {
    /// The answer as the command prints it, on one line.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data is JSON")
    }
}

/// `sessions`: the volumes `status` would call interrupted, for the package's
/// `preinst`, which asks the old program before it puts a new one in its
/// place (plan section 15). `status` cannot be asked: it opens the catalog,
/// and an open migrates it. Here the catalog is opened read-only, never
/// migrated and never swept, and nothing beside it is made or removed.
///
/// The sweep is what turns a crashed session's rows from `in_progress` to
/// `interrupted`, so a row still `in_progress` counts. That one may be
/// running at this moment is no harm: whoever asks waits for it too.
///
/// Every answer it is not sure of is an error. No catalog is an empty list
/// only where the state folder is there, is `euid`'s own, and holds no
/// `keys/` either: an archive not made yet.
pub fn sessions(archive: &Startup, euid: u32) -> Result<Sessions, ServiceError> {
    require_known(archive)?;
    let paths = &archive.paths;
    let there = |path: &Path| match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(path, e)),
    };
    let file = &paths.db_file;
    if !there(file)? {
        let dir = paths.home.clone();
        if there(&paths.keys_dir)? {
            return Err(ServiceError::NoCatalog { dir });
        }
        let owner = std::fs::metadata(&dir)
            .map_err(|e| io_error(&dir, e))?
            .uid();
        if owner != euid {
            return Err(ServiceError::StateFolderNotOwned { dir, owner });
        }
        return Ok(Sessions::default());
    }

    let beside = |suffix: &str| {
        let mut name = file.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    // `open_leaving_no_trace` reads the main file alone unless both are
    // there, which is right only when the log has nothing in it.
    let wal = beside("-wal");
    if !there(&beside("-shm"))? && wal.metadata().is_ok_and(|m| m.len() > 0) {
        return Err(ServiceError::UnreadChanges { wal });
    }
    let failed = |source: TapectlError| ServiceError::Catalog {
        file: file.clone(),
        source,
    };
    let conn = open_leaving_no_trace(file).map_err(|e| failed(e.into()))?;
    let pragma = |name: &str| -> Result<i64, ServiceError> {
        conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .map_err(|e| failed(e.into()))
    };
    let not_ours = |why: String| ServiceError::NotThisPrograms {
        file: file.clone(),
        why,
    };
    let schema = pragma("user_version")?;
    if pragma("application_id")? != crate::db::APPLICATION_ID || schema < 1 {
        return Err(not_ours("is not a catalog of tapectl 2.x".to_string()));
    }
    let latest = crate::db::latest_schema_version().map_err(failed)?;
    if schema > latest {
        return Err(not_ours(format!(
            "was written by a newer tapectl (schema {schema}; this one reads up to {latest}): \
             ask that one"
        )));
    }
    Ok(Sessions {
        interrupted: crate::cli::status::unfinished_write_targets(&conn).map_err(failed)?,
    })
}

// ── log ──────────────────────────────────────────────────────────────────

/// `log`: append `text` to `setup.log` ([`SystemPlaces::setup_log`]), ending
/// it in a newline, and make the file 0640 when it is new so that the
/// operators' group reads it. The logs folder is the package's: one that is
/// missing is an error, never made here.
///
/// An age secret key in `text` is cut to its prefix, though the operator's
/// side never holds one it could hand over.
pub fn log_append(places: &SystemPlaces, text: &str) -> Result<(), ServiceError> {
    if text.is_empty() {
        return Ok(());
    }
    let log = places.setup_log();
    let is_new = log.symlink_metadata().is_err();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o640)
        .open(&log)
        .map_err(|e| io_error(&log, e))?;
    if is_new {
        // Whatever the umask took from the mode above.
        file.set_permissions(std::fs::Permissions::from_mode(0o640))
            .map_err(|e| io_error(&log, e))?;
    }
    let mut text = crate::crypto::keys::without_secret_keys(text).into_owned();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    file.write_all(text.as_bytes())
        .map_err(|e| io_error(&log, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().permissions().mode() & 0o7777
    }

    /// Root passes every permission check: say so and skip.
    fn skipped_as_root(what: &str) -> bool {
        let root = nix::unistd::geteuid().is_root();
        if root {
            eprintln!("SKIPPED ({what}): root passes every permission check");
        }
        root
    }

    #[test]
    fn a_folder_this_account_can_write_is_writable_with_its_owner_and_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        chmod(&dir, 0o2750);
        let meta = dir.metadata().unwrap();
        let probe = probe_dir(&dir).unwrap();
        assert_eq!(
            probe,
            DirProbe::Writable(DirFacts {
                uid: meta.uid(),
                gid: meta.gid(),
                mode: 0o2750,
                readable: true,
            })
        );
        assert_eq!(
            serde_json::from_str::<DirProbe>(&probe.to_json()).unwrap(),
            probe
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_missing_folder_names_the_first_part_that_is_not_there() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        let missing = |first: &Path| DirProbe::Missing {
            first_missing: first.to_path_buf(),
        };
        assert_eq!(probe_dir(&dir).unwrap(), missing(&dir));
        assert_eq!(probe_dir(&dir.join("a/b")).unwrap(), missing(&dir));
        assert!(!dir.exists(), "nothing was made");
    }

    #[test]
    fn a_file_in_the_way_is_named() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("f");
        std::fs::write(&file, "").unwrap();
        for path in [file.clone(), file.join("below")] {
            assert_eq!(
                probe_dir(&path).unwrap(),
                DirProbe::NotAFolder { what: file.clone() }
            );
        }
    }

    #[test]
    fn a_relative_path_is_refused() {
        assert!(matches!(
            probe_dir(Path::new("srv")),
            Err(ServiceError::NotAbsolute { .. })
        ));
    }

    #[test]
    fn an_ancestor_this_account_cannot_enter_is_named() {
        if skipped_as_root("an ancestor without x") {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let closed = tmp.path().join("closed");
        let inside = closed.join("a/b");
        std::fs::create_dir_all(&inside).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        chmod(&closed, 0o600);
        let below = probe_dir(&inside).unwrap();
        let absent = probe_dir(&closed.join("no-such")).unwrap();
        let through = probe_dir(&link).unwrap();
        chmod(&closed, 0o700);
        let not_past = |ancestor: &Path| DirProbe::NotTraversable {
            ancestor: ancestor.to_path_buf(),
        };
        assert_eq!(below, not_past(&closed));
        assert_eq!(absent, not_past(&closed), "never \"missing\": unknown");
        assert_eq!(through, not_past(&link));
        assert!(matches!(probe_dir(&inside), Ok(DirProbe::Writable(_))));
    }

    #[test]
    fn a_folder_this_account_cannot_write_is_read_only() {
        if skipped_as_root("a folder without w") {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        for (mode, readable) in [(0o500, true), (0o300, false), (0o000, false)] {
            chmod(&dir, mode);
            let probe = probe_dir(&dir).unwrap();
            let facts = probe.facts().unwrap();
            assert_eq!((facts.mode, facts.readable), (mode, readable));
            let writable = matches!(probe, DirProbe::Writable(_));
            assert_eq!(writable, mode == 0o300, "{mode:o}");
        }
        chmod(&dir, 0o700);
    }

    #[test]
    fn a_device_is_judged_by_access_and_only_a_character_device_is_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("f");
        std::fs::write(&file, "").unwrap();
        assert_eq!(probe_device(&file), DeviceProbe::NotADevice);
        assert_eq!(probe_device(tmp.path()), DeviceProbe::NotADevice);
        assert_eq!(probe_device(&tmp.path().join("nst9")), DeviceProbe::Missing);
        assert_eq!(probe_device(Path::new("/dev/null")), DeviceProbe::Usable);
        // By its link, as a by-id path is.
        let link = tmp.path().join("by-id");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        assert_eq!(probe_device(&link), DeviceProbe::Usable);
    }

    #[test]
    fn a_device_of_another_group_names_the_group_to_join() {
        // Root's own node on every Linux; it is stat'ed, never opened.
        let node = Path::new("/dev/mem");
        let Ok(meta) = std::fs::metadata(node) else {
            eprintln!("SKIPPED: no {} here", node.display());
            return;
        };
        if skipped_as_root("a node without rw") {
            return;
        }
        assert_eq!(
            probe_device(node),
            DeviceProbe::NoAccess {
                uid: meta.uid(),
                gid: meta.gid(),
                mode: meta.mode() & 0o7777,
            }
        );
    }

    #[test]
    fn the_escrow_mark_is_private_set_twice_and_cleared_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("state"));
        assert!(matches!(
            escrow_mark_set(&paths),
            Err(ServiceError::NoStateFolder { .. })
        ));
        assert!(!paths.home.exists(), "the state folder is never made");

        std::fs::create_dir(&paths.home).unwrap();
        assert!(!escrow_mark_clear(&paths).unwrap());
        escrow_mark_set(&paths).unwrap();
        let mark = paths.home.join("escrow-not-confirmed");
        assert_eq!(mode(&mark), 0o600);
        chmod(&mark, 0o644);
        escrow_mark_set(&paths).unwrap();
        assert_eq!(mode(&mark), 0o600);
        assert!(escrow_mark_clear(&paths).unwrap());
        assert!(!mark.exists());
    }

    #[test]
    fn the_log_is_appended_to_and_readable_by_its_group() {
        let tmp = tempfile::TempDir::new().unwrap();
        let places = SystemPlaces::under(tmp.path());
        let log = places.setup_log();
        assert!(matches!(
            log_append(&places, "x\n"),
            Err(ServiceError::Io { .. })
        ));
        assert!(!log.parent().unwrap().exists(), "the folder is never made");

        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        log_append(&places, "").unwrap();
        assert!(!log.exists());
        log_append(&places, "first\n").unwrap();
        assert_eq!(mode(&log), 0o640);
        log_append(
            &places,
            "second AGE-SECRET-KEY-PQ-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "first\nsecond AGE-SECRET-KEY-(not shown)\n"
        );
    }

    /// The names in `dir`.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_upgrades_record_is_replaced_whole_and_its_folder_is_never_made() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("state"));
        assert!(matches!(
            upgrade_record_write(&paths, "2.6.0", "x"),
            Err(ServiceError::NoStateFolder { .. })
        ));
        assert!(!paths.home.exists());

        std::fs::create_dir(&paths.home).unwrap();
        // A link someone left under the name is replaced, not followed.
        let other = tmp.path().join("other");
        std::fs::write(&other, "mine").unwrap();
        let record = upgrade_record_file(&paths.home, "2.6.0");
        std::os::unix::fs::symlink(&other, &record).unwrap();
        for text in ["a longer first record\n", "second\n"] {
            upgrade_record_write(&paths, "2.6.0", text).unwrap();
            assert_eq!(std::fs::read_to_string(&record).unwrap(), text);
            assert_eq!(mode(&record), 0o600);
        }
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "mine");
        assert_eq!(names(&paths.home), ["upgrade-2.6.0"]);
    }

    /// The ledger's G2.
    #[test]
    fn the_copy_from_before_a_schema_change_is_kept_in_the_backup_folder_too() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("state"));
        let backups = tmp.path().join("backups");
        std::fs::create_dir(&paths.home).unwrap();
        std::fs::create_dir(&backups).unwrap();
        let keep = |dir: &Path| keep_schema_copy(&paths, "2.7.0", 40, dir);
        assert!(matches!(
            keep(&backups),
            Err(ServiceError::Io { path, .. }) if path == schema_copy_file(&paths.home, 40)
        ));
        std::fs::write(schema_copy_file(&paths.home, 40), "the catalog").unwrap();
        for _ in 0..2 {
            assert_eq!(
                keep(&backups).unwrap(),
                backups.join("tapectl-pre-2.7.0.db")
            );
        }
        let kept = backups.join("tapectl-pre-2.7.0.db");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "the catalog");
        assert_eq!(mode(&kept), 0o600);
        assert_eq!(names(&backups), ["tapectl-pre-2.7.0.db"]);
        assert!(matches!(
            keep(Path::new("backups")),
            Err(ServiceError::NotAbsolute { .. })
        ));
        let missing = tmp.path().join("not-there");
        assert!(matches!(keep(&missing), Err(ServiceError::Io { .. })));
        assert!(!missing.exists());
    }

    #[test]
    fn only_the_owner_of_the_configs_folder_may_run_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let places = SystemPlaces::under(tmp.path());
        let me = nix::unistd::geteuid().as_raw();
        assert!(matches!(
            require_config_owner(&places, me),
            Err(ServiceError::NoConfigFolder { .. })
        ));
        std::fs::create_dir_all(places.config_dir()).unwrap();
        require_config_owner(&places, me).unwrap();
        assert!(matches!(
            require_config_owner(&places, me + 1),
            Err(ServiceError::NotTheOwner { owner, euid, .. }) if (owner, euid) == (me, me + 1)
        ));
    }

    #[test]
    fn the_state_action_prints_the_document() {
        let tmp = tempfile::TempDir::new().unwrap();
        let around = Surroundings {
            program: tmp.path().join("tapectl"),
            version: "2.6.0".into(),
            host: "h".into(),
            path_var: Default::default(),
            heir_kit_dir: tmp.path().join("kit"),
            upgrade_pending: tmp.path().join("upgrade-pending"),
            old_pointer: tmp.path().join("home-pointer"),
        };
        let paths = TapectlPaths::new(tmp.path().join("home"));
        let text = state(&paths, &around);
        let read = super::super::state::ArchiveState::from_json(&text).unwrap();
        assert_eq!(read, collect(&paths, &around));
    }

    /// An executable file that does what `body` says.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let file = dir.join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        chmod(&file, 0o755);
        file
    }

    #[test]
    fn a_tar_is_held_to_the_floor_and_the_acl_proof_and_nothing_is_left() {
        let tmp = tempfile::TempDir::new().unwrap();
        let scratch = tmp.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let probe = |binary: &str| {
            // A script just written cannot be run while a child another test
            // forked still holds it open: try again.
            let probe = std::iter::repeat_with(|| probe_tar(binary, &scratch).unwrap())
                .take(50)
                .find(|probe| {
                    let busy = matches!(probe, TarProbe::CannotRun { why }
                        if why.contains("Text file busy"));
                    if busy {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    !busy
                })
                .expect("it was busy fifty times");
            assert_eq!(
                serde_json::from_str::<TarProbe>(&probe.to_json()).unwrap(),
                probe
            );
            assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
            probe
        };

        // The suite's own GNU tar, by its bare name, as a service would.
        let TarProbe::Found(facts) = probe("tar") else {
            panic!("the suite needs GNU tar on PATH");
        };
        assert!(facts.path.is_absolute());
        assert!(facts.meets_floor, "{facts:?}");
        assert_eq!(facts.refusal, None, "{facts:?}");
        assert!(!matches!(facts.acl, AclFacts::No { .. }), "{facts:?}");

        // A tar below the floor, by its path, as home2's own is.
        let old = script(tmp.path(), "old-tar", "echo 'tar (GNU tar) 1.30'");
        let TarProbe::Found(facts) = probe(old.to_str().unwrap()) else {
            panic!("it runs");
        };
        assert_eq!(facts.path, old);
        assert_eq!(facts.version.as_deref(), Some("1.30"));
        assert!(!facts.meets_floor);
        assert!(facts.refusal.unwrap().contains("below"));

        // The right version, and no proof that it stores an ACL: the step
        // sees that apart from a refusal.
        let mute = script(tmp.path(), "mute-tar", "echo 'tar (GNU tar) 1.35'");
        let TarProbe::Found(facts) = probe(mute.to_str().unwrap()) else {
            panic!("it runs");
        };
        assert!(facts.meets_floor);
        assert!(!matches!(facts.acl, AclFacts::Yes), "{facts:?}");

        assert_eq!(probe("/nonexistent/tar"), TarProbe::Missing);
        assert_eq!(probe("no-such-tar-tapectl-test"), TarProbe::Missing);
        for relative in ["", "bin/tar", "./tar"] {
            assert!(matches!(
                probe_tar(relative, &scratch),
                Err(ServiceError::NotAbsolute { .. })
            ));
        }
    }

    #[test]
    fn a_kit_is_found_in_the_folder_that_is_named() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("fr-kit");
        let probe = || {
            let kit = probe_kit(&dir).unwrap();
            assert_eq!(kit_from_json(&kit_to_json(&kit)).unwrap(), kit);
            kit
        };
        assert_eq!(probe(), None, "no folder");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(probe(), None, "no kit in it");
        std::fs::write(dir.join("tapectl-2.6.0"), "").unwrap();
        assert_eq!(
            probe(),
            Some(HeirKitFacts {
                dir: dir.clone(),
                version: "2.6.0".into()
            })
        );
        assert!(matches!(
            probe_kit(Path::new("fr-kit")),
            Err(ServiceError::NotAbsolute { .. })
        ));
        assert!(kit_from_json("sudo: a password is required").is_err());
    }

    /// `/etc/tapectl` under a folder of its own, with `config` in it.
    fn etc(config: Option<&str>) -> (tempfile::TempDir, SystemPlaces, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let places = SystemPlaces::under(tmp.path());
        std::fs::create_dir_all(places.config_dir()).unwrap();
        let file = places.config_file();
        if let Some(config) = config {
            std::fs::write(&file, config).unwrap();
        }
        (tmp, places, file)
    }

    fn places_written(places: &SystemPlaces, state: &str) -> Result<bool, ServiceError> {
        write_config(
            places,
            Path::new(state),
            Path::new("/srv/logs"),
            Path::new("/srv/staging"),
        )
    }

    #[test]
    fn the_first_config_is_inits_with_the_hosts_places() {
        let (_tmp, places, file) = etc(None);
        assert!(places_written(&places, "/srv/state").unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(crate::config::LTO_BACKEND_EXAMPLE));
        assert!(text.contains(crate::config::HOST_CHECK_EXAMPLE));
        let config = crate::config::Config::load(&file).unwrap();
        let paths = config.paths.unwrap();
        assert_eq!(paths.state.as_deref(), Some(Path::new("/srv/state")));
        assert_eq!(paths.logs.as_deref(), Some(Path::new("/srv/logs")));
        assert_eq!(config.staging.directory, "/srv/staging");
        assert_eq!(config.ops.unwrap().group, "tapectl-ops");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        // Again: nothing to write.
        assert!(!places_written(&places, "/srv/state").unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        assert_eq!(std::fs::read_dir(places.config_dir()).unwrap().count(), 1);
    }

    #[test]
    fn a_config_that_is_there_keeps_its_other_lines_and_its_mode() {
        let had = "# mine\n[staging]\ndirectory = \"/old\" # why\njobs = 2\n\n[tar]\n\
                   binary = \"/usr/local/bin/tar\"\n";
        let (_tmp, places, file) = etc(Some(had));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(places_written(&places, "/srv/state").unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        for line in [
            "# mine\n",
            "directory = \"/srv/staging\" # why\n",
            "jobs = 2\n",
            "binary = \"/usr/local/bin/tar\"\n",
            "state = \"/srv/state\"\n",
            "logs = \"/srv/logs\"\n",
            "group = \"tapectl-ops\"\n",
        ] {
            assert!(text.contains(line), "{line}\n{text}");
        }
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert!(!places_written(&places, "/srv/state").unwrap());
    }

    #[test]
    fn a_config_that_is_no_toml_and_a_relative_place_are_refused() {
        let (_tmp, places, file) = etc(Some("[staging\n"));
        assert!(matches!(
            places_written(&places, "/srv/state"),
            Err(ServiceError::Config(_))
        ));
        assert!(matches!(
            places_written(&places, "srv/state"),
            Err(ServiceError::NotAbsolute { .. })
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[staging\n");
    }

    const DRIVE: NewDrive = NewDrive {
        name: "lto6",
        device: "/dev/tape/by-id/scsi-X-nst",
        generation: "LTO-6",
        room: Some("99008M"),
    };

    #[test]
    fn a_drive_is_added_once_and_needs_no_archive() {
        let (_tmp, places, file) = etc(None);
        assert!(matches!(
            add_drive(&places, &DRIVE),
            Err(ServiceError::Io { .. })
        ));
        places_written(&places, "/srv/state").unwrap();
        add_drive(&places, &DRIVE).unwrap();
        let config = crate::config::Config::load(&file).unwrap();
        let [drive] = &config.backends.lto[..] else {
            panic!("one drive: {:?}", config.backends.lto);
        };
        assert_eq!(
            (
                drive.name.as_str(),
                drive.device_tape.as_str(),
                drive.generation.as_str(),
                drive.post_warning_bytes.as_deref(),
            ),
            (DRIVE.name, DRIVE.device, "LTO-6", Some("99008M"))
        );
        // The same name, or the same node under another name.
        let before = std::fs::read_to_string(&file).unwrap();
        for again in [
            DRIVE,
            NewDrive {
                name: "other",
                ..DRIVE
            },
            NewDrive {
                device: "/dev/tape/by-id/scsi-Y-nst",
                ..DRIVE
            },
        ] {
            let refused = add_drive(&places, &again).unwrap_err();
            assert!(matches!(refused, ServiceError::Config(_)));
            assert!(refused.to_string().contains("already"), "{refused}");
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn a_drives_room_is_set_when_it_has_none_and_never_replaced() {
        let (_tmp, places, file) = etc(None);
        places_written(&places, "/srv/state").unwrap();
        add_drive(
            &places,
            &NewDrive {
                room: None,
                ..DRIVE
            },
        )
        .unwrap();
        assert!(set_drive_room(&places, "lto6", "99008M").unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("post_warning_bytes = \"99008M\""), "{text}");
        assert!(!set_drive_room(&places, "lto6", "99008000000").unwrap());
        let refused = set_drive_room(&places, "lto6", "90G").unwrap_err();
        assert!(matches!(
            &refused,
            ServiceError::DriveRoomSet { has, asked, .. } if has == "99008M" && asked == "90G"
        ));
        assert!(matches!(
            set_drive_room(&places, "lto9", "90G"),
            Err(ServiceError::NoSuchDrive { .. })
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    /// A host with the system archive's config and an empty state folder.
    struct Installed {
        tmp: tempfile::TempDir,
        places: SystemPlaces,
        state: PathBuf,
        me: u32,
    }

    impl Installed {
        fn new() -> Installed {
            let tmp = tempfile::TempDir::new().unwrap();
            let host = Installed {
                places: SystemPlaces::under(tmp.path().join("root")),
                state: tmp.path().join("state"),
                me: nix::unistd::geteuid().as_raw(),
                tmp,
            };
            std::fs::create_dir_all(host.places.config_dir()).unwrap();
            std::fs::create_dir(&host.state).unwrap();
            host.config(&format!("[paths]\nstate = {:?}\n", host.state));
            host
        }

        fn config(&self, text: &str) {
            std::fs::write(self.places.config_file(), text).unwrap();
        }

        fn archive(&self) -> Startup {
            archive(&self.places, self.me, None, None).unwrap()
        }

        fn ask(&self) -> Result<Vec<String>, ServiceError> {
            sessions(&self.archive(), self.me).map(|answer| answer.interrupted)
        }

        fn db(&self) -> PathBuf {
            self.state.join("tapectl.db")
        }

        /// A catalog of schema 1, by the migration that made it, in WAL mode
        /// as every catalog is.
        fn catalog_one_schema_behind(&self) -> Connection {
            let conn = Connection::open(self.db()).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
            conn.execute_batch(include_str!("../../db/migrations/001_baseline.sql"))
                .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn
        }

        /// Every file of the state folder with its bytes.
        fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
            let mut files: Vec<_> = std::fs::read_dir(&self.state)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .map(|path| (path.clone(), std::fs::read(&path).unwrap_or_default()))
                .collect();
            files.sort();
            files
        }
    }

    use rusqlite::Connection;

    /// One volume and one write of it.
    fn write(conn: &Connection, label: &str, volume: &str, condition: &str, session: &str) {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status,
                                  observed_condition)
             VALUES (?1, 'lto', 'd', 1, ?2, ?3)",
            [label, volume, condition],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, 1, ?1, ?2)",
            rusqlite::params![id, session],
        )
        .unwrap();
    }

    /// The preinst's question, on the catalog an upgrade finds: one schema
    /// behind. Answered, and the catalog is byte for byte what it was, with
    /// nothing beside it.
    #[test]
    fn sessions_reads_an_older_catalog_and_leaves_it_as_it_was() {
        if skipped_as_root("the service user's command") {
            return;
        }
        let host = Installed::new();
        assert!(crate::db::latest_schema_version().unwrap() > 1);
        let conn = host.catalog_one_schema_behind();
        write(&conn, "DONE", "sealed", "ok", "completed");
        write(&conn, "PLANNED", "initialized", "ok", "planned");
        drop(conn);
        let before = host.files();
        assert_eq!(before.len(), 1, "a closed catalog is one file");
        assert_eq!(host.ask().unwrap(), Vec::<String>::new());
        assert_eq!(host.files(), before);

        let conn = Connection::open(host.db()).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        // One the sweep has marked, one it has not, and one no command could
        // go on with, which `status` leaves out too.
        write(&conn, "L-STOPPED", "initialized", "ok", "interrupted");
        write(&conn, "L-CRASHED", "initialized", "ok", "in_progress");
        write(&conn, "L-BAD", "initialized", "quarantined", "interrupted");
        drop(conn);
        let before = host.files();
        assert_eq!(host.ask().unwrap(), ["L-CRASHED", "L-STOPPED"]);
        assert_eq!(host.files(), before);
        let schema: i64 = Connection::open(host.db())
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(schema, 1, "never migrated");
        assert_eq!(
            Sessions {
                interrupted: host.ask().unwrap()
            }
            .to_json(),
            r#"{"interrupted":["L-CRASHED","L-STOPPED"]}"#
        );
    }

    /// A crash leaves the last changes in the `-wal`. They are read through
    /// it while SQLite's `-shm` is there; without that, reading them would
    /// change the folder, so it is not known.
    #[test]
    fn sessions_sees_what_a_crash_left_in_the_log_or_says_it_cannot() {
        if skipped_as_root("the service user's command") {
            return;
        }
        let host = Installed::new();
        drop(host.catalog_one_schema_behind());
        let conn = Connection::open(host.db()).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        write(&conn, "L", "initialized", "ok", "in_progress");
        let names = |host: &Installed| {
            host.files()
                .into_iter()
                .map(|(path, _)| path.file_name().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let before = names(&host);
        assert_eq!(before.len(), 3, "the write is in the log: {before:?}");
        assert_eq!(host.ask().unwrap(), ["L"]);
        assert_eq!(names(&host), before);

        // What a crash leaves: all three files, and no process on them, so
        // `sessions` is the first to open the catalog and the last to close
        // it, which is when SQLite would fold the log in and remove it.
        let crashed = Installed::new();
        for name in ["tapectl.db", "tapectl.db-wal", "tapectl.db-shm"] {
            std::fs::copy(host.state.join(name), crashed.state.join(name)).unwrap();
        }
        let kept = |host: &Installed| {
            ["tapectl.db", "tapectl.db-wal"]
                .map(|name| std::fs::read(host.state.join(name)).unwrap())
        };
        let (bytes, all) = (kept(&crashed), names(&crashed));
        for _ in 0..2 {
            assert_eq!(crashed.ask().unwrap(), ["L"]);
            assert_eq!(kept(&crashed), bytes);
            assert_eq!(names(&crashed), all);
        }

        // The same, without the index.
        let copy = Installed::new();
        for name in ["tapectl.db", "tapectl.db-wal"] {
            std::fs::copy(host.state.join(name), copy.state.join(name)).unwrap();
        }
        let before = copy.files();
        let refused = copy.ask();
        assert!(
            matches!(&refused, Err(ServiceError::UnreadChanges { wal })
                if wal.ends_with("tapectl.db-wal")),
            "{refused:?}"
        );
        assert_eq!(copy.files(), before);
    }

    #[test]
    fn sessions_of_an_archive_not_made_yet_is_none_and_of_a_lost_one_unknown() {
        if skipped_as_root("the service user's command") {
            return;
        }
        let host = Installed::new();
        assert_eq!(host.ask().unwrap(), Vec::<String>::new());
        assert_eq!(host.files(), [], "nothing was made");

        // The empty mount point of a filesystem that is not mounted is
        // another account's.
        let other = sessions(&host.archive(), host.me + 1);
        assert!(
            matches!(&other, Err(ServiceError::StateFolderNotOwned { owner, .. })
                if *owner == host.me),
            "{other:?}"
        );

        std::fs::create_dir(host.state.join("keys")).unwrap();
        let lost = host.ask();
        assert!(
            matches!(&lost, Err(ServiceError::NoCatalog { dir }) if *dir == host.state),
            "{lost:?}"
        );
        std::fs::remove_dir(host.state.join("keys")).unwrap();

        std::fs::remove_dir(&host.state).unwrap();
        let unmounted = host.ask();
        assert!(
            matches!(
                &unmounted,
                Err(ServiceError::Layout(LayoutRefusal::StateMissing { state, .. }))
                    if *state == host.state
            ),
            "{unmounted:?}"
        );
        assert!(!host.state.exists());
    }

    /// A catalog another command holds is "ask again later" to the preinst,
    /// by its own exit code.
    #[test]
    fn a_busy_catalog_keeps_its_exit_code() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_string()),
        );
        let code = |source: TapectlError| {
            let error = anyhow::Error::from(ServiceError::Catalog {
                file: PathBuf::from("/s/tapectl.db"),
                source,
            });
            crate::error::ErrorContract::Ordinary.exit_code(&error)
        };
        assert_eq!(code(busy.into()), crate::error::EXIT_CATALOG_BUSY);
        assert_eq!(code(TapectlError::Other("no".into())), 2);
    }

    #[test]
    fn sessions_says_so_when_the_config_or_the_catalog_cannot_be_read() {
        if skipped_as_root("the service user's command") {
            return;
        }
        let host = Installed::new();
        let good = std::fs::read_to_string(host.places.config_file()).unwrap();
        host.config("[paths\nstate = ");
        let refused = host.ask().unwrap_err();
        assert!(
            matches!(
                refused,
                ServiceError::Layout(LayoutRefusal::ConfigNotToml { .. })
            ),
            "{refused:?}"
        );
        assert_eq!(refused.to_string().lines().count(), 1);
        host.config(&good);
        chmod(&host.places.config_file(), 0o000);
        let refused = host.ask();
        chmod(&host.places.config_file(), 0o600);
        assert!(
            matches!(
                refused,
                Err(ServiceError::Layout(LayoutRefusal::ConfigUnreadable { .. }))
            ),
            "never \"beside the config\": {refused:?}"
        );

        std::fs::write(host.db(), "not a database, however long this text goes on").unwrap();
        let refused = host.ask();
        assert!(
            matches!(refused, Err(ServiceError::Catalog { .. })),
            "{refused:?}"
        );
        std::fs::remove_file(host.db()).unwrap();

        let conn = host.catalog_one_schema_behind();
        let newer = crate::db::latest_schema_version().unwrap() + 1;
        conn.pragma_update(None, "user_version", newer).unwrap();
        drop(conn);
        let refused = host.ask();
        assert!(
            matches!(&refused, Err(ServiceError::NotThisPrograms { why, .. })
                if why.contains("newer")),
            "{refused:?}"
        );
        let conn = Connection::open(host.db()).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.pragma_update(None, "application_id", 7).unwrap();
        drop(conn);
        assert!(matches!(
            host.ask(),
            Err(ServiceError::NotThisPrograms { .. })
        ));

        std::fs::remove_file(host.places.config_file()).unwrap();
        assert!(matches!(host.ask(), Err(ServiceError::NoConfig { .. })));
    }

    /// The command works on the archive of the config in its fixed place and
    /// on no other, and the mark never goes where a guess would put it.
    #[test]
    fn the_command_has_one_archive_and_a_mark_needs_to_know_where() {
        if skipped_as_root("the service user's command") {
            return;
        }
        let host = Installed::new();
        let config = host.places.config_file();
        let config = config.to_str().unwrap();
        let ask = |euid, home, config| archive(&host.places, euid, home, config);
        assert_eq!(
            ask(host.me, None, Some(config)).unwrap().paths.home,
            host.state
        );
        let elsewhere = host.tmp.path().join("other.toml");
        for (home, config) in [
            (Some("/h"), None),
            (Some("/h"), Some(config)),
            (None, elsewhere.to_str()),
        ] {
            assert!(matches!(
                ask(host.me, home, config),
                Err(ServiceError::AnotherArchive { .. })
            ));
        }
        assert!(matches!(ask(0, None, None), Err(ServiceError::AsRoot)));

        let mark = host.state.join("escrow-not-confirmed");
        escrow_mark(&host.archive(), true).unwrap();
        assert!(mark.exists());
        escrow_mark(&host.archive(), false).unwrap();
        escrow_mark(&host.archive(), false).unwrap();
        assert!(!mark.exists());

        host.config("[paths\n");
        assert!(matches!(
            escrow_mark(&host.archive(), true),
            Err(ServiceError::Layout(_))
        ));
        std::fs::remove_file(config).unwrap();
        let none = host.archive();
        assert!(matches!(
            escrow_mark(&none, true),
            Err(ServiceError::NoConfig { .. })
        ));
        assert_eq!(
            std::fs::read_dir(host.places.config_dir()).unwrap().count(),
            0,
            "nothing was put beside the config"
        );
        // `state` answers all the same.
        let document = state(&none.paths, &surroundings(&host.places));
        assert!(crate::setup::system::state::ArchiveState::from_json(&document).is_ok());
    }
}
