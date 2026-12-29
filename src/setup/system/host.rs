//! [`Host`]: the only way a step of `setup --system` reaches the machine
//! (`docs/design/v2.6-install-plan.md` 6.1).
//!
//! **Side: the operator's process.** The operator borrows root for a host
//! action and the service user for an archive action, each through sudo,
//! each printed before it runs:
//!
//! ```text
//! sudo [-n] ARGV
//! sudo [-n] install -m MODE -o OWNER -g GROUP TMP DEST
//! sudo [-n] -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml ARGS
//! ```
//!
//! and runs tapectl as itself for the two commands that are an operator's own
//! (`status` as the group sees it, and the rehearsal), [`Host::operator_terminal`].
//!
//! Two implementations: [`SudoHost`] runs them, [`FakeHost`] records them
//! and answers from a table a test wrote. Every step is written against the
//! trait and tested against the fake; no test runs sudo.
//!
//! Three promises hold for every implementation:
//!
//! - **Nothing goes through a shell.** A command is a list of words, handed
//!   to the kernel as that list. A word with a space or a `;` in it is one
//!   argument.
//! - **The escrow secret cannot be captured.**
//!   [`Host::service_terminal`] returns an exit status and nothing else: its
//!   command's stdout and stderr are the terminal's, never a pipe's.
//! - **This file is the only one under `src/setup/system/` that starts a
//!   process of its own** (held by `only_the_host_starts_a_process`). The
//!   service user's side runs the tar it is asked to judge through
//!   [`crate::tar::probe`] ([`super::service::probe_tar`]).

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;

use super::places::{SystemPlaces, SERVICE_USER};
use super::transcript::Transcript;
use super::values::Login;

/// What a captured command gave back.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    /// The command's exit status; 128 plus the signal's number when a
    /// signal ended it.
    pub status: i32,
    /// Everything it wrote on stdout.
    pub stdout: String,
}

impl Output {
    /// A command that exited 0 with `stdout`.
    pub fn ok(stdout: impl Into<String>) -> Output {
        Output {
            status: 0,
            stdout: stdout.into(),
        }
    }

    /// A command that exited `status` with `stdout`.
    pub fn exited(status: i32, stdout: impl Into<String>) -> Output {
        Output {
            status,
            stdout: stdout.into(),
        }
    }

    /// Whether it exited 0.
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// What kind of thing a path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A folder.
    Dir,
    /// A character device (a tape drive's node is one).
    CharDevice,
    /// A block device.
    BlockDevice,
    /// A socket, a pipe, or anything else.
    Other,
}

/// What [`Host::stat`] tells about a path, links followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    /// What the path names, once any link is followed.
    pub kind: FileKind,
    /// Its owner's uid.
    pub uid: u32,
    /// Its group's gid.
    pub gid: u32,
    /// Its permission bits, the setuid, setgid and sticky bits included
    /// (`mode & 0o7777`): a 2750 folder reads `0o2750`.
    pub mode: u32,
    /// Whether the path itself is a symbolic link.
    pub symlink: bool,
}

impl FileStat {
    /// A regular file of `uid`:`gid` with `mode`.
    pub fn file(uid: u32, gid: u32, mode: u32) -> FileStat {
        FileStat {
            kind: FileKind::File,
            uid,
            gid,
            mode,
            symlink: false,
        }
    }

    /// A folder of `uid`:`gid` with `mode`.
    pub fn dir(uid: u32, gid: u32, mode: u32) -> FileStat {
        FileStat {
            kind: FileKind::Dir,
            uid,
            gid,
            mode,
            symlink: false,
        }
    }

    /// Whether it is a folder.
    pub fn is_dir(&self) -> bool {
        self.kind == FileKind::Dir
    }
}

/// An account, as [`Host::user`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// The login name.
    pub name: String,
    /// Its uid.
    pub uid: u32,
    /// Its primary group's gid.
    pub gid: u32,
    /// Its home folder.
    pub home: PathBuf,
    /// Its login shell.
    pub shell: PathBuf,
}

/// A group, as [`Host::group`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupEntry {
    /// The group's name.
    pub name: String,
    /// Its gid.
    pub gid: u32,
    /// The logins listed as its members. An account whose primary group
    /// this is need not be listed.
    pub members: Vec<String>,
}

