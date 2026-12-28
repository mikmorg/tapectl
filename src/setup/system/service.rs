//! The actions of the hidden command `tapectl setup-service`, as library
//! functions (`docs/design/v2.6-install-plan.md` 5.1 and 6.1): `state`,
//! `probe-dir`, `probe-device`, `escrow-mark set|clear` and `log`.
//!
//! **Side: the service user's.** The operator's process never calls these: it
//! asks for them through [`super::host::Host::service`], since "can the
//! service user reach this folder" has only one account that can answer it,
//! and reads the answer back ([`DirProbe`] and [`DeviceProbe`] are JSON, as
//! [`super::state::ArchiveState`] is).
//!
//! Each needs no archive to exist. The command refuses unless it runs as the
//! owner of the config's folder ([`require_config_owner`]).

use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::unistd::{access, AccessFlags};
use serde::{Deserialize, Serialize};

use super::places::SystemPlaces;
use super::state::{collect, escrow_mark_file, Surroundings};
use crate::config::TapectlPaths;

/// Why an action was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The config's folder is not there: the package is not installed.
    #[error("{} is not there: `tapectl setup-service` is for a host the tapectl package is installed on", dir.display())]
    NoConfigFolder { dir: PathBuf },

    /// Another account than the config folder's owner ran it.
    #[error(
        "`tapectl setup-service` is `tapectl setup --system`'s own command, and runs only as \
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

    /// A file could not be written or removed.
    #[error("{}: {why}", path.display())]
    Io { path: PathBuf, why: String },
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
}