/// Why a command could not be run. A command that ran and exited non-zero
/// is not an error here: [`Host::root`] and [`Host::service`] return its
/// status for the step to judge.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// Under `--yes` sudo runs with `-n` and never asks: it needed a
    /// password and stopped.
    #[error(
        "sudo needs a password for `{line}`, and --yes never asks for one: run `sudo -v` \
         first and then this again, or run without --yes"
    )]
    SudoNeedsPassword {
        /// The command line that was refused.
        line: String,
    },

    /// The command could not be started at all.
    #[error("cannot run `{line}`: {source}")]
    Spawn {
        /// The command line.
        line: String,
        #[source]
        source: std::io::Error,
    },

    /// The private temporary file of [`Host::root_install`] could not be
    /// written.
    #[error("cannot write the temporary file for {}: {source}", dest.display())]
    TempFile {
        /// The file that was to be installed.
        dest: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// `sudo install` ran and failed.
    #[error("`{line}` exited {status}")]
    InstallFailed {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
    },

    /// The check of [`Host::root_install_checked`] refused the file: it was
    /// not put in place, and what was at its place is as it was.
    #[error("`{line}` exited {status}, so {} was not put in place", dest.display())]
    CheckFailed {
        /// The file that was to be installed.
        dest: PathBuf,
        /// The check's command line.
        line: String,
        /// Its exit status.
        status: i32,
    },

    /// What a path is could not be told: a folder on the way to it is closed
    /// to this account, or the filesystem gave an error. Never "it is not
    /// there".
    #[error("cannot tell whether {} is there: {source}", path.display())]
    CannotTell {
        /// The path asked about.
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// [`Host::root_look`] was given a command that is not known to change
    /// nothing ([`only_looks`]): nothing was run.
    #[error("`{line}` is not one of the commands that may look at the host as root before a yes")]
    NotALook {
        /// The command line.
        line: String,
    },
}

/// The machine, as a step may use it. See the module's three promises.
pub trait Host {
    /// Whether sudo is run with `-n` (`--yes`): it then never asks for a
    /// password, and one being needed is [`HostError::SudoNeedsPassword`].
    fn non_interactive(&self) -> bool;

    /// The places this host's command lines name.
    fn places(&self) -> &SystemPlaces;

    /// Run `argv` as root: `sudo [-n] ARGV`. The line is printed first
    /// (`+ sudo ...`). `why` is the reason in a few words, for the record.
    /// Returns the exit status and stdout; stderr is the terminal's.
    ///
    /// **Never from [`Step::state`](super::Step::state)**: a dry run only
    /// prints the line, so its answer there says nothing about the host.
    /// What only root can see is asked with [`Host::root_look`].
    fn root(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError>;

    /// Look at the host as root: `sudo [-n] ARGV`, for what the calling
    /// account may not see (a sudoers file is root's, 0440; a source tree
    /// may be closed to the operator). The line is printed first, and it is
    /// run **in a dry run too** and before any yes, so `argv` is held to
    /// [`only_looks`]: anything else is [`HostError::NotALook`], with nothing
    /// run. Returns the exit status and stdout, which reach the record only
    /// when the step says them.
    fn root_look(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError>;

    /// Put a file in place as root: `content` goes to a private temporary
    /// file, then `sudo [-n] install -m MODE -o OWNER -g GROUP TMP DEST`.
    /// `mode` is the permission bits (`0o440`). A failed install is
    /// [`HostError::InstallFailed`].
    fn root_install(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
    ) -> Result<(), HostError>;

    /// [`Host::root_install`], after a check of the temporary file:
    /// `sudo [-n] CHECK TMP`, and the install only when that exits 0
    /// ([`HostError::CheckFailed`] otherwise). For a sudoers file (`CHECK` is
    /// `visudo -cf`, plan 3.4): a wrong one that is live can stop the sudo
    /// that would remove it, so it is judged before it is in place.
    fn root_install_checked(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
        check: &[&str],
    ) -> Result<(), HostError>;

    /// Run tapectl as the service user: `sudo [-n] -u tapectl -H
    /// /usr/bin/tapectl --config /etc/tapectl/config.toml ARGS`. Returns the
    /// exit status and stdout; stderr is the terminal's.
    fn service(&mut self, args: &[&str]) -> Result<Output, HostError>;

    /// [`Host::service`], with `input` on the command's stdin: for
    /// `setup-service log`, which appends its stdin to `setup.log`.
    fn service_input(&mut self, args: &[&str], input: &str) -> Result<Output, HostError>;

    /// [`Host::service`] with nothing captured: the command's stdin, stdout
    /// and stderr are the terminal's. For `init`, whose escrow secret is the
    /// terminal's alone and never a pipe's or a log's, and for the
    /// rehearsal. Returns the exit status only.
    fn service_terminal(&mut self, args: &[&str]) -> Result<i32, HostError>;

    /// Run tapectl as the operator, on the system's archive, with the
    /// terminal attached and nothing captured: `/usr/bin/tapectl --config
    /// /etc/tapectl/config.toml ARGS`. For `status` as a member of the
    /// operators' group runs it, and for `rehearse`, which is an operator's
    /// command and borrows root and the service user itself. Returns the exit
    /// status only.
    ///
    /// `new_login` is the calling account's own login when this process does
    /// not have the operators' group yet (step 1 added it a moment ago). The
    /// command is then `sudo [-n] -u LOGIN -H /usr/bin/tapectl ...`: sudo
    /// gives it the groups the account has now, as a new login would.
    fn operator_terminal(
        &mut self,
        args: &[&str],
        new_login: Option<&Login>,
    ) -> Result<i32, HostError>;

    /// Whether what [`Host::service_terminal`]'s command writes to stderr,
    /// where the escrow secret is printed, reaches a terminal: `false` when
    /// this process's stderr was sent to a file or a pipe (`2>&1 | tee`).
    fn stderr_is_terminal(&self) -> bool {
        std::io::IsTerminal::is_terminal(&std::io::stderr())
    }

    /// Run `argv` as the calling account, with no sudo, to look at the host:
    /// `findmnt -T DIR`, `lsblk -s`, `systemctl is-enabled UNIT`. Returns
    /// the exit status and stdout; stderr is dropped. **Only for a command
    /// that changes nothing**: it is not printed, and a dry run runs it too.
    fn look(&mut self, argv: &[&str]) -> Result<Output, HostError>;

    /// What `path` is, to the calling account, links followed; `None` when
    /// it is not there. No sudo. A path this account cannot reach is
    /// [`HostError::CannotTell`], never `None`: an operator whose login is
    /// not yet in `tapectl-ops` cannot see into `/etc/tapectl` (2750), and
    /// what is there is then root's to say ([`Host::root_look`]) or the
    /// service user's ([`super::state::ArchiveState`]).
    fn stat(&self, path: &Path) -> Result<Option<FileStat>, HostError>;

    /// The text of `path`, as the calling account reads it; `None` when it
    /// does not exist or may not be read ([`Host::stat`] tells which). No
    /// sudo.
    fn read(&self, path: &Path) -> Option<String>;

    /// The account named `name`, or `None`.
    fn user(&self, name: &str) -> Option<Account>;

    /// The group named `name`, or `None`.
    fn group(&self, name: &str) -> Option<GroupEntry>;

    /// Where `tool` is on the calling account's `PATH`, or `None`. (The
    /// service user's `PATH` is the service user's to report:
    /// `ArchiveState::tools`.)
    fn which(&self, tool: &str) -> Option<PathBuf>;

    /// Whether `a` and `b` are on one filesystem. Each is judged by itself
    /// when it exists and by its nearest existing ancestor when it does not,
    /// so a folder not made yet has an answer. `None` when it cannot be
    /// told: a path this account cannot reach is one.
    fn same_filesystem(&self, a: &Path, b: &Path) -> Option<bool>;

    /// Keep sudo from asking for the password again until what this returns
    /// drops: `sudo -n -v` once a minute, which runs nothing as root. For a
    /// command that may outlast sudo's own memory of the password (a rehearsal
    /// is one) and has a root command to run after it. It cannot give
    /// back a password sudo has forgotten, nor one sudo is set never to keep.
    /// A host that runs nothing has nothing to keep.
    fn keep_sudo(&mut self) -> KeptSudo {
        KeptSudo::none()
    }

    /// `argv` as root, to be run from [`crate::signal::before_exit_now`],
    /// where this host cannot be reached: `sudo -n ARGV`, never a password
    /// prompt. It says whether the command exited 0. A host that runs nothing
    /// says it did.
    fn root_at_exit(&self, _argv: &[&str]) -> Box<dyn FnOnce() -> bool + Send> {
        Box::new(|| true)
    }

    /// The line [`Host::root`] would print for `argv`, without the `+`.
    fn root_line(&self, argv: &[&str]) -> String {
        display_line(&root_argv(self.non_interactive(), argv))
    }

    /// The line [`Host::service`] would print for `args`, without the `+`.
    fn service_line(&self, args: &[&str]) -> String {
        display_line(&service_argv(self.non_interactive(), self.places(), args))
    }

    /// The line [`Host::operator_terminal`] would print, without the `+`.
    fn operator_line(&self, args: &[&str], new_login: Option<&Login>) -> String {
        display_line(&operator_argv(
            self.non_interactive(),
            self.places(),
            args,
            new_login,
        ))
    }

    /// The line [`Host::root_install`] would print, without the `+`, with
    /// [`TEMPORARY_FILE`] where the temporary file's name will be.
    fn install_line(&self, dest: &Path, mode: u32, owner: &str, group: &str) -> String {
        let mut argv = install_argv(
            self.non_interactive(),
            mode,
            owner,
            group,
            Path::new(""),
            dest,
        );
        let dest = argv.pop().unwrap_or_default();
        argv.pop();
        format!(
            "{} {TEMPORARY_FILE} {}",
            display_line(&argv),
            display_word(&dest)
        )
    }

    /// The line [`Host::root_install_checked`] would print for its check,
    /// without the `+`, with [`TEMPORARY_FILE`] as in
    /// [`Host::install_line`].
    fn check_line(&self, check: &[&str]) -> String {
        format!("{} {TEMPORARY_FILE}", self.root_line(check))
    }
}

/// How often [`Host::keep_sudo`] renews what sudo remembers: well inside the
/// five minutes that are the shortest default in use.
const SUDO_RENEWAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The renewal [`Host::keep_sudo`] started; it stops when this drops.
#[must_use = "the renewal stops when this drops"]
pub struct KeptSudo {
    stop: Option<std::sync::mpsc::Sender<()>>,
}

impl KeptSudo {
    /// Nothing is renewed.
    pub fn none() -> KeptSudo {
        KeptSudo { stop: None }
    }

    /// Call `renew` every `every` on a thread of its own, until it says it
    /// could not: a sudo that has forgotten the password is not asked again
    /// and again (each refusal is a line in the host's log).
    fn renewing(every: std::time::Duration, renew: impl Fn() -> bool + Send + 'static) -> KeptSudo {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(every)
            {
                if !renew() {
                    break;
                }
            }
        });
        KeptSudo { stop: Some(stop) }
    }
}

impl Drop for KeptSudo {
    fn drop(&mut self) {
        // The thread ends when the channel closes.
        self.stop.take();
    }
}

/// Run `argv` with none of its output shown; whether it exited 0.
fn runs_quietly(argv: &[String]) -> bool {
    command_of(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// What stands for the temporary file's name in a line shown before the
/// file exists ([`Host::install_line`]).
pub const TEMPORARY_FILE: &str = "<temporary file>";

// ── The argument lists, as pure functions ────────────────────────────────

/// `sudo`, then `-n` when sudo must never ask.
fn sudo(non_interactive: bool) -> Vec<String> {
    let mut argv = vec!["sudo".to_string()];
    if non_interactive {
        argv.push("-n".to_string());
    }
    argv
}

/// `sudo [-n] ARGV`: a command run as root.
pub fn root_argv(non_interactive: bool, argv: &[&str]) -> Vec<String> {
    let mut line = sudo(non_interactive);
    line.extend(argv.iter().map(|a| a.to_string()));
    line
}

/// `sudo [-n] -u tapectl -H /usr/bin/tapectl --config
/// /etc/tapectl/config.toml ARGS`: tapectl run as the service user, on the
/// system's archive whatever `~/.tapectl` exists (`--config` outranks it,
/// plan 3.3).
pub fn service_argv(non_interactive: bool, places: &SystemPlaces, args: &[&str]) -> Vec<String> {
    let mut line = sudo(non_interactive);
    line.extend([
        "-u".to_string(),
        SERVICE_USER.to_string(),
        "-H".to_string(),
        places.program().to_string_lossy().into_owned(),
        "--config".to_string(),
        places.config_file().to_string_lossy().into_owned(),
    ]);
    line.extend(args.iter().map(|a| a.to_string()));
    line
}

/// `/usr/bin/tapectl --config /etc/tapectl/config.toml ARGS`: tapectl run as
/// the operator, on the system's archive whatever `~/.tapectl` the operator
/// has; after `sudo [-n] -u LOGIN -H` when the calling process lacks a group
/// its account has by now ([`Host::operator_terminal`]).
pub fn operator_argv(
    non_interactive: bool,
    places: &SystemPlaces,
    args: &[&str],
    new_login: Option<&Login>,
) -> Vec<String> {
    let mut line = Vec::new();
    if let Some(login) = new_login {
        line = sudo(non_interactive);
        line.extend(["-u", login.as_str(), "-H"].map(String::from));
    }
    line.extend([
        places.program().to_string_lossy().into_owned(),
        "--config".to_string(),
        places.config_file().to_string_lossy().into_owned(),
    ]);
    line.extend(args.iter().map(|a| a.to_string()));
    line
}

/// `sudo [-n] install -m MODE -o OWNER -g GROUP TMP DEST`, the mode as four
/// octal digits (`0440`, `2750`).
pub fn install_argv(
    non_interactive: bool,
    mode: u32,
    owner: &str,
    group: &str,
    tmp: &Path,
    dest: &Path,
) -> Vec<String> {
    let mut line = sudo(non_interactive);
    line.extend([
        "install".to_string(),
        "-m".to_string(),
        format!("{mode:04o}"),
        "-o".to_string(),
        owner.to_string(),
        "-g".to_string(),
        group.to_string(),
        tmp.to_string_lossy().into_owned(),
        dest.to_string_lossy().into_owned(),
    ]);
    line
}

/// Whether tapectl run with `args` changes nothing, so that a dry run may
/// run it: `setup-service state`, `probe-dir`, `probe-device`, `probe-kit`
/// and `probe-tar` (which makes and removes a temporary file of its own), and
/// `--version`. (A public command that opens the catalog may migrate it, so
/// none is one, `status` included.)
pub fn only_reads(args: &[&str]) -> bool {
    matches!(
        args,
        ["setup-service", "state"]
            | [
                "setup-service",
                "probe-dir" | "probe-device" | "probe-tar" | "probe-kit",
                ..
            ]
            | ["--version"]
    )
}

/// What makes `find` change something or run something, or write a file.
/// `find` takes an action's whole name only, so a prefix is safe to refuse.
const FIND_ACTIONS: [&str; 5] = ["-delete", "-exec", "-ok", "-fprint", "-fls"];

/// Whether `argv`, run as root, changes nothing, so that a dry run and a
/// step's state may run it ([`Host::root_look`]): `cat`, `stat`, `ls`,
/// `getfacl` and `readlink`, and `find` with none of its actions that delete, run or write.
/// The program is named without a folder: sudo finds it on its own path.
pub fn only_looks(argv: &[&str]) -> bool {
    match argv {
        ["cat" | "stat" | "ls" | "getfacl" | "readlink", ..] => true,
        ["find", rest @ ..] => !rest
            .iter()
            .any(|word| FIND_ACTIONS.iter().any(|action| word.starts_with(action))),
        _ => false,
    }
}

/// `argv` as the root line it would be, or [`HostError::NotALook`].
fn look_argv(non_interactive: bool, argv: &[&str]) -> Result<Vec<String>, HostError> {
    let line = root_argv(non_interactive, argv);
    if only_looks(argv) {
        Ok(line)
    } else {
        Err(HostError::NotALook {
            line: display_line(&line),
        })
    }
}

/// One word as a person would type it in a shell: as it is when it holds
/// only letters, digits and `_ @ % + = : , . / -`, else in single quotes.
/// For showing a line; nothing is ever run from this text.
fn display_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// An argument list as one line a person can read and paste: the words
/// joined by spaces, each quoted when it needs it. For showing a line;
/// nothing is ever run from this text.
pub fn display_line(argv: &[String]) -> String {
    argv.iter()
        .map(|w| display_word(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a `sudo -n` that exited `status` with `stderr` stopped because a
/// password was needed. sudo has no exit status of its own for this: it
/// exits 1 and says so, `sudo: a password is required` from sudo in the C
/// locale's words, `sudo: interactive authentication is required` from
/// sudo-rs (0.2.13; the default sudo from Ubuntu 25.10 on, and one the
/// package accepts), which is what this reads. Under another locale's words
/// the run still stops, as a command that exited 1, with sudo's own line on
/// the terminal.
pub fn sudo_needs_password(status: i32, stderr: &str) -> bool {
    status == 1
        && stderr.lines().any(|line| {
            line.starts_with("sudo:")
                && [
                    "a password is required",
                    "interactive authentication is required",
                ]
                .iter()
                .any(|words| line.contains(words))
        })
}

/// The command that runs `argv`, its first word the program, without a
/// shell. `TAPECTL_HOME` is taken out of its environment: it outranks
/// `--config`, so one an operator exported, let through by a sudo
/// `env_keep` rule, would put an archive command on another archive (the
/// guarantees ledger's G19). It is dropped before sudo, as `tapectl-op`
/// drops it, and not by an `env -u` after it: the sudoers rule setup offers
/// names the program itself.
fn command_of(argv: &[String]) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).env_remove("TAPECTL_HOME");
    command
}

// ── The real host ────────────────────────────────────────────────────────

/// How much of a command's stderr is kept to tell why sudo stopped.
const STDERR_HEAD: usize = 4096;

/// The host that runs each command through sudo.
pub struct SudoHost {
    places: SystemPlaces,
    non_interactive: bool,
    dry_run: bool,
    path_var: OsString,
    transcript: Transcript,
}

impl SudoHost {
    /// A host that runs its commands for `places`. `non_interactive` is
    /// `--yes`: sudo gets `-n`. `path_var` is the calling account's `PATH`,
    /// for [`Host::which`]. Each command's line is printed and added to
    /// `transcript` before it runs.
    pub fn new(
        places: SystemPlaces,
        non_interactive: bool,
        path_var: OsString,
        transcript: Transcript,
    ) -> SudoHost {
        SudoHost {
            places,
            non_interactive,
            dry_run: false,
            path_var,
            transcript,
        }
    }

    /// The same host for `--dry-run`: [`Host::root`],
    /// [`Host::root_install`], [`Host::service_input`],
    /// [`Host::service_terminal`], [`Host::operator_terminal`], and every [`Host::service`] call that is
    /// not known to change nothing ([`only_reads`]) print their line and run
    /// nothing, and answer as a silent success. [`Host::look`] and
    /// [`Host::root_look`] run as always.
    pub fn dry_run(mut self) -> SudoHost {
        self.dry_run = true;
        self
    }

    /// Under a folder that stands in for `/` (the test seam of
    /// [`SystemPlaces::from_env`]), `name`'s line of that folder's
    /// `/etc/FILE`, in its fields: the accounts of the machine a test runs on
    /// are not that host's. The outer `None` is a real host, which asks the
    /// system, so an account of LDAP's is one.
    fn entry_under_the_root(&self, file: &str, name: &str) -> Option<Option<Vec<String>>> {
        let root = self.places.root();
        if root == Path::new("/") {
            return None;
        }
        let text = std::fs::read_to_string(root.join("etc").join(file)).unwrap_or_default();
        let entry = text
            .lines()
            .map(|line| line.split(':').map(String::from).collect::<Vec<_>>())
            .find(|fields| fields[0] == name);
        Some(entry)
    }

    /// In a dry run, print `argv`'s line as one that is not run.
    fn held_back(&self, argv: &[String]) -> bool {
        if self.dry_run {
            self.transcript
                .say(&format!("+ {}   (dry run: not run)", display_line(argv)));
        }
        self.dry_run
    }

    /// `sudo install` the file `tmp` at `dest`.
    fn install(
        &self,
        tmp: &Path,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
    ) -> Result<(), HostError> {
        let argv = install_argv(self.non_interactive, mode, owner, group, tmp, dest);
        let out = self.run(&argv, None)?;
        if !out.success() {
            return Err(HostError::InstallFailed {
                line: display_line(&argv),
                status: out.status,
            });
        }
        Ok(())
    }

    /// Print `+ line` and run `argv` with nothing captured: its stdin,
    /// stdout and stderr are the terminal's. `probe` is the same sudo with a
    /// command that prints no secret; `None` when `argv` has no sudo.
    fn on_the_terminal(&self, argv: &[String], probe: Option<&[String]>) -> Result<i32, HostError> {
        if self.held_back(argv) {
            return Ok(0);
        }
        let line = display_line(argv);
        if let Some(probe) = probe.filter(|_| self.non_interactive) {
            // Nothing of the command itself may pass through a pipe, so
            // whether sudo would stop for a password is asked first.
            if let Err(HostError::SudoNeedsPassword { .. }) = self.run(probe, None) {
                return Err(HostError::SudoNeedsPassword { line });
            }
        }
        self.transcript.say(&format!("+ {line}"));
        let status = command_of(argv)
            .status()
            .map_err(|source| HostError::Spawn { line, source })?;
        Ok(exit_code(status))
    }

    /// Print `+ line`, run `argv` with stdout captured, and give its status
    /// and stdout. stderr is the terminal's; under `-n` it also passes
    /// through here, line for line as it comes, so that a refusal for want
    /// of a password can be told from the command's own failure.
    fn run(&self, argv: &[String], input: Option<&str>) -> Result<Output, HostError> {
        let line = display_line(argv);
        self.transcript.say(&format!("+ {line}"));
        let mut command = command_of(argv);
        command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stdout(Stdio::piped())
            .stderr(if self.non_interactive {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        let spawn_error = |source| HostError::Spawn {
            line: line.clone(),
            source,
        };
        let mut child = command.spawn().map_err(spawn_error)?;
        let stdin = child.stdin.take();
        let stderr = child.stderr.take();
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let (out, err_head) = std::thread::scope(|scope| {
            let feeder = stdin.zip(input).map(|(mut pipe, text)| {
                scope.spawn(move || {
                    // A command that exits without reading its input is its
                    // own business; the pipe closes when this returns.
                    let _ = pipe.write_all(text.as_bytes());
                })
            });
            let tee = stderr.map(|pipe| scope.spawn(move || pass_stderr_through(pipe)));
            let mut out = Vec::new();
            let _ = stdout.read_to_end(&mut out);
            if let Some(feeder) = feeder {
                let _ = feeder.join();
            }
            let head = tee.and_then(|t| t.join().ok()).unwrap_or_default();
            (out, head)
        });
        let status = exit_code(child.wait().map_err(spawn_error)?);
        if self.non_interactive && sudo_needs_password(status, &err_head) {
            return Err(HostError::SudoNeedsPassword { line });
        }
        Ok(Output {
            status,
            stdout: String::from_utf8_lossy(&out).into_owned(),
        })
    }
}

/// `content` in a private temporary file: the tempfile crate makes it 0600,
/// with a name no one can guess, in the temporary folder. It is removed when
/// what this returns drops.
fn private_file(content: &str, dest: &Path) -> Result<tempfile::NamedTempFile, HostError> {
    let temp_error = |source| HostError::TempFile {
        dest: dest.to_path_buf(),
        source,
    };
    let mut tmp = tempfile::NamedTempFile::new().map_err(temp_error)?;
    tmp.write_all(content.as_bytes()).map_err(temp_error)?;
    tmp.flush().map_err(temp_error)?;
    Ok(tmp)
}

/// Copy a command's stderr to this process's as it comes, and give back its
/// first [`STDERR_HEAD`] bytes.
fn pass_stderr_through(mut pipe: impl Read) -> String {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = std::io::stderr().write_all(&chunk[..n]);
                let room = STDERR_HEAD.saturating_sub(head.len());
                head.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// A finished command's status: its exit code, or 128 plus the signal that
/// ended it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Whether `error`, from asking what a path is, says that nothing is there
/// (a part of the path is missing, or is a file where a folder should be).
fn is_not_there(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// The filesystem `path` is on: its own device when it exists, else its
/// nearest existing ancestor's. `None` when a part of it is there and cannot
/// be reached: a filesystem may be mounted below a folder this account cannot
/// enter, so an ancestor's answer would be a guess.
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    for part in path.ancestors() {
        match std::fs::metadata(part) {
            Ok(meta) => return Some(meta.dev()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

impl Host for SudoHost {
    fn non_interactive(&self) -> bool {
        self.non_interactive
    }

    fn places(&self) -> &SystemPlaces {
        &self.places
    }

    fn root(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError> {
        let argv = root_argv(self.non_interactive, argv);
        if self.held_back(&argv) {
            return Ok(Output::default());
        }
        let out = self.run(&argv, None);
        if !why.is_empty() {
            self.transcript.note(&format!("  ({why})"));
        }
        out
    }

    fn root_look(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError> {
        let argv = look_argv(self.non_interactive, argv)?;
        let out = self.run(&argv, None);
        if !why.is_empty() {
            self.transcript.note(&format!("  ({why})"));
        }
        out
    }

    fn root_install(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
    ) -> Result<(), HostError> {
        if self.dry_run {
            let line = self.install_line(dest, mode, owner, group);
            self.transcript
                .say(&format!("+ {line}   (dry run: not run)"));
            return Ok(());
        }
        let tmp = private_file(content, dest)?;
        self.install(tmp.path(), dest, mode, owner, group)
    }

    fn root_install_checked(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
        check: &[&str],
    ) -> Result<(), HostError> {
        if self.dry_run {
            let line = self.check_line(check);
            self.transcript
                .say(&format!("+ {line}   (dry run: not run)"));
            return self.root_install(content, dest, mode, owner, group);
        }
        let tmp = private_file(content, dest)?;
        let mut argv = root_argv(self.non_interactive, check);
        argv.push(tmp.path().to_string_lossy().into_owned());
        let out = self.run(&argv, None)?;
        if !out.success() {
            return Err(HostError::CheckFailed {
                dest: dest.to_path_buf(),
                line: display_line(&argv),
                status: out.status,
            });
        }
        self.install(tmp.path(), dest, mode, owner, group)
    }

    fn service(&mut self, args: &[&str]) -> Result<Output, HostError> {
        let argv = service_argv(self.non_interactive, &self.places, args);
        if !only_reads(args) && self.held_back(&argv) {
            return Ok(Output::default());
        }
        self.run(&argv, None)
    }

    fn service_input(&mut self, args: &[&str], input: &str) -> Result<Output, HostError> {
        let argv = service_argv(self.non_interactive, &self.places, args);
        if self.held_back(&argv) {
            return Ok(Output::default());
        }
        self.run(&argv, Some(input))
    }

    fn service_terminal(&mut self, args: &[&str]) -> Result<i32, HostError> {
        let argv = service_argv(self.non_interactive, &self.places, args);
        let probe = service_argv(true, &self.places, &["--version"]);
        self.on_the_terminal(&argv, Some(&probe))
    }

    fn operator_terminal(
        &mut self,
        args: &[&str],
        new_login: Option<&Login>,
    ) -> Result<i32, HostError> {
        let argv = operator_argv(self.non_interactive, &self.places, args, new_login);
        let probe = new_login.map(|_| operator_argv(true, &self.places, &["--version"], new_login));
        self.on_the_terminal(&argv, probe.as_deref())
    }

    fn keep_sudo(&mut self) -> KeptSudo {
        if self.dry_run {
            return KeptSudo::none();
        }
        let renew = root_argv(true, &["-v"]);
        KeptSudo::renewing(SUDO_RENEWAL, move || runs_quietly(&renew))
    }

    fn root_at_exit(&self, argv: &[&str]) -> Box<dyn FnOnce() -> bool + Send> {
        let argv = root_argv(true, argv);
        let dry_run = self.dry_run;
        Box::new(move || dry_run || runs_quietly(&argv))
    }

    fn look(&mut self, argv: &[&str]) -> Result<Output, HostError> {
        let argv = words(argv);
        let out = command_of(&argv)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|source| HostError::Spawn {
                line: display_line(&argv),
                source,
            })?;
        Ok(Output {
            status: exit_code(out.status),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        })
    }

    fn stat(&self, path: &Path) -> Result<Option<FileStat>, HostError> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if is_not_there(&e) => return Ok(None),
            Err(source) => {
                return Err(HostError::CannotTell {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_dir() {
            FileKind::Dir
        } else if file_type.is_file() {
            FileKind::File
        } else if file_type.is_char_device() {
            FileKind::CharDevice
        } else if file_type.is_block_device() {
            FileKind::BlockDevice
        } else {
            FileKind::Other
        };
        Ok(Some(FileStat {
            kind,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o7777,
            symlink: std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()),
        }))
    }

    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn user(&self, name: &str) -> Option<Account> {
        if let Some(entry) = self.entry_under_the_root("passwd", name) {
            let [name, _, uid, gid, _, home, shell] = entry?.try_into().ok()?;
            return Some(Account {
                name,
                uid: uid.parse().ok()?,
                gid: gid.parse().ok()?,
                home: home.into(),
                shell: shell.into(),
            });
        }
        let user = nix::unistd::User::from_name(name).ok().flatten()?;
        Some(Account {
            name: user.name,
            uid: user.uid.as_raw(),
            gid: user.gid.as_raw(),
            home: user.dir,
            shell: user.shell,
        })
    }

    fn group(&self, name: &str) -> Option<GroupEntry> {
        if let Some(entry) = self.entry_under_the_root("group", name) {
            let [name, _, gid, members] = entry?.try_into().ok()?;
            return Some(GroupEntry {
                name,
                gid: gid.parse().ok()?,
                members: members
                    .split(',')
                    .filter(|m| !m.is_empty())
                    .map(String::from)
                    .collect(),
            });
        }
        let group = nix::unistd::Group::from_name(name).ok().flatten()?;
        Some(GroupEntry {
            name: group.name,
            gid: group.gid.as_raw(),
            members: group.mem,
        })
    }

    fn which(&self, tool: &str) -> Option<PathBuf> {
        crate::crypto::heir_age::find_on_path(tool, Some(&self.path_var))
    }

    fn same_filesystem(&self, a: &Path, b: &Path) -> Option<bool> {
        Some(device_of(a)? == device_of(b)?)
    }
}

// ── The fake ─────────────────────────────────────────────────────────────

/// One call a [`FakeHost`] recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// [`Host::root`].
    Root {
        /// The command, without `sudo`.
        argv: Vec<String>,
        /// The reason the step gave.
        why: String,
    },
    /// [`Host::root_look`].
    RootLook {
        /// The command, without `sudo`.
        argv: Vec<String>,
        /// The reason the step gave.
        why: String,
    },
    /// The check of [`Host::root_install_checked`]; when it passes, a
    /// [`Call::RootInstall`] follows.
    InstallCheck {
        /// The command, without `sudo` and the temporary file.
        check: Vec<String>,
        /// The file it is a check for.
        dest: PathBuf,
    },
    /// [`Host::root_install`].
    RootInstall {
        /// The file's whole text.
        content: String,
        /// Where it was put.
        dest: PathBuf,
        /// Its permission bits.
        mode: u32,
        /// Its owner.
        owner: String,
        /// Its group.
        group: String,
    },
    /// [`Host::service`].
    Service {
        /// tapectl's arguments, after `--config FILE`.
        args: Vec<String>,
    },
    /// [`Host::service_input`].
    ServiceInput {
        /// tapectl's arguments, after `--config FILE`.
        args: Vec<String>,
        /// What was put on its stdin.
        input: String,
    },
    /// [`Host::service_terminal`].
    ServiceTerminal {
        /// tapectl's arguments, after `--config FILE`.
        args: Vec<String>,
    },
    /// [`Host::operator_terminal`].
    OperatorTerminal {
        /// tapectl's arguments, after `--config FILE`.
        args: Vec<String>,
        /// The login whose groups sudo reads again, when it was given.
        new_login: Option<Login>,
    },
    /// [`Host::look`].
    Look {
        /// The command.
        argv: Vec<String>,
    },
}

/// A file a [`FakeHost`] was asked to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledFile {
    /// Its whole text.
    pub content: String,
    /// Its permission bits.
    pub mode: u32,
    /// Its owner.
    pub owner: String,
    /// Its group.
    pub group: String,
}

/// The answers scripted for one argument list: given in order, the last one
/// again for every call after it.
type Answers<T> = BTreeMap<Vec<String>, VecDeque<T>>;

fn next_answer<T: Clone>(answers: &mut Answers<T>, key: &[String]) -> Option<T> {
    let queue = answers.get_mut(key)?;
    if queue.len() > 1 {
        queue.pop_front()
    } else {
        queue.front().cloned()
    }
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// The host of a test: it runs nothing.
///
/// - Every [`Host::root`], [`Host::root_look`], [`Host::root_install`],
///   [`Host::service`], [`Host::service_input`] and
///   [`Host::service_terminal`] call is recorded, in order ([`FakeHost::calls`], and as command lines,
///   [`FakeHost::lines`]), so a test can hold a step to its exact lines.
/// - `root`, `root_look` and `service` answer from a table the test
///   scripted, keyed by the argument list ([`FakeHost::script_root`],
///   [`FakeHost::script_root_look`], [`FakeHost::script_service`]). **A call
///   that was not scripted panics, naming the call**: a test fails loudly on a command it did not expect.
/// - `look` answers the same way from [`FakeHost::script_look`], and is
///   recorded too.
/// - `service_input`, `service_terminal` and `operator_terminal` exit 0
///   unless scripted otherwise, and are recorded too.
/// - `root_install` puts the file in the fake's own file map: it is then
///   there for [`Host::read`] and [`Host::stat`], and in
///   [`FakeHost::installed`]. `root_install_checked` records its check
///   first, which passes unless [`FakeHost::fail_install_check`] was called.
/// - `stat`, `read`, `user`, `group`, `which` and `same_filesystem` answer
///   from maps the test fills (`with_*`); what was not put there is absent.
pub struct FakeHost {
    places: SystemPlaces,
    non_interactive: bool,
    password_needed: bool,
    transcript: Transcript,
    calls: Vec<Call>,
    root_answers: Answers<Output>,
    root_look_answers: Answers<Output>,
    root_effects: BTreeMap<Vec<String>, Vec<(PathBuf, FileStat)>>,
    service_answers: Answers<Output>,
    look_answers: Answers<Output>,
    input_answers: Answers<Output>,
    terminal_answers: Answers<i32>,
    operator_answers: Answers<i32>,
    installed: BTreeMap<PathBuf, InstalledFile>,
    failing_checks: BTreeMap<PathBuf, i32>,
    stats: BTreeMap<PathBuf, FileStat>,
    files: BTreeMap<PathBuf, String>,
    users: BTreeMap<String, Account>,
    groups: BTreeMap<String, GroupEntry>,
    tools: BTreeMap<String, PathBuf>,
    mounts: BTreeMap<PathBuf, u64>,
    closed: Vec<PathBuf>,
    stderr_redirected: bool,
}

impl FakeHost {
    /// An empty host for `places`: no file, no account, nothing scripted.
    pub fn new(places: SystemPlaces) -> FakeHost {
        FakeHost {
            places,
            non_interactive: false,
            password_needed: false,
            transcript: Transcript::new(),
            calls: Vec::new(),
            root_answers: Answers::new(),
            root_look_answers: Answers::new(),
            root_effects: BTreeMap::new(),
            service_answers: Answers::new(),
            look_answers: Answers::new(),
            input_answers: Answers::new(),
            terminal_answers: Answers::new(),
            operator_answers: Answers::new(),
            installed: BTreeMap::new(),
            failing_checks: BTreeMap::new(),
            stats: BTreeMap::new(),
            files: BTreeMap::new(),
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            tools: BTreeMap::new(),
            mounts: BTreeMap::new(),
            closed: Vec::new(),
            stderr_redirected: false,
        }
    }

    /// Behave as a run whose stderr is a file or a pipe, not a terminal.
    pub fn redirect_stderr(&mut self) {
        self.stderr_redirected = true;
    }

    /// Behave as under `--yes`: the lines carry `sudo -n`.
    pub fn set_non_interactive(&mut self, non_interactive: bool) {
        self.non_interactive = non_interactive;
    }

    /// Make every command stop as sudo does when it needs a password under
    /// `-n`: [`HostError::SudoNeedsPassword`]. The call is still recorded.
    pub fn set_password_needed(&mut self, needed: bool) {
        self.password_needed = needed;
    }

    /// Add each command's `+ line` to `transcript` (not printed), as the
    /// real host does, so a test can read a run's record.
    pub fn set_transcript(&mut self, transcript: Transcript) {
        self.transcript = transcript;
    }

    /// Answer `root(argv, _)` with `output`. Several answers for one `argv`
    /// are given in the order scripted; the last one repeats.
    pub fn script_root(&mut self, argv: &[&str], output: Output) {
        self.root_answers
            .entry(words(argv))
            .or_default()
            .push_back(output);
    }

    /// Once `root(argv, _)` has run and exited 0, `path` is as `stat`
    /// describes it: what a `chown`, a `mkdir` or an `install -d` leaves.
    pub fn root_makes(&mut self, argv: &[&str], path: impl Into<PathBuf>, stat: FileStat) {
        self.root_effects
            .entry(words(argv))
            .or_default()
            .push((path.into(), stat));
    }

    /// Answer `root_look(argv, _)` with `output`, in the order scripted; the
    /// last one repeats.
    pub fn script_root_look(&mut self, argv: &[&str], output: Output) {
        self.root_look_answers
            .entry(words(argv))
            .or_default()
            .push_back(output);
    }

    /// Make the check of a `root_install_checked` to `dest` exit `status`.
    pub fn fail_install_check(&mut self, dest: impl Into<PathBuf>, status: i32) {
        self.failing_checks.insert(dest.into(), status);
    }

    /// Answer `service(args)` with `output`. Several answers for one `args`
    /// are given in the order scripted; the last one repeats.
    pub fn script_service(&mut self, args: &[&str], output: Output) {
        self.service_answers
            .entry(words(args))
            .or_default()
            .push_back(output);
    }

    /// Drop every answer scripted for `service(args)`: the host changed.
    pub fn forget_service(&mut self, args: &[&str]) {
        self.service_answers.remove(&words(args));
    }

    /// Answer `look(argv)` with `output`, in the order scripted; the last
    /// one repeats.
    pub fn script_look(&mut self, argv: &[&str], output: Output) {
        self.look_answers
            .entry(words(argv))
            .or_default()
            .push_back(output);
    }

    /// Answer `service_input(args, _)` with `output` in place of a silent
    /// exit 0.
    pub fn script_service_input(&mut self, args: &[&str], output: Output) {
        self.input_answers
            .entry(words(args))
            .or_default()
            .push_back(output);
    }

    /// Make `service_terminal(args)` exit `status` in place of 0.
    pub fn script_service_terminal(&mut self, args: &[&str], status: i32) {
        self.terminal_answers
            .entry(words(args))
            .or_default()
            .push_back(status);
    }

    /// Make `operator_terminal(args, _)` exit `status` in place of 0.
    pub fn script_operator_terminal(&mut self, args: &[&str], status: i32) {
        self.operator_answers
            .entry(words(args))
            .or_default()
            .push_back(status);
    }

    /// Make `path` exist, as `stat` describes it.
    pub fn with_stat(&mut self, path: impl Into<PathBuf>, stat: FileStat) {
        self.stats.insert(path.into(), stat);
    }

    /// Make `path` a readable file holding `content`; when nothing was said
    /// of it yet it is root's, 0644.
    pub fn with_file(&mut self, path: impl Into<PathBuf>, content: impl Into<String>) {
        let path = path.into();
        self.stats
            .entry(path.clone())
            .or_insert_with(|| FileStat::file(0, 0, 0o644));
        self.files.insert(path, content.into());
    }

    /// Close the folder `dir` to the calling account: what is below it can be
    /// neither read nor told to be there ([`HostError::CannotTell`]). The
    /// folder itself still has its [`Host::stat`].
    pub fn close_dir(&mut self, dir: impl Into<PathBuf>) {
        self.closed.push(dir.into());
    }

    /// Take `path` away: neither [`Host::stat`] nor [`Host::read`] finds it.
    pub fn remove(&mut self, path: &Path) {
        self.stats.remove(path);
        self.files.remove(path);
        self.installed.remove(path);
    }

    /// Make the account `account` exist.
    pub fn with_user(&mut self, account: Account) {
        self.users.insert(account.name.clone(), account);
    }

    /// Make the group `group` exist.
    pub fn with_group(&mut self, group: GroupEntry) {
        self.groups.insert(group.name.clone(), group);
    }

    /// Put `tool` on the calling account's `PATH`, at `path`.
    pub fn with_tool(&mut self, tool: &str, path: impl Into<PathBuf>) {
        self.tools.insert(tool.to_string(), path.into());
    }

    /// Mount filesystem number `filesystem` at `path`. A path is on the
    /// filesystem of the deepest mount above it, as on a host.
    pub fn with_mount(&mut self, path: impl Into<PathBuf>, filesystem: u64) {
        self.mounts.insert(path.into(), filesystem);
    }

    /// Every command call so far, in order.
    pub fn calls(&self) -> &[Call] {
        &self.calls
    }

    /// Every command call so far as the line the real host would print,
    /// without the `+`, in order.
    pub fn lines(&self) -> Vec<String> {
        self.calls.iter().map(|call| self.line_of(call)).collect()
    }

    /// The files [`Host::root_install`] was asked to put in place.
    pub fn installed(&self) -> &BTreeMap<PathBuf, InstalledFile> {
        &self.installed
    }

    fn line_of(&self, call: &Call) -> String {
        fn strs(words: &[String]) -> Vec<&str> {
            words.iter().map(String::as_str).collect()
        }
        match call {
            Call::Root { argv, .. } | Call::RootLook { argv, .. } => self.root_line(&strs(argv)),
            Call::InstallCheck { check, .. } => self.check_line(&strs(check)),
            Call::RootInstall {
                dest,
                mode,
                owner,
                group,
                ..
            } => self.install_line(dest, *mode, owner, group),
            Call::Service { args }
            | Call::ServiceInput { args, .. }
            | Call::ServiceTerminal { args } => self.service_line(&strs(args)),
            Call::OperatorTerminal { args, new_login } => {
                self.operator_line(&strs(args), new_login.as_ref())
            }
            Call::Look { argv } => display_line(argv),
        }
    }

    /// Record `call`, note its line, and stop it when the fake was told a
    /// password is needed.
    fn record(&mut self, call: Call) -> Result<(), HostError> {
        let line = self.line_of(&call);
        self.transcript.note(&format!("+ {line}"));
        let no_sudo = matches!(
            call,
            Call::OperatorTerminal {
                new_login: None,
                ..
            }
        );
        self.calls.push(call);
        if self.password_needed && !no_sudo {
            return Err(HostError::SudoNeedsPassword { line });
        }
        Ok(())
    }

    fn is_closed(&self, path: &Path) -> bool {
        self.closed
            .iter()
            .any(|dir| path != dir && path.starts_with(dir))
    }

    fn filesystem_of(&self, path: &Path) -> Option<u64> {
        path.ancestors().find_map(|p| self.mounts.get(p).copied())
    }
}

impl Host for FakeHost {
    fn non_interactive(&self) -> bool {
        self.non_interactive
    }

    fn stderr_is_terminal(&self) -> bool {
        !self.stderr_redirected
    }

    fn places(&self) -> &SystemPlaces {
        &self.places
    }

    fn root(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError> {
        self.record(Call::Root {
            argv: words(argv),
            why: why.to_string(),
        })?;
        match next_answer(&mut self.root_answers, &words(argv)) {
            Some(output) => {
                if output.success() {
                    let made = self.root_effects.get(&words(argv));
                    self.stats.extend(made.into_iter().flatten().cloned());
                }
                Ok(output)
            }
            None => panic!(
                "FakeHost: a root command the test did not script: `{}` (script it with \
                 script_root)",
                self.root_line(argv)
            ),
        }
    }

    fn root_look(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError> {
        look_argv(self.non_interactive, argv)?;
        self.record(Call::RootLook {
            argv: words(argv),
            why: why.to_string(),
        })?;
        match next_answer(&mut self.root_look_answers, &words(argv)) {
            Some(output) => Ok(output),
            None => panic!(
                "FakeHost: a look as root the test did not script: `{}` (script it with \
                 script_root_look)",
                self.root_line(argv)
            ),
        }
    }

    fn root_install(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
    ) -> Result<(), HostError> {
        self.record(Call::RootInstall {
            content: content.to_string(),
            dest: dest.to_path_buf(),
            mode,
            owner: owner.to_string(),
            group: group.to_string(),
        })?;
        let uid = self.users.get(owner).map_or(0, |u| u.uid);
        let gid = self.groups.get(group).map_or(0, |g| g.gid);
        self.stats
            .insert(dest.to_path_buf(), FileStat::file(uid, gid, mode));
        self.files.insert(dest.to_path_buf(), content.to_string());
        self.installed.insert(
            dest.to_path_buf(),
            InstalledFile {
                content: content.to_string(),
                mode,
                owner: owner.to_string(),
                group: group.to_string(),
            },
        );
        Ok(())
    }

    fn root_install_checked(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
        check: &[&str],
    ) -> Result<(), HostError> {
        self.record(Call::InstallCheck {
            check: words(check),
            dest: dest.to_path_buf(),
        })?;
        if let Some(status) = self.failing_checks.get(dest) {
            return Err(HostError::CheckFailed {
                dest: dest.to_path_buf(),
                line: self.check_line(check),
                status: *status,
            });
        }
        self.root_install(content, dest, mode, owner, group)
    }

    fn service(&mut self, args: &[&str]) -> Result<Output, HostError> {
        self.record(Call::Service { args: words(args) })?;
        match next_answer(&mut self.service_answers, &words(args)) {
            Some(output) => Ok(output),
            None => panic!(
                "FakeHost: a service command the test did not script: `{}` (script it with \
                 script_service)",
                self.service_line(args)
            ),
        }
    }

    fn service_input(&mut self, args: &[&str], input: &str) -> Result<Output, HostError> {
        self.record(Call::ServiceInput {
            args: words(args),
            input: input.to_string(),
        })?;
        Ok(next_answer(&mut self.input_answers, &words(args)).unwrap_or_default())
    }

    fn service_terminal(&mut self, args: &[&str]) -> Result<i32, HostError> {
        self.record(Call::ServiceTerminal { args: words(args) })?;
        Ok(next_answer(&mut self.terminal_answers, &words(args)).unwrap_or(0))
    }

    fn operator_terminal(
        &mut self,
        args: &[&str],
        new_login: Option<&Login>,
    ) -> Result<i32, HostError> {
        self.record(Call::OperatorTerminal {
            args: words(args),
            new_login: new_login.cloned(),
        })?;
        Ok(next_answer(&mut self.operator_answers, &words(args)).unwrap_or(0))
    }

    fn look(&mut self, argv: &[&str]) -> Result<Output, HostError> {
        // Not in the transcript, and no sudo to need a password.
        self.calls.push(Call::Look { argv: words(argv) });
        match next_answer(&mut self.look_answers, &words(argv)) {
            Some(output) => Ok(output),
            None => panic!(
                "FakeHost: a look the test did not script: `{}` (script it with script_look)",
                display_line(&words(argv))
            ),
        }
    }

    fn stat(&self, path: &Path) -> Result<Option<FileStat>, HostError> {
        if self.is_closed(path) {
            return Err(HostError::CannotTell {
                path: path.to_path_buf(),
                source: std::io::ErrorKind::PermissionDenied.into(),
            });
        }
        Ok(self.stats.get(path).cloned())
    }

    fn read(&self, path: &Path) -> Option<String> {
        if self.is_closed(path) {
            return None;
        }
        self.files.get(path).cloned()
    }

    fn user(&self, name: &str) -> Option<Account> {
        self.users.get(name).cloned()
    }

    fn group(&self, name: &str) -> Option<GroupEntry> {
        self.groups.get(name).cloned()
    }

    fn which(&self, tool: &str) -> Option<PathBuf> {
        self.tools.get(tool).cloned()
    }

    fn same_filesystem(&self, a: &Path, b: &Path) -> Option<bool> {
        if self.is_closed(a) || self.is_closed(b) {
            return None;
        }
        Some(self.filesystem_of(a)? == self.filesystem_of(b)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renewal_goes_on_until_it_is_dropped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let times = Arc::new(AtomicUsize::new(0));
        let counted = times.clone();
        let kept = KeptSudo::renewing(std::time::Duration::from_millis(5), move || {
            counted.fetch_add(1, Ordering::SeqCst);
            true
        });
        let started = std::time::Instant::now();
        while times.load(Ordering::SeqCst) < 2 {
            assert!(started.elapsed().as_secs() < 30, "never renewed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(kept);
        // One may be under way as it drops; the thread's own handle on the
        // counter goes when it ends.
        while Arc::strong_count(&times) > 1 {
            assert!(started.elapsed().as_secs() < 30, "never stopped");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // One that failed is the last.
        let refused = times.clone();
        let _kept = KeptSudo::renewing(std::time::Duration::from_millis(5), move || {
            refused.fetch_add(100, Ordering::SeqCst);
            false
        });
        while Arc::strong_count(&times) > 1 {
            assert!(started.elapsed().as_secs() < 30, "never stopped");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(times.load(Ordering::SeqCst) / 100, 1);
    }

    fn host_places() -> SystemPlaces {
        SystemPlaces::host()
    }

    #[test]
    fn a_root_command_is_sudo_then_the_words() {
        assert_eq!(
            root_argv(false, &["usermod", "-aG", "tapectl-ops", "mikmorg"]),
            ["sudo", "usermod", "-aG", "tapectl-ops", "mikmorg"]
        );
        assert_eq!(
            root_argv(true, &["systemctl", "daemon-reload"]),
            ["sudo", "-n", "systemctl", "daemon-reload"]
        );
    }

    #[test]
    fn a_service_command_is_tapectl_as_the_service_user_on_the_system_config() {
        assert_eq!(
            service_argv(false, &host_places(), &["setup-service", "state"]),
            [
                "sudo",
                "-u",
                "tapectl",
                "-H",
                "/usr/bin/tapectl",
                "--config",
                "/etc/tapectl/config.toml",
                "setup-service",
                "state"
            ]
        );
        assert_eq!(
            service_argv(true, &host_places(), &["status"]),
            [
                "sudo",
                "-n",
                "-u",
                "tapectl",
                "-H",
                "/usr/bin/tapectl",
                "--config",
                "/etc/tapectl/config.toml",
                "status"
            ]
        );
        // Under a stand-in root, the program and the config are the
        // stand-in's.
        let under = SystemPlaces::under("/tmp/r");
        assert_eq!(
            service_argv(false, &under, &["status"])[4..7],
            [
                "/tmp/r/usr/bin/tapectl",
                "--config",
                "/tmp/r/etc/tapectl/config.toml"
            ]
        );
    }

    #[test]
    fn an_install_names_mode_owner_group_the_temporary_file_and_the_place() {
        assert_eq!(
            install_argv(
                false,
                0o440,
                "root",
                "root",
                Path::new("/tmp/.tmpAbC"),
                Path::new("/etc/sudoers.d/tapectl-ops")
            ),
            [
                "sudo",
                "install",
                "-m",
                "0440",
                "-o",
                "root",
                "-g",
                "root",
                "/tmp/.tmpAbC",
                "/etc/sudoers.d/tapectl-ops"
            ]
        );
        let line = install_argv(
            true,
            0o2750,
            "tapectl",
            "tapectl-ops",
            Path::new("/tmp/t"),
            Path::new("/d"),
        );
        assert_eq!(line[..4], ["sudo", "-n", "install", "-m"]);
        assert_eq!(line[4], "2750");
        assert_eq!(
            install_argv(
                false,
                0o644,
                "root",
                "root",
                Path::new("/t"),
                Path::new("/d")
            )[3],
            "0644"
        );
    }

    #[test]
    fn a_line_is_shown_as_a_person_would_type_it() {
        let line = |words: &[&str]| display_line(&super::words(words));
        assert_eq!(
            line(&["sudo", "usermod", "-aG", "tapectl-ops", "mikmorg"]),
            "sudo usermod -aG tapectl-ops mikmorg"
        );
        assert_eq!(
            line(&["sudo", "setfacl", "-m", "u:tapectl:x", "/srv/my photos"]),
            "sudo setfacl -m u:tapectl:x '/srv/my photos'"
        );
        assert_eq!(line(&["echo", "it's", ""]), "echo 'it'\\''s' ''");
        assert_eq!(line(&["a;b", "$HOME", "x=1"]), "'a;b' '$HOME' x=1");
    }

    #[test]
    fn sudo_stopping_for_a_password_is_told_from_a_command_that_failed() {
        assert!(sudo_needs_password(1, "sudo: a password is required\n"));
        assert!(sudo_needs_password(
            1,
            "some notice\nsudo: a password is required\n"
        ));
        // sudo-rs's words for it.
        let rs = "sudo: interactive authentication is required\n";
        assert!(sudo_needs_password(1, rs));
        assert!(!sudo_needs_password(0, rs));
        assert!(!sudo_needs_password(
            1,
            "polkit: interactive authentication is required\n"
        ));
        assert!(!sudo_needs_password(1, "sudo: user 'tapectl' not found\n"));
        // The neighbours: the same words from a command that ran, another
        // status, and another failure of sudo's.
        assert!(!sudo_needs_password(0, "sudo: a password is required\n"));
        assert!(!sudo_needs_password(2, "sudo: a password is required\n"));
        assert!(!sudo_needs_password(1, "tapectl: a password is required\n"));
        assert!(!sudo_needs_password(1, "sudo: unknown user tapectl\n"));
        assert!(!sudo_needs_password(1, ""));
    }

    #[test]
    fn stderr_passes_through_and_its_head_is_kept() {
        let long = "x".repeat(STDERR_HEAD + 500);
        let head = pass_stderr_through(std::io::Cursor::new(long.into_bytes()));
        assert_eq!(head.len(), STDERR_HEAD);
        assert_eq!(pass_stderr_through(std::io::Cursor::new(Vec::new())), "");
    }

    #[test]
    fn the_real_host_shows_its_lines_without_running_them() {
        let transcript = Transcript::new();
        let host = SudoHost::new(host_places(), true, OsString::new(), transcript.clone());
        assert!(host.non_interactive());
        assert_eq!(
            host.root_line(&["visudo", "-cf", "/etc/sudoers.d/tapectl-ops"]),
            "sudo -n visudo -cf /etc/sudoers.d/tapectl-ops"
        );
        assert_eq!(
            host.service_line(&["init", "--operator", "mik morg"]),
            "sudo -n -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml init \
             --operator 'mik morg'"
        );
        assert_eq!(
            host.install_line(Path::new("/etc/default/tapectl"), 0o644, "root", "root"),
            "sudo -n install -m 0644 -o root -g root <temporary file> /etc/default/tapectl"
        );
        assert!(
            transcript.lines().is_empty(),
            "nothing ran, nothing was said"
        );
    }

    #[test]
    fn the_real_host_reads_the_calling_accounts_own_view() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host = SudoHost::new(
            SystemPlaces::under(tmp.path()),
            false,
            OsString::from(tmp.path()),
            Transcript::new(),
        );
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("f");
        std::fs::write(&file, "text\n").unwrap();
        std::os::unix::fs::symlink(&file, dir.join("link")).unwrap();
        let tool = tmp.path().join("mt");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o2750))
            .unwrap();

        let d = host.stat(&dir).unwrap().unwrap();
        assert_eq!((d.kind, d.mode, d.symlink), (FileKind::Dir, 0o2750, false));
        assert_eq!(d.uid, nix::unistd::geteuid().as_raw());
        let f = host.stat(&file).unwrap().unwrap();
        assert_eq!((f.kind, f.symlink), (FileKind::File, false));
        let l = host.stat(&dir.join("link")).unwrap().unwrap();
        assert_eq!((l.kind, l.symlink), (FileKind::File, true));
        assert_eq!(host.stat(&dir.join("absent")).unwrap(), None);
        assert_eq!(host.stat(&file.join("below")).unwrap(), None);
        assert_eq!(host.read(&file).as_deref(), Some("text\n"));
        assert_eq!(host.read(&dir.join("absent")), None);
        assert_eq!(host.which("mt"), Some(tool));
        assert_eq!(host.which("no-such-tool-here"), None);
        // A folder not made yet is judged by its nearest existing ancestor.
        assert_eq!(
            host.same_filesystem(&dir, &tmp.path().join("not/made/yet")),
            Some(true)
        );
        // Under a folder that stands in for `/`, that folder's accounts.
        assert_eq!((host.user("root"), host.group("root")), (None, None));
        let etc = tmp.path().join("etc");
        std::fs::create_dir(&etc).unwrap();
        let root = "root:x:7:8:the root:/r:/bin/sh\n";
        std::fs::write(etc.join("passwd"), format!("rooted:x:1:1::/:/x\n{root}")).unwrap();
        std::fs::write(etc.join("group"), "root:x:8:a,b\nnone:x:9:\n").unwrap();
        let found = host.user("root").unwrap();
        assert_eq!((found.uid, found.gid, found.home), (7, 8, "/r".into()));
        assert_eq!(host.group("root").unwrap().members, ["a", "b"]);
        assert!(host.group("none").unwrap().members.is_empty());
        // On a host, the system's.
        let host = SudoHost::new(host_places(), false, OsString::new(), Transcript::new());
        assert_eq!(host.user("root").unwrap().uid, 0);
        assert_eq!(host.user("no-such-account-tapectl-test"), None);
        assert_eq!(host.group("no-such-group-tapectl-test"), None);
        if let Ok(Some(me)) = nix::unistd::User::from_uid(nix::unistd::geteuid()) {
            assert_eq!(host.user(&me.name).unwrap().uid, me.uid.as_raw());
        }
    }

    fn fake() -> FakeHost {
        FakeHost::new(host_places())
    }

    #[test]
    fn the_fake_records_every_call_in_order_and_answers_from_its_script() {
        let mut host = fake();
        host.script_root(
            &["usermod", "-aG", "tapectl-ops", "mikmorg"],
            Output::ok(""),
        );
        host.script_service(&["setup-service", "state"], Output::ok("{}"));
        host.script_service(&["status"], Output::exited(2, "not initialized\n"));

        assert_eq!(
            host.root(
                &["usermod", "-aG", "tapectl-ops", "mikmorg"],
                "join the group"
            )
            .unwrap(),
            Output::ok("")
        );
        assert_eq!(
            host.service(&["setup-service", "state"]).unwrap().stdout,
            "{}"
        );
        let status = host.service(&["status"]).unwrap();
        assert_eq!((status.status, status.success()), (2, false));
        assert_eq!(
            host.service_input(&["setup-service", "log"], "what was said\n")
                .unwrap(),
            Output::ok("")
        );
        assert_eq!(host.service_terminal(&["init"]).unwrap(), 0);

        assert_eq!(
            host.calls(),
            [
                Call::Root {
                    argv: words(&["usermod", "-aG", "tapectl-ops", "mikmorg"]),
                    why: "join the group".into()
                },
                Call::Service {
                    args: words(&["setup-service", "state"])
                },
                Call::Service {
                    args: words(&["status"])
                },
                Call::ServiceInput {
                    args: words(&["setup-service", "log"]),
                    input: "what was said\n".into()
                },
                Call::ServiceTerminal {
                    args: words(&["init"])
                },
            ]
        );
        assert_eq!(
            host.lines(),
            [
                "sudo usermod -aG tapectl-ops mikmorg",
                "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml \
                 setup-service state",
                "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml status",
                "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml \
                 setup-service log",
                "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml init",
            ]
        );
    }

    #[test]
    fn scripted_answers_come_in_order_and_the_last_repeats() {
        let mut host = fake();
        host.script_service(&["setup-service", "state"], Output::ok("first"));
        host.script_service(&["setup-service", "state"], Output::ok("second"));
        let said: Vec<String> = (0..4)
            .map(|_| host.service(&["setup-service", "state"]).unwrap().stdout)
            .collect();
        assert_eq!(said, ["first", "second", "second", "second"]);
        host.script_service_terminal(&["rehearse"], 3);
        assert_eq!(host.service_terminal(&["rehearse"]).unwrap(), 3);
        host.script_service_input(&["setup-service", "log"], Output::exited(1, ""));
        assert_eq!(
            host.service_input(&["setup-service", "log"], "x")
                .unwrap()
                .status,
            1
        );
    }

    #[test]
    #[should_panic(expected = "did not script: `sudo systemctl enable --now tapectl-audit.timer`")]
    fn an_unscripted_root_command_fails_the_test_and_prints_the_call() {
        let mut host = fake();
        let _ = host.root(&["systemctl", "enable", "--now", "tapectl-audit.timer"], "");
    }

    #[test]
    #[should_panic(
        expected = "did not script: `sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml drive add`"
    )]
    fn an_unscripted_service_command_fails_the_test_and_prints_the_call() {
        let mut host = fake();
        let _ = host.service(&["drive", "add"]);
    }

    #[test]
    #[should_panic(expected = "did not script: `findmnt -T /srv`")]
    fn an_unscripted_look_fails_the_test_and_prints_the_call() {
        let _ = fake().look(&["findmnt", "-T", "/srv"]);
    }

    #[test]
    fn a_look_is_answered_and_recorded_without_sudo() {
        let mut host = fake();
        host.script_look(
            &["systemctl", "is-enabled", "x.timer"],
            Output::exited(1, "disabled\n"),
        );
        let out = host.look(&["systemctl", "is-enabled", "x.timer"]).unwrap();
        assert_eq!((out.status, out.stdout.as_str()), (1, "disabled\n"));
        assert_eq!(host.lines(), ["systemctl is-enabled x.timer"]);
    }

    /// If the hold were broken these would run sudo; `-n` and a program that
    /// is nowhere would then make them fail.
    #[test]
    fn a_dry_run_prints_each_changing_line_and_runs_none() {
        let transcript = Transcript::new();
        let places = SystemPlaces::under("/nonexistent/tapectl-root");
        let mut host =
            SudoHost::new(places.clone(), true, OsString::new(), transcript.clone()).dry_run();
        let nothing = Output::default();
        let program = "/nonexistent/tapectl-test-program";
        assert_eq!(host.root(&[program], "why").unwrap(), nothing);
        host.root_install("x", &places.sudoers_file(), 0o440, "root", "root")
            .unwrap();
        host.root_install_checked(
            "x",
            &places.sudoers_file(),
            0o440,
            "root",
            "root",
            &["visudo", "-cf"],
        )
        .unwrap();
        assert_eq!(host.service(&["location", "add", "x"]).unwrap(), nothing);
        assert_eq!(
            host.service_input(&["setup-service", "log"], "x").unwrap(),
            nothing
        );
        assert_eq!(host.service_terminal(&["init"]).unwrap(), 0);
        let lines = transcript.lines();
        assert_eq!(lines.len(), 7);
        assert!(lines[2].starts_with("+ sudo -n visudo -cf <temporary file> "));
        for line in &lines {
            assert!(line.starts_with("+ sudo -n "), "{line}");
            assert!(line.ends_with("(dry run: not run)"), "{line}");
        }
    }

    #[test]
    fn a_dry_run_may_run_only_what_changes_nothing() {
        for reads in [
            &["setup-service", "state"][..],
            &["setup-service", "probe-dir", "/srv"],
            &["setup-service", "probe-device", "/dev/nst0"],
            &["setup-service", "probe-tar", "/usr/local/bin/tar"],
            &["setup-service", "probe-kit", "/scratch/fr-kit"],
            &["--version"],
        ] {
            assert!(only_reads(reads), "{reads:?}");
        }
        for changes in [
            &["setup-service", "log"][..],
            &["setup-service", "escrow-mark", "set"],
            &["config", "set", "x", "y"],
            &["status"],
            &["init"],
            &[],
        ] {
            assert!(!only_reads(changes), "{changes:?}");
        }
    }

    /// The guarantees ledger's G19, read from the command itself: nothing is
    /// run.
    #[test]
    fn every_command_drops_tapectl_home_from_its_environment() {
        let command = command_of(&service_argv(false, &host_places(), &["status"]));
        assert_eq!(command.get_program(), "sudo");
        let dropped: Vec<_> = command.get_envs().collect();
        assert_eq!(dropped, [(std::ffi::OsStr::new("TAPECTL_HOME"), None)]);
    }

    #[test]
    fn an_installed_file_is_in_the_fakes_own_file_map() {
        let mut host = fake();
        host.with_group(GroupEntry {
            name: "tapectl-ops".into(),
            gid: 990,
            members: vec![],
        });
        let dest = host.places().sudoers_file();
        assert_eq!(host.stat(&dest).unwrap(), None);
        host.root_install(
            "%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl\n",
            &dest,
            0o440,
            "root",
            "tapectl-ops",
        )
        .unwrap();
        assert_eq!(
            host.read(&dest).as_deref(),
            Some("%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl\n")
        );
        assert_eq!(
            host.stat(&dest).unwrap(),
            Some(FileStat::file(0, 990, 0o440))
        );
        assert_eq!(
            host.installed()[&dest],
            InstalledFile {
                content: "%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl\n".into(),
                mode: 0o440,
                owner: "root".into(),
                group: "tapectl-ops".into()
            }
        );
        assert_eq!(
            host.lines(),
            [
                "sudo install -m 0440 -o root -g tapectl-ops <temporary file> \
              /etc/sudoers.d/tapectl-ops"
            ]
        );
        host.remove(&dest);
        assert_eq!((host.stat(&dest).unwrap(), host.read(&dest)), (None, None));
    }

    #[test]
    fn the_fakes_maps_answer_and_what_was_not_put_there_is_absent() {
        let mut host = fake();
        host.with_stat("/var/lib/tapectl", FileStat::dir(995, 995, 0o700));
        host.with_file("/etc/default/tapectl", "TAPECTL_BACKUP_KEEP=14\n");
        host.with_user(Account {
            name: "tapectl".into(),
            uid: 995,
            gid: 995,
            home: "/var/lib/tapectl".into(),
            shell: "/usr/sbin/nologin".into(),
        });
        host.with_group(GroupEntry {
            name: "tapectl-ops".into(),
            gid: 990,
            members: vec!["mikmorg".into()],
        });
        host.with_tool("setfacl", "/usr/bin/setfacl");
        host.with_mount("/", 1);
        host.with_mount("/srv/local_backup", 2);

        assert!(host
            .stat(Path::new("/var/lib/tapectl"))
            .unwrap()
            .unwrap()
            .is_dir());
        assert_eq!(host.stat(Path::new("/var/lib")).unwrap(), None);
        assert_eq!(
            host.read(Path::new("/etc/default/tapectl")).as_deref(),
            Some("TAPECTL_BACKUP_KEEP=14\n")
        );
        assert_eq!(
            host.stat(Path::new("/etc/default/tapectl")).unwrap(),
            Some(FileStat::file(0, 0, 0o644))
        );
        assert_eq!(host.read(Path::new("/etc/tapectl/config.toml")), None);
        assert_eq!(host.user("tapectl").unwrap().uid, 995);
        assert_eq!(host.user("mikmorg"), None);
        assert_eq!(host.group("tapectl-ops").unwrap().members, ["mikmorg"]);
        assert_eq!(host.group("tape"), None);
        assert_eq!(host.which("setfacl"), Some("/usr/bin/setfacl".into()));
        assert_eq!(host.which("mt"), None);
        let same = |a: &str, b: &str| host.same_filesystem(Path::new(a), Path::new(b));
        assert_eq!(same("/var/lib/tapectl", "/var/backups/tapectl"), Some(true));
        assert_eq!(
            same("/var/lib/tapectl", "/srv/local_backup/tapectl"),
            Some(false)
        );
        assert_eq!(
            same("/srv/local_backup/a", "/srv/local_backup/b/c"),
            Some(true)
        );
        // No mount table at all: it cannot be told.
        assert_eq!(
            fake().same_filesystem(Path::new("/a"), Path::new("/b")),
            None
        );
    }

    #[test]
    fn under_yes_the_fakes_lines_carry_sudo_n_and_a_needed_password_is_its_own_error() {
        let mut host = fake();
        host.set_non_interactive(true);
        host.script_root(&["true"], Output::ok(""));
        host.root(&["true"], "").unwrap();
        assert_eq!(host.lines(), ["sudo -n true"]);

        host.set_password_needed(true);
        let err = host.root(&["true"], "").unwrap_err();
        assert!(
            matches!(&err, HostError::SudoNeedsPassword { line } if line == "sudo -n true"),
            "{err:?}"
        );
        assert!(err.to_string().contains("sudo -v"), "{err}");
        assert!(matches!(
            host.service(&["status"]),
            Err(HostError::SudoNeedsPassword { .. })
        ));
        assert!(matches!(
            host.service_terminal(&["init"]),
            Err(HostError::SudoNeedsPassword { .. })
        ));
        assert!(matches!(
            host.root_install(
                "x",
                Path::new("/etc/default/tapectl"),
                0o644,
                "root",
                "root"
            ),
            Err(HostError::SudoNeedsPassword { .. })
        ));
        assert_eq!(host.calls().len(), 5, "a refused call is still recorded");
        assert!(host.installed().is_empty(), "and it installed nothing");
    }

    #[test]
    fn the_fake_notes_each_line_in_a_transcript() {
        let transcript = Transcript::new();
        let mut host = fake();
        host.set_transcript(transcript.clone());
        host.script_root(&["true"], Output::ok(""));
        host.root(&["true"], "why").unwrap();
        host.service_terminal(&["init"]).unwrap();
        assert_eq!(
            transcript.lines(),
            [
                "+ sudo true",
                "+ sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml init"
            ]
        );
    }

    /// Every `.rs` file under `src/setup/system/`, by its path below that
    /// folder.
    fn system_sources() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/setup/system");
        walkdir::WalkDir::new(&dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "rs"))
            .map(|e| {
                let name = e
                    .path()
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                (name, std::fs::read_to_string(e.path()).unwrap())
            })
            .collect()
    }

    /// What starting a process looks like in source.
    const PROCESS_NEEDLES: [&str; 3] = ["process::Command", "process::{", "Command::new"];

    /// The lines outside `host.rs` that start a process, comments left out.
    fn process_strays(corpus: &[(String, String)]) -> Vec<String> {
        let mut strays = Vec::new();
        for (name, text) in corpus {
            if name == "host.rs" {
                continue;
            }
            for (n, line) in text.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                if PROCESS_NEEDLES.iter().any(|needle| code.contains(needle)) {
                    strays.push(format!("{name}:{}: {}", n + 1, code));
                }
            }
        }
        strays
    }

    /// The module's third promise: a step reaches the machine through
    /// [`Host`], so nothing else under `src/setup/system/` may start a
    /// process.
    #[test]
    fn only_the_host_starts_a_process() {
        let corpus = system_sources();
        // Positive control: the files were read, and this one, which does
        // start processes, spells it the way the scan looks for.
        assert!(
            corpus.len() >= 5,
            "positive control: the module's files were read ({})",
            corpus.len()
        );
        let own = corpus
            .iter()
            .find(|(name, _)| name == "host.rs")
            .map(|(_, text)| text.as_str())
            .expect("positive control: host.rs was read");
        assert!(own.contains("use std::process::Command;"));
        assert!(own.contains("Command::new(&argv[0])"));
        for other in ["places.rs", "values.rs", "transcript.rs"] {
            assert!(
                corpus.iter().any(|(name, _)| name == other),
                "positive control: {other} was read"
            );
        }

        let strays = process_strays(&corpus);
        assert!(
            strays.is_empty(),
            "only src/setup/system/host.rs starts a process; a step asks the Host:\n{}",
            strays.join("\n")
        );

        // The scan flags a stray in code, in a nested file too, and not one
        // in a comment or in host.rs itself.
        let synthetic = vec![
            (
                "steps/drive.rs".to_string(),
                "fn f() {\n    // std::process::Command::new(\"sudo\") in a comment\n    \
                 let _ = std::process::Command::new(\"sudo\");\n}\n"
                    .to_string(),
            ),
            (
                "state.rs".to_string(),
                "use std::process::{Command, Stdio};\n".to_string(),
            ),
            (
                "service.rs".to_string(),
                "    let out = Command::new(\"id\").output();\n".to_string(),
            ),
            (
                "host.rs".to_string(),
                "let _ = std::process::Command::new(\"sudo\");\n".to_string(),
            ),
            (
                "answers.rs".to_string(),
                "/// Never `std::process::Command` here.\nfn g() {}\n".to_string(),
            ),
        ];
        assert_eq!(
            process_strays(&synthetic),
            [
                "steps/drive.rs:3: let _ = std::process::Command::new(\"sudo\");",
                "state.rs:1: use std::process::{Command, Stdio};",
                "service.rs:1: let out = Command::new(\"id\").output();",
            ]
        );
    }

    #[test]
    fn only_a_command_that_changes_nothing_may_look_as_root() {
        for looks in [
            &["cat", "/etc/sudoers.d/tapectl-operator"][..],
            &["stat", "-c", "%U", "/srv"],
            &["ls", "-la", "/srv"],
            &["getfacl", "-p", "/srv"],
            &["readlink", "-m", "/srv/backup"],
            &[
                "find",
                "/srv/photos",
                "-mindepth",
                "2",
                "-maxdepth",
                "2",
                "-type",
                "d",
                "-print0",
            ],
        ] {
            assert!(only_looks(looks), "{looks:?}");
        }
        for changes in [
            &["find", "/srv", "-delete"][..],
            &["find", "/srv", "-exec", "rm", "{}", "+"],
            &["find", "/srv", "-execdir", "rm", "{}", ";"],
            &["find", "/srv", "-ok", "rm", "{}", ";"],
            &["find", "/srv", "-okdir", "rm", "{}", ";"],
            &["find", "/srv", "-fprint", "/etc/x"],
            &["find", "/srv", "-fprintf", "/etc/x", "%p"],
            &["find", "/srv", "-fls", "/etc/x"],
            &["rm", "/etc/tapectl/home"],
            &["sh", "-c", "cat /x"],
            &["/tmp/cat", "/x"],
            &[],
        ] {
            assert!(!only_looks(changes), "{changes:?}");
        }
        let mut host = fake();
        assert!(matches!(
            host.root_look(&["rm", "/x"], ""),
            Err(HostError::NotALook { line }) if line == "sudo rm /x"
        ));
        assert_eq!(host.calls(), []);
        // The real one refuses before it starts anything.
        let transcript = Transcript::new();
        let mut host = SudoHost::new(host_places(), true, OsString::new(), transcript.clone());
        assert!(matches!(
            host.root_look(&["/nonexistent/program"], ""),
            Err(HostError::NotALook { .. })
        ));
        assert!(transcript.lines().is_empty());
    }

    /// A step's state may look as root, in a dry run too: what it gets is the
    /// command's own answer, never the silent success of a line not run.
    #[test]
    fn a_look_as_root_is_recorded_answered_and_stopped_by_a_needed_password() {
        let mut host = fake();
        let argv = ["cat", "/etc/sudoers.d/tapectl-operator"];
        host.script_root_look(&argv, Output::exited(1, ""));
        assert_eq!(
            host.root_look(&argv, "an older rule").unwrap(),
            Output::exited(1, "")
        );
        assert_eq!(
            host.calls(),
            [Call::RootLook {
                argv: words(&argv),
                why: "an older rule".into()
            }]
        );
        assert_eq!(host.lines(), ["sudo cat /etc/sudoers.d/tapectl-operator"]);
        host.set_password_needed(true);
        assert!(matches!(
            host.root_look(&argv, ""),
            Err(HostError::SudoNeedsPassword { .. })
        ));
    }

    #[test]
    #[should_panic(expected = "did not script: `sudo cat /etc/x`")]
    fn an_unscripted_look_as_root_fails_the_test_and_prints_the_call() {
        let _ = fake().root_look(&["cat", "/etc/x"], "");
    }

    /// Held in the source, since no test runs sudo: `root_look` never asks
    /// whether this is a dry run.
    #[test]
    fn a_dry_run_does_not_hold_back_a_look_as_root() {
        let own = include_str!("host.rs");
        let real = own.split("impl Host for SudoHost").nth(1).unwrap();
        let body = |name: &str| {
            let from = real.split(&format!("fn {name}(")).nth(1).unwrap();
            from.split("\n    fn ").next().unwrap().to_string()
        };
        assert!(body("root").contains("held_back"), "positive control");
        assert!(!body("root_look").contains("held_back"));
        assert!(!body("root_look").contains("dry_run"));
    }

    /// "Not there" and "not mine to see" are two answers: what an upgrade
    /// left in a folder this account cannot enter is not absent.
    #[test]
    fn a_path_that_cannot_be_reached_is_never_said_to_be_absent() {
        let mut host = fake();
        host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
        host.with_file("/etc/tapectl/upgrade-pending", "2.6.0 2.7.0\n");
        host.close_dir("/etc/tapectl");
        let pending = Path::new("/etc/tapectl/upgrade-pending");
        assert!(matches!(
            host.stat(pending),
            Err(HostError::CannotTell { path, .. }) if path == pending
        ));
        assert_eq!(host.read(pending), None);
        assert!(host.stat(Path::new("/etc/tapectl")).unwrap().is_some());

        if nix::unistd::geteuid().is_root() {
            eprintln!("SKIPPED: root passes every permission check");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let closed = tmp.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        let chmod = |mode| {
            std::fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap()
        };
        let host = SudoHost::new(host_places(), false, OsString::new(), Transcript::new());
        chmod(0o000);
        let below = host.stat(&closed.join("f"));
        let same = host.same_filesystem(&closed.join("f"), tmp.path());
        let itself = host.stat(&closed);
        chmod(0o700);
        assert!(
            matches!(below, Err(HostError::CannotTell { .. })),
            "{below:?}"
        );
        assert!(itself.unwrap().is_some());
        assert_eq!(same, None, "a mount may be below it");
        assert_eq!(host.stat(&closed.join("f")).unwrap(), None);
        assert_eq!(
            host.same_filesystem(&closed.join("f"), tmp.path()),
            Some(true)
        );
    }

    /// Plan 3.4: a sudoers file is judged before it is live.
    #[test]
    fn a_checked_file_is_put_in_place_only_after_its_check_passes() {
        let dest = host_places().sudoers_file();
        let visudo = ["visudo", "-cf"];
        let mut host = fake();
        host.root_install_checked("a rule\n", &dest, 0o440, "root", "root", &visudo)
            .unwrap();
        assert_eq!(
            host.lines(),
            [
                "sudo visudo -cf <temporary file>",
                "sudo install -m 0440 -o root -g root <temporary file> /etc/sudoers.d/tapectl-ops"
            ]
        );
        assert_eq!(host.read(&dest).as_deref(), Some("a rule\n"));

        let mut host = fake();
        host.with_file(&dest, "the rule before\n");
        host.fail_install_check(&dest, 1);
        let err = host
            .root_install_checked("not a rule\n", &dest, 0o440, "root", "root", &visudo)
            .unwrap_err();
        assert!(err.to_string().contains("was not put in place"), "{err}");
        assert!(matches!(
            err,
            HostError::CheckFailed { status: 1, dest: d, .. } if d == dest
        ));
        assert_eq!(host.lines(), ["sudo visudo -cf <temporary file>"]);
        assert!(host.installed().is_empty());
        assert_eq!(host.read(&dest).as_deref(), Some("the rule before\n"));
    }

    #[test]
    fn the_operators_own_command_has_no_sudo_unless_its_groups_are_read_again() {
        let login = Login::new("--operator-login", "op").unwrap();
        let mut host = fake();
        host.script_operator_terminal(&["status"], 2);
        assert_eq!(host.operator_terminal(&["status"], None).unwrap(), 2);
        assert_eq!(
            host.operator_terminal(&["rehearse"], Some(&login)).unwrap(),
            0
        );
        host.set_non_interactive(true);
        host.set_password_needed(true);
        // No sudo in it, so no password is needed for it.
        assert_eq!(host.operator_terminal(&["status"], None).unwrap(), 2);
        assert!(matches!(
            host.operator_terminal(&["status"], Some(&login)),
            Err(HostError::SudoNeedsPassword { .. })
        ));
        // The last two lines are as `--yes` spells them.
        assert_eq!(
            host.lines()[2..],
            [
                "/usr/bin/tapectl --config /etc/tapectl/config.toml status",
                "sudo -n -u op -H /usr/bin/tapectl --config /etc/tapectl/config.toml status"
            ]
        );
        assert_eq!(
            operator_argv(false, &host_places(), &["status"], Some(&login))[..4],
            ["sudo", "-u", "op", "-H"]
        );
    }

    #[test]
    fn a_dry_run_does_not_run_the_operators_command() {
        let transcript = Transcript::new();
        let places = SystemPlaces::under("/nonexistent/no-such-root");
        let mut host = SudoHost::new(places, false, OsString::new(), transcript.clone()).dry_run();
        // The program is not there: running it would be an error.
        assert_eq!(host.operator_terminal(&["rehearse"], None).unwrap(), 0);
        assert!(transcript.text().contains("rehearse   (dry run: not run)"));
    }
}
