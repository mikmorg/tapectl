//! Step 1 of 13, `host`: the host.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: checks the user, the two groups, the folders and the units the
//! > package installed, and names what is missing (never makes an account: that
//! > is the package's); adds the operator's login to `tapectl-ops` and says when
//! > that needs a new login; asks whether operators may run tapectl as the
//! > service user without a password, and on yes installs the sudoers file of
//! > 3.4; names what an older install left (the pointer `/etc/tapectl/home`, a
//! > wider rule in `/etc/sudoers.d/tapectl-operator`, an `/etc/tapectl` that is
//! > root's) and removes or corrects each after a yes, the config folder only
//! > while it holds no archive's config
//! >
//! > Done when: all present, the login a member, the sudo question answered (the
//! > file is there, or `/etc/default/tapectl` records the no)
//! >
//! > Was: 5, home2-prep 8
//!
//! It is the one step that may run while [`super::Cx::service_side`] is not
//! ready (no package, or an `/etc/tapectl` that is root's or missing). The
//! archive's state is then empty because no one could be asked: whether the
//! folder holds an archive's config, which it may not correct, is looked for
//! on the host ([`super::super::host::Host::stat`], and
//! [`super::super::host::Host::root_look`] where this account may not see).
//!
//! What it promises beyond that row:
//!
//! - Every refusal comes before the first change.
//! - What an older install left is shown with what it says, and each has a
//!   yes of its own.
//! - An interrupted change of the operators' sudo right leaves the narrower
//!   one: a yes is recorded after its file is in place, a no before its file
//!   goes.
//! - The folder the service user owns is never read as root: a link left in
//!   it could name any file.

use std::path::{Path, PathBuf};

use super::super::answers::{Answer, OnHost, Source};
use super::super::host::{FileStat, HostError};
use super::super::host_files::defaults_with;
use super::super::places::{SystemPlaces, Unit, OPS_GROUP, SERVICE_GROUP, SERVICE_USER};
use super::super::state::{ArchiveState, ConfigState};
use super::super::values::ArgumentPath;
use super::super::ServiceSide;
use super::{Cx, Step, StepError, StepState};
use crate::setup::Mode;

/// The key of `/etc/default/tapectl` this step records.
const SUDO_KEY: &str = "TAPECTL_OPERATOR_SUDO";

/// The rule `home2-prep.sh` installed, beside this version's own file.
const OLD_RULE: &str = "tapectl-operator";

/// The part of `docs/install.md` with the by-hand move (plan 7.3).
const MOVE_SECTION: &str = "A host the old script installed";

/// `/etc/tapectl`'s mode.
const CONFIG_DIR_MODE: u32 = 0o2750;

/// Step 1, `host`.
pub struct HostStep;

/// Why step 1 stops before it changes anything.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostRefusal {
    /// Something the package makes is not there.
    #[error(
        "the tapectl package's part of this host is not whole. Missing: {}. Setup makes none of \
         it: install the package again (`sudo dpkg -i tapectl_{version}_amd64.deb`, or the \
         tarball's `sudo ./install.sh`), then run setup again",
        missing.join(", ")
    )]
    PackageIncomplete {
        /// Everything that is missing, each in a few words.
        missing: Vec<String>,
        /// This program's version.
        version: String,
    },

    /// Something else is where the package has a folder or a file.
    /// Installing it again leaves what is there.
    #[error(
        "{} should be {kind} of the tapectl package, and something else is there: move it away \
         (`sudo mv {} {}.old`), install the package again, then run setup again",
        path.display(), path.display(), path.display()
    )]
    InTheWay {
        /// The path.
        path: PathBuf,
        /// `a folder` or `a file`.
        kind: &'static str,
    },

    /// One of the package's folders is not the service user's.
    #[error(
        "{} belongs to uid {owner} and must be {SERVICE_USER}'s: look at what is in it, then \
         `sudo chown {SERVICE_USER}:{group} {}`, and run setup again",
        path.display(), path.display()
    )]
    FolderOfAnother {
        /// The folder.
        path: PathBuf,
        /// Its owner's uid.
        owner: u32,
        /// The group it should have.
        group: &'static str,
    },

    /// The operator's login is no account here.
    #[error(
        "there is no account {login} on this host: name the operator's own login with \
         --operator-login NAME"
    )]
    NoSuchLogin {
        /// The login.
        login: String,
    },

    /// `/etc/tapectl` is not the service user's and holds a config.
    #[error(
        "{} belongs to uid {owner}, not to {SERVICE_USER}, and holds a config ({}), so setup does \
         not change it. If that config is this host's archive, hand both over by hand: \
         `sudo chown {SERVICE_USER}:{OPS_GROUP} {} {}`, `sudo chmod 0640 {}`, \
         `sudo chmod 2750 {}`. If it is not, move the config away. Then run setup again",
        dir.display(), config.display(), dir.display(), config.display(), config.display(),
        dir.display()
    )]
    FolderHoldsConfig {
        /// `/etc/tapectl`.
        dir: PathBuf,
        /// Its owner's uid.
        owner: u32,
        /// The config in it.
        config: PathBuf,
    },

    /// `/etc/tapectl` is a third account's, or a link: no older install left
    /// it so.
    #[error(
        "{} is {found}, which no tapectl install made, so setup does not change it. Look at it, \
         then make it a folder of {SERVICE_USER}'s (`sudo chown {SERVICE_USER}:{OPS_GROUP} {}`, \
         `sudo chmod 2750 {}`), and run setup again",
        dir.display(), dir.display(), dir.display()
    )]
    FolderNotUnderstood {
        /// `/etc/tapectl`.
        dir: PathBuf,
        /// What it is.
        found: String,
    },

    /// The old pointer names a folder that holds an archive.
    #[error(
        "{}, which an older install left, names {archive}, and an archive is there. Setup does \
         not take it over. {}",
        pointer.display(), pointer_way_out(pointer, *moved, doc)
    )]
    PointerNamesAnArchive {
        /// The pointer.
        pointer: PathBuf,
        /// The folder it names.
        archive: String,
        /// Whether the system config names that archive already: the by-hand
        /// move is done but for the pointer.
        moved: bool,
        /// `docs/install.md` as the package has it.
        doc: PathBuf,
    },

    /// `--yes`, and nothing says whether operators get the sudo right.
    #[error(
        "--yes does not decide who may run tapectl as {SERVICE_USER} without a password: pass \
         --operator-sudo or --no-operator-sudo"
    )]
    NoSudoAnswer,

    /// `--yes`, and the operators' sudoers file is not as setup writes it.
    #[error(
        "{} says something else than the rule setup puts there, and --yes neither replaces nor \
         removes it. Run setup without --yes, which shows it and asks, or take it away by hand \
         (`sudo rm {}`) and run setup again",
        file.display(), file.display()
    )]
    AnotherRule {
        /// The sudoers file.
        file: PathBuf,
    },

    /// `--yes`, and only the answers file asks for another answer than the
    /// host has (#502).
    #[error(
        "this host has the operators' sudo right {}, and the answers file says {}: --yes changes \
         it only when the command line says so. Pass --operator-sudo or --no-operator-sudo",
        yes_no(*had), yes_no(!*had)
    )]
    SudoAnswerFromFile {
        /// What the host has.
        had: bool,
    },
}

fn pointer_way_out(pointer: &Path, moved: bool, doc: &Path) -> String {
    let remove = format!("`sudo rm {}`", pointer.display());
    if moved {
        format!(
            "The config names that archive already, so only the pointer is left over: {remove}, \
             then run setup again"
        )
    } else {
        format!(
            "Move it by hand, once ({}, \"{MOVE_SECTION}\"), and then {remove}; or only the \
             last, if that archive is not to be this host's. Then run setup again",
            doc.display()
        )
    }
}

fn yes_no(yes: bool) -> &'static str {
    if yes {
        "yes"
    } else {
        "no"
    }
}

/// The operators' right to run tapectl as the service user (plan 3.4).
fn sudoers_rule(places: &SystemPlaces) -> String {
    format!(
        "%{OPS_GROUP} ALL=({SERVICE_USER}) NOPASSWD: {}\n",
        places.program().display()
    )
}

// ── What is there ────────────────────────────────────────────────────────

/// `/etc/tapectl`.
#[derive(Debug, PartialEq, Eq)]
enum Folder {
    /// As the package makes it.
    Right,
    /// The service user's, with another group or mode, and an archive's
    /// config in it: named, and left.
    Left,
    /// To be given the package's owner, group and mode.
    Correct {
        /// Whether it is root's now.
        roots: bool,
    },
}

/// What the old pointer comes to. One that names an archive is
/// [`HostRefusal::PointerNamesAnArchive`].
#[derive(Debug, PartialEq, Eq)]
enum Pointed {
    /// A folder with no archive in it.
    NoArchive,
    /// It cannot be told whether an archive is behind it, and why.
    NotKnown(String),
}

#[derive(Debug)]
struct Pointer {
    text: String,
    names: Pointed,
}

/// `/etc/sudoers.d/tapectl-ops`.
#[derive(Debug, PartialEq, Eq)]
enum RuleFile {
    Absent,
    /// It says what setup writes: the right is in force.
    Ours,
    /// It says this, and what that gives is not known.
    Another(String),
}

/// The operators' sudo right.
#[derive(Debug)]
struct SudoRight {
    /// What `/etc/default/tapectl` says.
    recorded: Option<bool>,
    /// What the sudoers file is.
    file: RuleFile,
    /// The answer, and what gave it; `None`: to be asked.
    want: Option<Answer<bool>>,
}

impl SudoRight {
    fn in_force(&self) -> bool {
        self.file == RuleFile::Ours
    }

    /// What the host has: its record, else whether the rule is there.
    fn had(&self) -> Option<bool> {
        self.recorded.or(self.in_force().then_some(true))
    }

    fn done(&self, want: bool) -> bool {
        let as_wanted = if want {
            RuleFile::Ours
        } else {
            RuleFile::Absent
        };
        self.recorded == Some(want) && self.file == as_wanted
    }

    /// What a file that is not setup's says, to read before it is replaced
    /// or removed.
    fn another_words(&self, places: &SystemPlaces) -> Vec<String> {
        let RuleFile::Another(text) = &self.file else {
            return Vec::new();
        };
        let mut words = vec![format!(
            "{} is there, and is not the rule setup puts there. It says:",
            places.sudoers_file().display()
        )];
        let lines = shown(text);
        if lines.is_empty() {
            words.push("  (nothing)".to_string());
        }
        words.extend(lines.iter().map(|line| format!("  {line}")));
        words
    }
}

/// The whole of what step 1 looks at.
#[derive(Debug)]
struct Found {
    folder: Folder,
    pointer: Option<Pointer>,
    login: String,
    member: bool,
    sudo: SudoRight,
    /// The text of the old rule's file.
    old_rule: Option<String>,
}

/// Why nothing was found out: a refusal, which a step's state tells as what
/// the run would do, or a look that failed.
enum Stop {
    Refused(HostRefusal),
    Failed(StepError),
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

/// Which of `paths` are there: as this account sees them, and as root where
/// it may not. `stat` gives one status for "not there" and for a sudo that
/// failed, so `/` is asked about too: an answer without it is no answer.
pub(super) fn present(cx: &mut Cx, paths: &[PathBuf], why: &str) -> Result<Vec<bool>, StepError> {
    let seen: Result<Vec<bool>, _> = paths
        .iter()
        .map(|p| cx.host.stat(p).map(|stat| stat.is_some()))
        .collect();
    if let Ok(seen) = seen {
        return Ok(seen);
    }
    let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    let mut argv = vec!["stat", "-c", "%n", "/"];
    argv.extend(names.iter().map(String::as_str));
    let out = cx.host.root_look(&argv, why)?;
    let there: Vec<&str> = out.stdout.lines().collect();
    if !there.contains(&"/") {
        return Err(StepError::CommandFailed {
            line: cx.host.root_line(&argv),
            status: out.status,
        });
    }
    Ok(names.iter().map(|n| there.contains(&n.as_str())).collect())
}

/// The text of root's file `path`.
fn root_text(cx: &mut Cx, path: &Path, why: &str) -> Result<String, StepError> {
    if let Some(text) = cx.host.read(path) {
        return Ok(text);
    }
    let name = path.display().to_string();
    let argv = ["cat", name.as_str()];
    let out = cx.host.root_look(&argv, why)?;
    if !out.success() {
        return Err(StepError::CommandFailed {
            line: cx.host.root_line(&argv),
            status: out.status,
        });
    }
    Ok(out.stdout)
}

/// Everything the package makes, all that is wrong with it at once.
fn check_the_package(cx: &mut Cx) -> Result<FileStat, Stop> {
    let places = cx.places.clone();
    let mut missing = Vec::new();
    let user = cx.host.user(SERVICE_USER);
    if user.is_none() {
        missing.push(format!("the account {SERVICE_USER}"));
    }
    for group in [SERVICE_GROUP, OPS_GROUP] {
        if cx.host.group(group).is_none() {
            missing.push(format!("the group {group}"));
        }
    }
    let own = [
        (places.config_dir(), OPS_GROUP),
        (places.default_state_dir(), SERVICE_GROUP),
        (places.default_logs_dir(), OPS_GROUP),
        (places.cache_dir(), OPS_GROUP),
    ];
    let mut in_the_way = None;
    let mut of_another = None;
    let mut config_dir = None;
    for (path, group) in own {
        match cx.host.stat(&path)? {
            None => missing.push(path.display().to_string()),
            Some(stat) if !stat.is_dir() => {
                in_the_way.get_or_insert(HostRefusal::InTheWay {
                    path,
                    kind: "a folder",
                });
            }
            Some(stat) if path == places.config_dir() => config_dir = Some(stat),
            Some(stat) => {
                if user.as_ref().is_some_and(|u| u.uid != stat.uid) {
                    of_another.get_or_insert(HostRefusal::FolderOfAnother {
                        path,
                        owner: stat.uid,
                        group,
                    });
                }
            }
        }
    }
    let mut files = vec![places.program(), places.wrapper(), places.tmpfiles_conf()];
    for unit in Unit::ALL {
        files.push(places.packaged_service(unit));
        files.push(places.packaged_timer(unit));
    }
    for path in files {
        match cx.host.stat(&path)? {
            None => missing.push(path.display().to_string()),
            Some(stat) if stat.is_dir() => {
                in_the_way.get_or_insert(HostRefusal::InTheWay {
                    path,
                    kind: "a file",
                });
            }
            Some(_) => {}
        }
    }
    match cx.host.stat(&places.lib_dir())? {
        None => missing.push(places.lib_dir().display().to_string()),
        Some(stat) if !stat.is_dir() => {
            in_the_way.get_or_insert(HostRefusal::InTheWay {
                path: places.lib_dir(),
                kind: "a folder",
            });
        }
        Some(_) => {}
    }
    // What is in the way goes first: installing again would not help it.
    if let Some(refusal) = in_the_way {
        return Err(Stop::Refused(refusal));
    }
    match config_dir {
        Some(stat) if missing.is_empty() => match of_another {
            Some(refusal) => Err(Stop::Refused(refusal)),
            None => Ok(stat),
        },
        _ => Err(Stop::Refused(HostRefusal::PackageIncomplete {
            missing,
            version: cx.version.clone(),
        })),
    }
}

/// Judge `/etc/tapectl`, and say whether the old pointer is in it.
fn check_the_folder(cx: &mut Cx, dir_stat: &FileStat) -> Result<(Folder, bool), Stop> {
    let dir = cx.places.config_dir();
    let service = cx.host.user(SERVICE_USER).map(|u| u.uid);
    let ops = cx.host.group(OPS_GROUP).map(|g| g.gid);
    if Some(dir_stat.uid) == service {
        let pointer = cx.state.old_pointer.is_some();
        let right = Some(dir_stat.gid) == ops && dir_stat.mode == CONFIG_DIR_MODE;
        let folder = if right {
            Folder::Right
        } else if cx.state.config != ConfigState::Absent || dir_stat.symlink {
            Folder::Left
        } else {
            Folder::Correct { roots: false }
        };
        return Ok((folder, pointer));
    }
    let not_understood = |found: String| {
        Err(Stop::Refused(HostRefusal::FolderNotUnderstood {
            dir: dir.clone(),
            found,
        }))
    };
    if dir_stat.uid != 0 {
        return not_understood(format!("a folder of uid {}'s", dir_stat.uid));
    }
    if dir_stat.symlink {
        return not_understood("a link to a folder of root's".to_string());
    }
    let config = cx.places.config_file();
    let asked = [config.clone(), cx.places.old_pointer()];
    let there = present(
        cx,
        &asked,
        "what an older install left in the config's folder",
    )?;
    if there[0] {
        return Err(Stop::Refused(HostRefusal::FolderHoldsConfig {
            dir,
            owner: dir_stat.uid,
            config,
        }));
    }
    Ok((Folder::Correct { roots: true }, there[1]))
}

/// What the old pointer says, and whether an archive is behind it.
fn read_the_pointer(cx: &mut Cx) -> Result<Pointer, Stop> {
    let file = cx.places.old_pointer();
    let text = if cx.service_side == ServiceSide::Ready {
        cx.state.old_pointer.clone().unwrap_or_default()
    } else {
        root_text(cx, &file, "what the older install's pointer says")?
    };
    let text = text.trim().to_string();
    let not_known = |why: String| Pointer {
        text: text.clone(),
        names: Pointed::NotKnown(why),
    };
    if text.is_empty() {
        return Ok(not_known(format!(
            "it is empty, or {SERVICE_USER} cannot read it"
        )));
    }
    let named = match ArgumentPath::new(&file.display().to_string(), &text) {
        Ok(named) => named,
        Err(_) => return Ok(not_known("that is not the path of a folder".to_string())),
    };
    let dir = named.as_path();
    let asked = [dir.to_path_buf(), dir.join("tapectl.db"), dir.join("keys")];
    let there = present(cx, &asked, "whether an archive is where the pointer says")?;
    if there[1] || there[2] {
        let state = cx.state.paths.as_ref().and_then(|p| p.state.as_deref());
        return Err(Stop::Refused(HostRefusal::PointerNamesAnArchive {
            pointer: file,
            archive: named.to_string(),
            moved: state == Some(dir),
            doc: cx.places.doc_dir().join("install.md"),
        }));
    }
    if !there[0] {
        return Ok(not_known(
            "that folder is not there (is its filesystem mounted?)".to_string(),
        ));
    }
    Ok(Pointer {
        text,
        names: Pointed::NoArchive,
    })
}

/// Look at the whole of it, and refuse what has to be refused. It changes
/// nothing.
fn look(cx: &mut Cx) -> Result<Found, Stop> {
    let dir_stat = check_the_package(cx)?;
    let login = cx.answers.operator_login.value.to_string();
    let Some(account) = cx.host.user(&login) else {
        return Err(Stop::Refused(HostRefusal::NoSuchLogin { login }));
    };
    let member = cx
        .host
        .group(OPS_GROUP)
        .is_some_and(|g| g.gid == account.gid || g.members.contains(&login));
    let (folder, has_pointer) = check_the_folder(cx, &dir_stat)?;
    let pointer = if has_pointer {
        Some(read_the_pointer(cx)?)
    } else {
        None
    };

    let ours = cx.places.sudoers_file();
    let old = old_rule_file(&cx.places);
    let there = present(
        cx,
        &[ours.clone(), old.clone()],
        "which sudo rules tapectl has here",
    )?;
    let defaults = cx.host.read(&cx.places.defaults_file());
    let recorded = OnHost::read(&ArchiveState::default(), defaults.as_deref()).operator_sudo;
    let file = if there[0] {
        let text = root_text(cx, &ours, "what the operators' sudo rule says")?;
        if is_our_rule(&text, &cx.places) {
            RuleFile::Ours
        } else {
            RuleFile::Another(text)
        }
    } else {
        RuleFile::Absent
    };
    let mut sudo = SudoRight {
        recorded,
        file,
        want: cx.answers.operator_sudo.clone(),
    };
    if sudo.want.is_none() && sudo.in_force() {
        // The file is the answer: a run stopped before it was recorded.
        sudo.want = Some(Answer {
            value: true,
            source: Source::Host,
        });
    }
    if cx.mode == Mode::Yes {
        if matches!(sudo.file, RuleFile::Another(_)) {
            return Err(Stop::Refused(HostRefusal::AnotherRule { file: ours }));
        }
        match (&sudo.want, sudo.had()) {
            (None, _) => return Err(Stop::Refused(HostRefusal::NoSudoAnswer)),
            (Some(want), Some(had)) if want.source == Source::File && want.value != had => {
                return Err(Stop::Refused(HostRefusal::SudoAnswerFromFile { had }))
            }
            _ => {}
        }
    }
    let old_rule = if there[1] {
        Some(root_text(
            cx,
            &old,
            "what the older install's sudo rule says",
        )?)
    } else {
        None
    };
    Ok(Found {
        folder,
        pointer,
        login,
        member,
        sudo,
        old_rule,
    })
}

// ── What it does about it ────────────────────────────────────────────────

/// One thing root does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Run {
        argv: Vec<String>,
        why: &'static str,
    },
    /// The operators' rule, checked by `visudo` before it is live.
    InstallRule,
    /// The answer, into `/etc/default/tapectl`.
    Record(bool),
}

impl Action {
    fn run(argv: &[&str], why: &'static str) -> Action {
        Action::Run {
            argv: argv.iter().map(|w| w.to_string()).collect(),
            why,
        }
    }

    fn remove(path: &Path, why: &'static str) -> Action {
        Action::run(&["rm", &path.display().to_string()], why)
    }

    /// The root lines it runs, whole.
    fn lines(&self, cx: &Cx) -> Vec<String> {
        match self {
            Action::Run { argv, .. } => vec![cx.host.root_line(&strs(argv))],
            Action::InstallRule => vec![
                cx.host.check_line(&VISUDO),
                cx.host
                    .install_line(&cx.places.sudoers_file(), 0o440, "root", "root"),
            ],
            Action::Record(_) => {
                vec![cx
                    .host
                    .install_line(&cx.places.defaults_file(), 0o644, "root", "root")]
            }
        }
    }

    fn apply(&self, cx: &mut Cx) -> Result<(), StepError> {
        match self {
            Action::Run { argv, why } => {
                cx.root_ok(&strs(argv), why)?;
            }
            Action::InstallRule => {
                let rule = sudoers_rule(&cx.places);
                let file = cx.places.sudoers_file();
                cx.host
                    .root_install_checked(&rule, &file, 0o440, "root", "root", &VISUDO)?;
            }
            Action::Record(yes) => {
                let file = cx.places.defaults_file();
                let had = cx.host.read(&file);
                let (text, _) = defaults_with(had.as_deref(), &[(SUDO_KEY, yes_no(*yes))]);
                cx.host.root_install(&text, &file, 0o644, "root", "root")?;
            }
        }
        Ok(())
    }
}

const VISUDO: [&str; 2] = ["visudo", "-cf"];

fn strs(words: &[String]) -> Vec<&str> {
    words.iter().map(String::as_str).collect()
}

fn all_lines(cx: &Cx, actions: &[Action]) -> Vec<String> {
    actions.iter().flat_map(|a| a.lines(cx)).collect()
}

fn apply_all(cx: &mut Cx, actions: &[Action]) -> Result<(), StepError> {
    actions.iter().try_for_each(|a| a.apply(cx))
}

/// A file's text as lines to show: no blank one, and no control character.
fn shown(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            line.trim_end()
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
        })
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// Whether a line of a sudoers file is a comment. To sudo, `#1000` is an
/// account's uid and `#include` a directive.
fn is_comment(line: &str) -> bool {
    line.trim_start().strip_prefix('#').is_some_and(|rest| {
        !rest.starts_with(|c: char| c.is_ascii_digit() || c == '-') && !rest.starts_with("include")
    })
}

/// Whether the operators' sudoers file says [`sudoers_rule`] and nothing
/// else, comments aside.
fn is_our_rule(text: &str, places: &SystemPlaces) -> bool {
    let mut lines = shown(text);
    lines.retain(|line| !is_comment(line));
    lines == [sudoers_rule(places).trim_end()]
}

/// Whether every line of the old rule's file is a comment, or the rule an
/// older install wrote: `LOGIN ALL=(tapectl) NOPASSWD: ALL`.
fn only_the_old_rule(text: &str) -> bool {
    let rule = format!("ALL=({SERVICE_USER}) NOPASSWD: ALL");
    shown(text).iter().all(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        is_comment(line) || (!words[0].starts_with('#') && words[1..].join(" ") == rule)
    })
}

impl Found {
    fn folder_actions(&self, places: &SystemPlaces) -> Vec<Action> {
        if !matches!(self.folder, Folder::Correct { .. }) {
            return Vec::new();
        }
        let dir = places.config_dir().display().to_string();
        let owner = format!("{SERVICE_USER}:{OPS_GROUP}");
        // In this order: a change of owner may clear the setgid bit.
        vec![
            Action::run(
                &["chown", &owner, &dir],
                "the config's folder is the service user's",
            ),
            Action::run(&["chmod", "2750", &dir], "and the operators may read in it"),
        ]
    }

    fn login_action(&self) -> Option<Action> {
        (!self.member).then(|| {
            Action::run(
                &["usermod", "-aG", OPS_GROUP, &self.login],
                "the operator reads the config and the logs",
            )
        })
    }

    /// What makes the sudo right `want`.
    fn sudo_actions(&self, want: bool, places: &SystemPlaces) -> Vec<Action> {
        let record = (self.sudo.recorded != Some(want)).then_some(Action::Record(want));
        let mut actions = Vec::new();
        if want {
            if !self.sudo.in_force() {
                actions.push(Action::InstallRule);
            }
            actions.extend(record);
        } else {
            actions.extend(record);
            if self.sudo.file != RuleFile::Absent {
                actions.push(Action::remove(
                    &places.sudoers_file(),
                    "operators no longer have the sudo right",
                ));
            }
        }
        actions
    }

    /// What the sudo right's change is, in lines to read before its yes.
    fn sudo_words(&self, want: bool, places: &SystemPlaces) -> Vec<String> {
        let mut words = Vec::new();
        if self.sudo.done(want) {
            return words;
        }
        if let Some(had) = self.sudo.had().filter(|had| *had != want) {
            words.push(format!(
                "The operators' sudo right was {} on this host and becomes {}.",
                yes_no(had),
                yes_no(want)
            ));
        }
        if want && !self.sudo.in_force() {
            words.push(format!(
                "{} will say: {}",
                places.sudoers_file().display(),
                sudoers_rule(places).trim_end()
            ));
        }
        if self.sudo.recorded != Some(want) {
            words.push(format!(
                "{} will say: {SUDO_KEY}={}",
                places.defaults_file().display(),
                yes_no(want)
            ));
        }
        words
    }

    /// Whether nothing is left to do.
    fn done(&self) -> bool {
        !matches!(self.folder, Folder::Correct { .. })
            && self.pointer.is_none()
            && self.member
            && self.old_rule.is_none()
            && self
                .sudo
                .want
                .as_ref()
                .is_some_and(|w| self.sudo.done(w.value))
    }

    fn done_note(&self, cx: &Cx) -> String {
        let right = if self.sudo.in_force() {
            "with"
        } else {
            "without"
        };
        let mut note = format!(
            "the package is whole; {} is in {OPS_GROUP}, {right} the sudo right",
            self.login
        );
        if self.login == cx.facts.user && !cx.facts.groups.iter().any(|g| g == OPS_GROUP) {
            note.push_str(" (from your next login)");
        }
        if let Some(left) = self.folder_left(&cx.places) {
            note.push_str(&format!("; {left}"));
        }
        note
    }

    /// `/etc/tapectl` with another group or mode, beside a config: named,
    /// with what puts it right by hand.
    fn folder_left(&self, places: &SystemPlaces) -> Option<String> {
        let (dir, config) = (places.config_dir(), places.config_file());
        let (dir, config) = (dir.display(), config.display());
        (self.folder == Folder::Left).then(|| {
            format!(
                "{dir} has another group or mode than the package gave it, and is left so. To let \
                 members of {OPS_GROUP} read the config: `sudo chgrp {OPS_GROUP} {dir} {config}`, \
                 `sudo chmod 0640 {config}`, `sudo chmod 2750 {dir}`"
            )
        })
    }

    /// Everything a run would do, for a dry run.
    fn plan(&self, cx: &Cx) -> Vec<String> {
        let places = &cx.places;
        let mut plan: Vec<String> = self.folder_left(places).into_iter().collect();
        let folder = self.folder_actions(places);
        if !folder.is_empty() {
            plan.push(self.folder_words(places));
            plan.extend(all_lines(cx, &folder));
        }
        if let Some(pointer) = &self.pointer {
            plan.extend(pointer.words(places));
            plan.push("ask whether to remove it".to_string());
            plan.extend(remove_pointer(places).lines(cx));
        }
        if let Some(join) = self.login_action() {
            plan.push(format!("put {} into {OPS_GROUP}", self.login));
            plan.extend(join.lines(cx));
        }
        let another = self.sudo.another_words(places);
        if !another.is_empty() {
            plan.extend(another);
            plan.push("ask whether to put setup's rule, or none, in its place".to_string());
        }
        match &self.sudo.want {
            None => plan.push(format!(
                "ask whether members of {OPS_GROUP} may run tapectl as {SERVICE_USER} without a \
                 password (default no; --operator-sudo or --no-operator-sudo answers it), and \
                 record the answer in {}",
                places.defaults_file().display()
            )),
            Some(want) => {
                plan.extend(self.sudo_words(want.value, places));
                plan.extend(all_lines(cx, &self.sudo_actions(want.value, places)));
            }
        }
        if let Some(text) = &self.old_rule {
            plan.extend(old_rule_words(text, places));
            plan.push("ask whether to remove it".to_string());
            plan.extend(remove_old_rule(places).lines(cx));
        }
        plan
    }

    fn folder_words(&self, places: &SystemPlaces) -> String {
        let dir = places.config_dir();
        if self.folder == (Folder::Correct { roots: true }) {
            format!(
                "{} is root's, as an older install made it. No config is in it, so it can become \
                 {SERVICE_USER}'s; what else is in it is left as it is",
                dir.display()
            )
        } else {
            format!(
                "{} is {SERVICE_USER}'s, with another group or mode than the package gives it",
                dir.display()
            )
        }
    }
}

impl Pointer {
    fn words(&self, places: &SystemPlaces) -> Vec<String> {
        let mut words = vec![format!(
            "{} is an older install's pointer to its archive; this version does not need it. It \
             says:",
            places.old_pointer().display()
        )];
        words.extend(shown(&self.text).iter().map(|line| format!("  {line}")));
        words.push(match &self.names {
            Pointed::NoArchive => "No archive is in that folder.".to_string(),
            Pointed::NotKnown(why) => {
                format!("Whether an archive is behind it is not known: {why}.")
            }
        });
        words
    }
}

fn remove_pointer(places: &SystemPlaces) -> Action {
    Action::remove(&places.old_pointer(), "the older install's pointer")
}

fn old_rule_file(places: &SystemPlaces) -> PathBuf {
    places.sudoers_file().with_file_name(OLD_RULE)
}

fn remove_old_rule(places: &SystemPlaces) -> Action {
    Action::remove(
        &old_rule_file(places),
        "the older install's wider sudo rule",
    )
}

fn old_rule_words(text: &str, places: &SystemPlaces) -> Vec<String> {
    let mut words = vec![format!(
        "{} is an older install's sudo rule. It says:",
        old_rule_file(places).display()
    )];
    words.extend(shown(text).iter().map(|line| format!("  {line}")));
    if !only_the_old_rule(text) {
        words.push("It says more than an older install wrote.".to_string());
    }
    words
}

/// Show `actions`' root lines and ask. Enter, and `--yes`, take `default`.
fn agreed(
    cx: &mut Cx,
    actions: &[Action],
    question: &str,
    default: bool,
) -> Result<bool, StepError> {
    let lines = all_lines(cx, actions);
    if default {
        return cx.consent(&lines, question);
    }
    for line in lines {
        cx.say(&format!("    {line}"));
    }
    cx.confirm(question, false)
}

fn say_all(cx: &Cx, words: &[String]) {
    for line in words {
        cx.say(&format!("  {line}"));
    }
}

fn correct_the_folder(cx: &mut Cx, found: &Found) -> Result<(), StepError> {
    let actions = found.folder_actions(&cx.places);
    let Folder::Correct { roots } = found.folder else {
        return Ok(());
    };
    let dir = cx.places.config_dir();
    cx.say(&format!("  {}.", found.folder_words(&cx.places)));
    if agreed(cx, &actions, "Correct it, as root?", true)? {
        return apply_all(cx, &actions);
    }
    let dir = dir.display();
    Err(StepError::Declined {
        what: if roots {
            format!(
                "{dir} is still root's, and no step after this one can run until it is \
                 {SERVICE_USER}'s"
            )
        } else {
            format!(
                "{dir} has another group or mode than the package gave it, and the config that \
                 step 3 writes there takes its group from it: members of {OPS_GROUP} could not \
                 read it"
            )
        },
    })
}

fn offer_to_remove_the_pointer(cx: &mut Cx, pointer: &Pointer) -> Result<(), StepError> {
    let words = pointer.words(&cx.places);
    say_all(cx, &words);
    let action = [remove_pointer(&cx.places)];
    let default = pointer.names == Pointed::NoArchive;
    if agreed(cx, &action, "Remove the pointer, as root?", default)? {
        return apply_all(cx, &action);
    }
    let file = cx.places.old_pointer();
    cx.say(&format!(
        "  Left as it is: {} (`sudo rm {}` removes it).",
        file.display(),
        file.display()
    ));
    Ok(())
}

/// The operator's login and the operators' sudo right, behind one yes. Gives
/// whether the right is in force afterwards.
fn login_and_sudo(cx: &mut Cx, found: &Found) -> Result<bool, StepError> {
    let want = match &found.sudo.want {
        Some(want) => want.value,
        None => {
            say_all(
                cx,
                &[
                    format!(
                        "Members of {OPS_GROUP} may be let run tapectl, and nothing else, as \
                         {SERVICE_USER} without a password."
                    ),
                    "With it, a command that follows a long write does not wait at a password \
                     prompt. It gives no right as root."
                        .to_string(),
                ],
            );
            cx.confirm("Let them?", false)?
        }
    };
    let another = found.sudo.another_words(&cx.places);
    let mut keep = false;
    if !another.is_empty() {
        say_all(cx, &another);
        let question = if want {
            "Put setup's rule in its place?"
        } else {
            "Remove it?"
        };
        keep = !cx.confirm(question, false)?;
        if keep {
            let file = cx.places.sudoers_file();
            cx.say(&format!(
                "  Left as it is: {} (`sudo rm {}` removes it).",
                file.display(),
                file.display()
            ));
        }
    }
    let join = found.login_action();
    let mut actions: Vec<Action> = join.iter().cloned().collect();
    if !keep {
        actions.extend(found.sudo_actions(want, &cx.places));
    }
    let in_force = if keep { found.sudo.in_force() } else { want };
    if actions.is_empty() {
        return Ok(in_force);
    }
    if join.is_some() {
        cx.say(&format!(
            "  {} joins {OPS_GROUP}, whose members read the config and the logs.",
            found.login
        ));
    }
    if !keep {
        let words = found.sudo_words(want, &cx.places);
        say_all(cx, &words);
    }
    if !agreed(cx, &actions, "Do this, as root?", true)? {
        if join.is_some() {
            cx.say(&format!(
                "  Not done: {} is not in {OPS_GROUP}.",
                found.login
            ));
        }
        if !keep && !found.sudo.done(want) {
            cx.say("  Not done: the operators' sudo right is as it was.");
        }
        return Ok(found.sudo.in_force());
    }
    apply_all(cx, &actions)?;
    if join.is_some() {
        cx.say(&format!(
            "  {} is in {OPS_GROUP} from the next login on: log out and in again when setup is \
             done. A running tmux keeps the old groups, so end it first (`exit` in each of \
             its windows). This run goes on without it.",
            found.login
        ));
        let dir = cx.places.config_dir();
        if let Some(file) = cx.answers.answers_file.as_ref() {
            if file.as_path().starts_with(&dir) {
                cx.say(&format!(
                    "  Until then {} cannot read {file} either: only members enter {}.",
                    found.login,
                    dir.display()
                ));
            }
        }
    }
    Ok(in_force)
}

fn offer_to_remove_the_old_rule(
    cx: &mut Cx,
    text: &str,
    right_in_force: bool,
) -> Result<(), StepError> {
    let words = old_rule_words(text, &cx.places);
    say_all(cx, &words);
    cx.say(&if right_in_force {
        format!(
            "  The right of {OPS_GROUP} takes its place: for tapectl alone, and from the next \
             login on."
        )
    } else {
        format!("  Without it, `sudo -u {SERVICE_USER}` asks for a password.")
    });
    let action = [remove_old_rule(&cx.places)];
    if agreed(
        cx,
        &action,
        "Remove the old rule, as root?",
        only_the_old_rule(text),
    )? {
        return apply_all(cx, &action);
    }
    let file = old_rule_file(&cx.places);
    cx.say(&format!(
        "  Left as it is: {} (`sudo rm {}` removes it).",
        file.display(),
        file.display()
    ));
    Ok(())
}

impl Step for HostStep {
    fn name(&self) -> &'static str {
        "host"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        match look(cx) {
            Ok(found) if found.done() => Ok(StepState::Done(found.done_note(cx))),
            Ok(found) => Ok(StepState::Todo(found.plan(cx))),
            Err(Stop::Refused(why)) => Ok(StepState::Todo(vec![format!("stop here: {why}")])),
            Err(Stop::Failed(e)) => Err(e),
        }
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let found = match look(cx) {
            Ok(found) => found,
            Err(Stop::Refused(why)) => return Err(StepError::refused(why)),
            Err(Stop::Failed(e)) => return Err(e),
        };
        if let Some(left) = found.folder_left(&cx.places) {
            cx.say(&format!("  {left}."));
        }
        correct_the_folder(cx, &found)?;
        if let Some(pointer) = &found.pointer {
            offer_to_remove_the_pointer(cx, pointer)?;
        }
        let right_in_force = login_and_sudo(cx, &found)?;
        // Last: the rule that takes its place is live by now.
        if let Some(text) = &found.old_rule {
            offer_to_remove_the_old_rule(cx, text, right_in_force)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::answers::{Resolved, SystemFlags};
    use super::super::super::host::{Account, Call, FakeHost, GroupEntry, Host, Output};
    use super::super::super::state::{ConfigFacts, PathsFacts};
    use super::super::super::transcript::Transcript;
    use super::super::super::values::CheckedPath;
    use super::super::super::{drive, SetupError, STATE_ARGS};
    use super::*;
    use crate::setup::{Ask, Facts};

    const RULE: &str = "%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl\n";
    const OLD: &str = "op ALL=(tapectl) NOPASSWD: ALL\n";
    const LOOK: &str = "+ sudo stat -c %n / ";

    struct World {
        host: FakeHost,
        state: ArchiveState,
        flags: SystemFlags,
        from_file: Option<bool>,
        answers_file: Option<&'static str>,
        mode: Mode,
        input: &'static str,
        groups: Vec<String>,
        said: Transcript,
    }

    impl World {
        /// The package is installed, and nothing else was done.
        fn fresh() -> World {
            let said = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(said.clone());
            for (name, uid) in [("tapectl", 990), ("op", 1000)] {
                host.with_user(Account {
                    name: name.into(),
                    uid,
                    gid: uid,
                    home: "/".into(),
                    shell: "/bin/sh".into(),
                });
            }
            let mut world = World {
                host,
                state: ArchiveState::default(),
                flags: SystemFlags::default(),
                from_file: None,
                answers_file: None,
                mode: Mode::Ask,
                input: "",
                groups: vec!["op".into()],
                said,
            };
            world.group("tapectl", 990, &[]);
            world.group("tapectl-ops", 989, &[]);
            for (dir, gid, mode) in [
                ("/etc/tapectl", 989, 0o2750),
                ("/var/lib/tapectl", 990, 0o700),
                ("/var/log/tapectl", 989, 0o2750),
                ("/var/cache/tapectl", 989, 0o2750),
            ] {
                world.host.with_stat(dir, FileStat::dir(990, gid, mode));
            }
            world
                .host
                .with_stat("/usr/lib/tapectl", FileStat::dir(0, 0, 0o755));
            for file in [
                "/usr/bin/tapectl",
                "/usr/bin/tapectl-op",
                "/usr/lib/tmpfiles.d/tapectl.conf",
                "/usr/lib/systemd/system/tapectl-audit.service",
                "/usr/lib/systemd/system/tapectl-audit.timer",
                "/usr/lib/systemd/system/tapectl-backup.service",
                "/usr/lib/systemd/system/tapectl-backup.timer",
                "/usr/lib/systemd/system/tapectl-drive-poll.service",
                "/usr/lib/systemd/system/tapectl-drive-poll.timer",
            ] {
                world.host.with_file(file, "");
            }
            world
        }

        /// Step 1 is done, with the sudo right `sudo`.
        fn finished(sudo: bool) -> World {
            let mut world = World::fresh();
            world.group("tapectl-ops", 989, &["op"]);
            world.groups.push("tapectl-ops".into());
            world.record(sudo);
            if sudo {
                // Root's, 0440: only root reads it.
                let file = "/etc/sudoers.d/tapectl-ops";
                world.host.with_stat(file, FileStat::file(0, 0, 0o440));
                world
                    .host
                    .script_root_look(&["cat", file], Output::ok(RULE));
            }
            world
        }

        /// What `first-run.sh` left: `/etc/tapectl` is root's.
        fn roots_folder() -> World {
            let mut world = World::fresh();
            world
                .host
                .with_stat("/etc/tapectl", FileStat::dir(0, 0, 0o755));
            let chown = ["chown", "tapectl:tapectl-ops", "/etc/tapectl"];
            world.root(&chown);
            world
                .host
                .root_makes(&chown, "/etc/tapectl", FileStat::dir(990, 989, 0o755));
            let chmod = ["chmod", "2750", "/etc/tapectl"];
            world.root(&chmod);
            world
                .host
                .root_makes(&chmod, "/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            world
        }

        fn group(&mut self, name: &str, gid: u32, members: &[&str]) {
            self.host.with_group(GroupEntry {
                name: name.into(),
                gid,
                members: members.iter().map(|m| m.to_string()).collect(),
            });
        }

        fn record(&mut self, sudo: bool) {
            self.host.with_file(
                "/etc/default/tapectl",
                format!("# mine\nTAPECTL_OPERATOR_SUDO={}\n", yes_no(sudo)),
            );
        }

        fn root(&mut self, argv: &[&str]) {
            self.host.script_root(argv, Output::ok(""));
        }

        /// The old pointer, in a folder that is the service user's.
        fn pointer(&mut self, text: &str) {
            self.state.old_pointer = Some(text.to_string());
            self.root(&["rm", "/etc/tapectl/home"]);
        }

        fn old_rule(&mut self, text: &str) {
            self.host.with_stat(
                "/etc/sudoers.d/tapectl-operator",
                FileStat::file(0, 0, 0o440),
            );
            self.host.script_root_look(
                &["cat", "/etc/sudoers.d/tapectl-operator"],
                Output::ok(text),
            );
            self.root(&["rm", "/etc/sudoers.d/tapectl-operator"]);
        }

        fn with<T>(&mut self, body: impl FnOnce(&mut Cx) -> T) -> T {
            self.host.set_non_interactive(self.mode == Mode::Yes);
            self.host
                .script_service(&STATE_ARGS, Output::ok(self.state.to_json()));
            let places = SystemPlaces::host();
            let defaults = self.host.read(&places.defaults_file());
            let mut answers = Resolved::resolve(
                &self.flags,
                None,
                &OnHost::read(&self.state, defaults.as_deref()),
                &places,
                "op",
            )
            .unwrap();
            if let Some(value) = self.from_file {
                answers.operator_sudo = Some(Answer {
                    value,
                    source: Source::File,
                });
            }
            answers.answers_file = self
                .answers_file
                .map(|f| CheckedPath::new("--answers", f).unwrap());
            let facts = Facts {
                user: "op".into(),
                euid: 1000,
                user_home: "/home/op".into(),
                groups: self.groups.clone(),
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
                state: if service_side == ServiceSide::Ready {
                    self.state.clone()
                } else {
                    ArchiveState::default()
                },
                service_side,
                transcript: self.said.clone(),
                version: "2.6.0".into(),
            })
        }

        /// The step, as the driver runs it.
        fn run(&mut self) -> Result<(), SetupError> {
            self.with(|cx| drive(&[Box::new(HostStep)], cx, None))
        }

        fn state(&mut self) -> StepState {
            self.with(|cx| HostStep.state(cx)).unwrap()
        }

        /// The refusal of a run, which has changed nothing.
        fn refused(&mut self) -> HostRefusal {
            let err = self.with(|cx| HostStep.run(cx)).unwrap_err();
            assert_eq!(self.changes(), Vec::<String>::new());
            let refusal = err.refusal::<HostRefusal>().expect("a refusal").clone();
            // A dry run says the same and goes on.
            let mode = std::mem::replace(&mut self.mode, Mode::DryRun);
            if mode != Mode::Yes {
                assert_eq!(
                    self.state(),
                    StepState::Todo(vec![format!("stop here: {refusal}")])
                );
            }
            self.mode = mode;
            refusal
        }

        /// Every line but the reading of the archive's state and of the
        /// operators' rule.
        fn lines(&self) -> Vec<String> {
            self.host
                .lines()
                .into_iter()
                .filter(|line| !line.ends_with("setup-service state"))
                .filter(|line| !line.ends_with(" cat /etc/sudoers.d/tapectl-ops"))
                .collect()
        }

        /// The lines that change something.
        fn changes(&self) -> Vec<String> {
            let lines = self.host.lines();
            let calls = self.host.calls().iter();
            calls
                .zip(lines)
                .filter(|(call, _)| {
                    matches!(
                        call,
                        Call::Root { .. } | Call::InstallCheck { .. } | Call::RootInstall { .. }
                    )
                })
                .map(|(_, line)| line)
                .collect()
        }

        fn says(&self, words: &str) -> bool {
            self.said.text().contains(words)
        }

        fn defaults(&self) -> Option<String> {
            self.host.read(Path::new("/etc/default/tapectl"))
        }
    }

    const USERMOD: [&str; 4] = ["usermod", "-aG", "tapectl-ops", "op"];
    const JOIN: &str = "sudo usermod -aG tapectl-ops op";
    const CHECK: &str = "sudo visudo -cf <temporary file>";
    const INSTALL: &str =
        "sudo install -m 0440 -o root -g root <temporary file> /etc/sudoers.d/tapectl-ops";
    const RECORD: &str =
        "sudo install -m 0644 -o root -g root <temporary file> /etc/default/tapectl";

    #[test]
    fn a_fresh_host_with_a_yes_gets_the_group_the_rule_and_the_record_in_order() {
        let mut world = World::fresh();
        world.root(&USERMOD);
        world.input = "y\n\n";
        world.run().unwrap();
        assert_eq!(world.lines(), [JOIN, CHECK, INSTALL, RECORD]);
        let rule = &world.host.installed()[Path::new("/etc/sudoers.d/tapectl-ops")];
        assert_eq!(
            (rule.content.as_str(), rule.mode, rule.owner.as_str()),
            (RULE, 0o440, "root")
        );
        assert!(world
            .defaults()
            .unwrap()
            .ends_with("\nTAPECTL_OPERATOR_SUDO=yes\n"));
        // The lines were shown whole, once, before the first ran.
        let said = world.said.lines();
        let shown = said
            .iter()
            .position(|l| l == &format!("    {JOIN}"))
            .unwrap();
        let ran = said.iter().position(|l| l == &format!("+ {JOIN}")).unwrap();
        assert!(shown < ran);
        for line in [CHECK, INSTALL, RECORD] {
            let at = said.iter().position(|l| l == &format!("    {line}"));
            assert!(at.unwrap() < ran, "{line}");
        }
        assert_eq!(said.iter().filter(|l| l.contains("as root?: ")).count(), 1);
        assert!(world.says("next login") && world.says("goes on without it"));
    }

    #[test]
    fn enter_at_the_sudo_question_is_a_no_and_is_recorded() {
        let mut world = World::fresh();
        world.root(&USERMOD);
        world.input = "\n\n";
        world.run().unwrap();
        assert_eq!(world.lines(), [JOIN, RECORD]);
        assert!(world
            .defaults()
            .unwrap()
            .ends_with("\nTAPECTL_OPERATOR_SUDO=no\n"));
    }

    #[test]
    fn a_no_to_roots_lines_changes_nothing_and_goes_on() {
        let mut world = World::fresh();
        world.input = "y\nn\n";
        world.run().unwrap();
        assert_eq!(world.lines(), Vec::<String>::new());
        assert!(world.says("Not done: op is not in tapectl-ops."));
        assert!(world.says("Not done: the operators' sudo right is as it was."));
    }

    #[test]
    fn a_finished_host_is_done_in_one_line_and_changes_nothing() {
        for (sudo, note) in [
            (true, "op is in tapectl-ops, with the sudo right"),
            (false, "op is in tapectl-ops, without the sudo right"),
        ] {
            for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
                let mut world = World::finished(sudo);
                world.mode = mode;
                world.run().unwrap();
                assert_eq!(world.lines(), Vec::<String>::new());
                assert!(world.says(&format!("already done: the package is whole; {note}\n")));
            }
        }
        // A member whose login began before says so.
        let mut world = World::finished(true);
        world.groups.pop();
        let StepState::Done(note) = world.state() else {
            panic!("not done");
        };
        assert!(note.ends_with("(from your next login)"), "{note}");
        // The primary group counts too.
        let mut world = World::finished(true);
        world.group("tapectl-ops", 1000, &[]);
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(990, 1000, 0o2750));
        assert!(matches!(world.state(), StepState::Done(_)));
    }

    #[test]
    fn a_half_done_host_gets_only_what_is_left() {
        // The rule is live and was not recorded: the file is the answer.
        let mut world = World::finished(true);
        world.host.remove(Path::new("/etc/default/tapectl"));
        world.mode = Mode::Yes;
        world.run().unwrap();
        assert_eq!(world.lines(), [RECORD.replace("sudo ", "sudo -n ")]);
        // Recorded, and the file is gone.
        let mut world = World::finished(false);
        world.record(true);
        world.input = "\n";
        world.run().unwrap();
        assert_eq!(world.lines(), [CHECK, INSTALL]);
        // A no that was recorded before its file went.
        let mut world = World::finished(true);
        world.record(false);
        world.root(&["rm", "/etc/sudoers.d/tapectl-ops"]);
        world.input = "\n";
        world.run().unwrap();
        assert_eq!(world.lines(), ["sudo rm /etc/sudoers.d/tapectl-ops"]);
        // Only the login.
        let mut world = World::finished(false);
        world.group("tapectl-ops", 989, &["someone"]);
        world.root(&USERMOD);
        world.input = "\n";
        world.run().unwrap();
        assert_eq!(world.lines(), [JOIN]);
    }

    #[test]
    fn the_other_answer_changes_the_right_and_says_so() {
        let mut world = World::finished(true);
        world.root(&["rm", "/etc/sudoers.d/tapectl-ops"]);
        world.flags.operator_sudo = Some(false);
        world.input = "\n";
        world.run().unwrap();
        // The no is recorded first: a run stopped between leaves the no.
        assert_eq!(
            world.lines(),
            [RECORD, "sudo rm /etc/sudoers.d/tapectl-ops"]
        );
        assert!(world.says("was yes on this host and becomes no."));
        assert_eq!(
            world.defaults().unwrap(),
            "# mine\nTAPECTL_OPERATOR_SUDO=no\n"
        );

        let mut world = World::finished(false);
        world.mode = Mode::Yes;
        world.flags.operator_sudo = Some(true);
        world.run().unwrap();
        let yes = |line: &str| line.replacen("sudo ", "sudo -n ", 1);
        assert_eq!(world.lines(), [yes(CHECK), yes(INSTALL), yes(RECORD)]);
        assert!(world.says("was no on this host and becomes yes."));
    }

    #[test]
    fn yes_never_decides_the_sudo_right_nor_changes_it_for_the_file() {
        let mut world = World::fresh();
        world.mode = Mode::Yes;
        assert_eq!(world.refused(), HostRefusal::NoSudoAnswer);
        // A file answers a host that has none...
        world.from_file = Some(false);
        world.root(&USERMOD);
        world.run().unwrap();
        assert!(world.says("TAPECTL_OPERATOR_SUDO=no"));
        // ...and does not change one that has.
        for had in [true, false] {
            let mut world = World::finished(had);
            world.mode = Mode::Yes;
            world.from_file = Some(!had);
            assert_eq!(world.refused(), HostRefusal::SudoAnswerFromFile { had });
            world.from_file = Some(had);
            world.run().unwrap();
            assert_eq!(world.changes(), Vec::<String>::new());
        }
    }

    #[test]
    fn a_rule_visudo_refuses_is_not_recorded() {
        let mut world = World::finished(false);
        world.flags.operator_sudo = Some(true);
        world
            .host
            .fail_install_check("/etc/sudoers.d/tapectl-ops", 1);
        world.input = "\n";
        assert!(matches!(
            world.with(|cx| HostStep.run(cx)),
            Err(StepError::Host(HostError::CheckFailed { status: 1, .. }))
        ));
        assert_eq!(world.lines(), [CHECK]);
        assert!(world.defaults().unwrap().ends_with("=no\n"));
    }

    #[test]
    fn a_dry_run_prints_every_line_and_runs_none() {
        let mut world = World::roots_folder();
        world.mode = Mode::DryRun;
        world.run().unwrap();
        assert_eq!(world.lines(), Vec::<String>::new());
        for line in [
            "  would: sudo chown tapectl:tapectl-ops /etc/tapectl\n",
            "  would: sudo chmod 2750 /etc/tapectl\n",
            "  would: sudo usermod -aG tapectl-ops op\n",
            "  would: ask whether members of tapectl-ops may run tapectl as tapectl",
        ] {
            assert!(world.says(line), "{line:?} in {}", world.said.text());
        }
        let mut world = World::fresh();
        world.mode = Mode::DryRun;
        world.flags.operator_sudo = Some(true);
        world.old_rule(OLD);
        world.run().unwrap();
        // It looks as root, and changes nothing.
        assert_eq!(world.changes(), Vec::<String>::new());
        for line in [JOIN, CHECK, INSTALL, RECORD] {
            assert!(world.says(&format!("  would: {line}\n")), "{line}");
        }
        assert!(world.says("  would: sudo rm /etc/sudoers.d/tapectl-operator\n"));
        assert!(world.says("  would:   op ALL=(tapectl) NOPASSWD: ALL\n"));
    }

    #[test]
    fn everything_the_package_lacks_is_named_at_once() {
        let mut world = World::fresh();
        world.host = FakeHost::new(SystemPlaces::host());
        let refusal = world.refused();
        let said = refusal.to_string();
        let HostRefusal::PackageIncomplete { missing, .. } = refusal else {
            panic!("{refusal:?}");
        };
        assert_eq!(
            missing,
            [
                "the account tapectl",
                "the group tapectl",
                "the group tapectl-ops",
                "/etc/tapectl",
                "/var/lib/tapectl",
                "/var/log/tapectl",
                "/var/cache/tapectl",
                "/usr/bin/tapectl",
                "/usr/bin/tapectl-op",
                "/usr/lib/tmpfiles.d/tapectl.conf",
                "/usr/lib/systemd/system/tapectl-audit.service",
                "/usr/lib/systemd/system/tapectl-audit.timer",
                "/usr/lib/systemd/system/tapectl-backup.service",
                "/usr/lib/systemd/system/tapectl-backup.timer",
                "/usr/lib/systemd/system/tapectl-drive-poll.service",
                "/usr/lib/systemd/system/tapectl-drive-poll.timer",
                "/usr/lib/tapectl",
            ]
        );
        assert!(
            said.contains("sudo dpkg -i tapectl_2.6.0_amd64.deb"),
            "{said}"
        );
    }

    #[test]
    fn what_a_reinstall_would_leave_has_a_way_out_of_its_own() {
        let mut world = World::fresh();
        world.host.remove(Path::new("/usr/bin/tapectl-op"));
        world
            .host
            .with_stat("/etc/tapectl", FileStat::file(0, 0, 0o644));
        assert_eq!(
            world.refused(),
            HostRefusal::InTheWay {
                path: "/etc/tapectl".into(),
                kind: "a folder"
            }
        );
        let mut world = World::fresh();
        world
            .host
            .with_stat("/var/cache/tapectl", FileStat::dir(0, 0, 0o755));
        let refusal = world.refused();
        assert!(refusal
            .to_string()
            .contains("`sudo chown tapectl:tapectl-ops /var/cache/tapectl`"));
        assert!(matches!(
            refusal,
            HostRefusal::FolderOfAnother { owner: 0, .. }
        ));
    }

    #[test]
    fn a_login_that_is_no_account_is_refused() {
        let mut world = World::fresh();
        world.flags.operator_login = Some("nobody-here".into());
        assert_eq!(
            world.refused(),
            HostRefusal::NoSuchLogin {
                login: "nobody-here".into()
            }
        );
    }

    #[test]
    fn a_folder_that_is_roots_is_corrected_and_its_answers_file_left() {
        let mut world = World::roots_folder();
        world.root(&USERMOD);
        world.host.with_file("/etc/tapectl/home2.toml", "");
        world.answers_file = Some("/etc/tapectl/home2.toml");
        world.flags.operator_sudo = Some(false);
        world.input = "\n\n";
        world.run().unwrap();
        assert_eq!(
            world.lines(),
            [
                "sudo chown tapectl:tapectl-ops /etc/tapectl",
                "sudo chmod 2750 /etc/tapectl",
                JOIN,
                RECORD
            ]
        );
        assert!(world.says("Until then op cannot read /etc/tapectl/home2.toml either"));

        let mut world = World::roots_folder();
        world.input = "n\n";
        assert!(matches!(
            world.with(|cx| HostStep.run(cx)),
            Err(StepError::Declined { .. })
        ));
        assert_eq!(world.lines(), Vec::<String>::new());
    }

    #[test]
    fn a_correction_stopped_half_way_is_finished() {
        let mut world = World::finished(true);
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o755));
        world.root(&["chown", "tapectl:tapectl-ops", "/etc/tapectl"]);
        world.root(&["chmod", "2750", "/etc/tapectl"]);
        world.input = "\n";
        world.run().unwrap();
        assert_eq!(world.changes().len(), 2);
        // Beside a config it is named, and nothing is changed.
        let mut world = World::finished(true);
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o755));
        world.state.config = ConfigState::Loaded(Box::<ConfigFacts>::default());
        let StepState::Done(note) = world.state() else {
            panic!("not done");
        };
        assert!(note.contains("sudo chmod 2750 /etc/tapectl"), "{note}");
        // It is named when something else is left to do, too.
        world.group("tapectl-ops", 989, &[]);
        world.root(&USERMOD);
        world.input = "\n";
        world.run().unwrap();
        assert_eq!(world.lines(), [JOIN]);
        assert!(world.says("`sudo chmod 2750 /etc/tapectl`."));
        let StepState::Todo(plan) = world.state() else {
            panic!("done");
        };
        assert!(plan[0].contains("`sudo chmod 2750 /etc/tapectl`"));
    }

    #[test]
    fn a_folder_with_a_config_or_of_a_third_account_is_never_changed() {
        let mut world = World::roots_folder();
        world.host.with_file("/etc/tapectl/config.toml", "");
        let refusal = world.refused();
        let said = refusal.to_string();
        assert!(matches!(
            refusal,
            HostRefusal::FolderHoldsConfig { owner: 0, .. }
        ));
        for way_out in [
            "`sudo chown tapectl:tapectl-ops /etc/tapectl /etc/tapectl/config.toml`",
            "`sudo chmod 0640 /etc/tapectl/config.toml`",
            "`sudo chmod 2750 /etc/tapectl`",
        ] {
            assert!(said.contains(way_out), "{said}");
        }
        // The same when only root may see it.
        let mut world = World::roots_folder();
        world.host.close_dir("/etc/tapectl");
        world.host.script_root_look(
            &[
                "stat",
                "-c",
                "%n",
                "/",
                "/etc/tapectl/config.toml",
                "/etc/tapectl/home",
            ],
            Output::exited(1, "/\n/etc/tapectl/config.toml\n"),
        );
        assert!(matches!(
            world.refused(),
            HostRefusal::FolderHoldsConfig { .. }
        ));

        let mut link = FileStat::dir(0, 0, 0o755);
        link.symlink = true;
        for stat in [FileStat::dir(1000, 1000, 0o755), link] {
            let mut world = World::roots_folder();
            world.host.with_stat("/etc/tapectl", stat);
            assert!(matches!(
                world.refused(),
                HostRefusal::FolderNotUnderstood { .. }
            ));
        }
    }

    /// sudo exits 1 for a wrong password, and `stat` for a file that is not
    /// there: the first is no answer.
    #[test]
    fn a_look_that_failed_is_not_taken_for_nothing_there() {
        let mut world = World::roots_folder();
        world.host.close_dir("/etc/tapectl");
        world.host.script_root_look(
            &[
                "stat",
                "-c",
                "%n",
                "/",
                "/etc/tapectl/config.toml",
                "/etc/tapectl/home",
            ],
            Output::exited(1, ""),
        );
        assert!(matches!(
            world.with(|cx| HostStep.run(cx)),
            Err(StepError::CommandFailed { status: 1, .. })
        ));
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says(LOOK));
    }

    /// The looks at the folder the pointer names, as root.
    const OLD_HOME_LOOK: [&str; 7] = [
        "stat",
        "-c",
        "%n",
        "/",
        "/old/home",
        "/old/home/tapectl.db",
        "/old/home/keys",
    ];

    #[test]
    fn a_pointer_to_an_archive_stops_the_step_and_nothing_is_changed() {
        let mut world = World::finished(true);
        world.pointer("/old/home\n");
        world.host.close_dir("/old");
        world.host.script_root_look(
            &OLD_HOME_LOOK,
            Output::exited(1, "/\n/old/home\n/old/home/tapectl.db\n"),
        );
        let refusal = world.refused();
        assert_eq!(
            refusal,
            HostRefusal::PointerNamesAnArchive {
                pointer: "/etc/tapectl/home".into(),
                archive: "/old/home".into(),
                moved: false,
                doc: "/usr/share/doc/tapectl/install.md".into(),
            }
        );
        assert!(refusal
            .to_string()
            .contains("A host the old script installed"));
        // Once the config names it, the way out is the pointer's removal.
        world.state.paths = Some(PathsFacts {
            state: Some("/old/home".into()),
            logs: None,
        });
        let refusal = world.refused();
        assert!(matches!(
            refusal,
            HostRefusal::PointerNamesAnArchive { moved: true, .. }
        ));
        assert!(refusal
            .to_string()
            .contains("already, so only the pointer is left over: `sudo rm /etc/tapectl/home`"));
        // Keys with no catalog are an archive too.
        let mut world = World::finished(true);
        world.pointer("/old/home\n");
        for dir in ["/old/home", "/old/home/keys"] {
            world.host.with_stat(dir, FileStat::dir(990, 990, 0o700));
        }
        assert!(matches!(
            world.refused(),
            HostRefusal::PointerNamesAnArchive { .. }
        ));
    }

    #[test]
    fn a_pointer_with_no_archive_behind_it_goes_after_a_yes() {
        let world = |input| {
            let mut world = World::finished(true);
            world.pointer("/old/home\n");
            world
                .host
                .with_stat("/old/home", FileStat::dir(990, 990, 0o700));
            world.input = input;
            world
        };
        let mut yes = world("\n");
        yes.run().unwrap();
        assert_eq!(yes.lines(), ["sudo rm /etc/tapectl/home"]);
        assert!(yes.says("    /old/home\n"));
        let mut no = world("n\n");
        no.run().unwrap();
        assert_eq!(no.lines(), Vec::<String>::new());
        assert!(no.says("Left as it is: /etc/tapectl/home"));
    }

    /// A folder that is not there may be on a filesystem that is not
    /// mounted: only a typed yes removes the pointer then.
    #[test]
    fn a_pointer_that_cannot_be_judged_goes_only_after_a_typed_yes() {
        for text in ["/old/home\n", "old/home\n", "/a\n/b\n", ""] {
            for (mode, input, removed) in [
                (Mode::Ask, "\n", false),
                (Mode::Yes, "", false),
                (Mode::Ask, "y\n", true),
            ] {
                let mut world = World::finished(true);
                world.pointer(text);
                world.mode = mode;
                world.input = input;
                world.run().unwrap();
                assert_eq!(
                    world.lines().len(),
                    usize::from(removed),
                    "{text:?} {mode:?}"
                );
                assert!(world.says("Whether an archive is behind it is not known"));
            }
        }
    }

    #[test]
    fn a_pointer_in_roots_folder_is_read_there() {
        let mut world = World::roots_folder();
        world.host.with_file("/etc/tapectl/home", "/old/home\n");
        world.host.with_file("/old/home/tapectl.db", "");
        assert!(matches!(
            world.refused(),
            HostRefusal::PointerNamesAnArchive { .. }
        ));
    }

    #[test]
    fn the_old_sudo_rule_is_shown_and_goes_last_after_a_yes_of_its_own() {
        let mut world = World::fresh();
        world.root(&USERMOD);
        world.old_rule(OLD);
        world.flags.operator_sudo = Some(true);
        world.input = "\n\n";
        world.run().unwrap();
        assert_eq!(
            world.changes(),
            [
                JOIN,
                CHECK,
                INSTALL,
                RECORD,
                "sudo rm /etc/sudoers.d/tapectl-operator"
            ]
        );
        assert!(world.says("    op ALL=(tapectl) NOPASSWD: ALL\n"));

        let mut world = World::finished(true);
        world.old_rule(OLD);
        world.input = "n\n";
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says("Left as it is: /etc/sudoers.d/tapectl-operator"));

        // One that says more than an older install wrote needs a typed yes.
        for more in [
            "op ALL=(ALL) ALL\n",
            "op ALL=(tapectl) NOPASSWD: ALL, (root) ALL\n",
            "#1000 ALL=(ALL) ALL\n",
            "#includedir /etc/x\n",
        ] {
            let mut world = World::finished(true);
            world.mode = Mode::Yes;
            world.old_rule(&format!("{OLD}{more}"));
            world.run().unwrap();
            assert_eq!(world.changes(), Vec::<String>::new());
            assert!(world.says("It says more than an older install wrote."));
        }
    }

    /// A finished host whose sudoers file was changed to `text`.
    fn another_rule(text: &str) -> World {
        let mut world = World::finished(true);
        world.host.with_file("/etc/sudoers.d/tapectl-ops", text);
        world
    }

    #[test]
    fn a_sudoers_file_that_is_not_setups_is_no_right_and_goes_only_after_a_typed_yes() {
        const WIDER: &str = "%tapectl-ops ALL=(ALL) NOPASSWD: ALL\n";
        // Comments change nothing; anything else does.
        let mut world = another_rule(&format!("# setup's\n\n{RULE}"));
        assert!(matches!(world.state(), StepState::Done(_)));
        let twice = format!("{RULE}{WIDER}");
        for text in ["", "# %tapectl-ops\n", WIDER, &twice, "#includedir /x\n"] {
            let mut world = another_rule(text);
            assert!(matches!(world.state(), StepState::Todo(_)), "{text:?}");
            // Enter leaves it.
            world.input = "\n";
            world.run().unwrap();
            assert_eq!(world.changes(), Vec::<String>::new());
            assert!(world.says("Left as it is: /etc/sudoers.d/tapectl-ops"));
            // --yes stops, whatever it was given.
            world.mode = Mode::Yes;
            world.flags.operator_sudo = Some(true);
            assert_eq!(
                world.refused(),
                HostRefusal::AnotherRule {
                    file: "/etc/sudoers.d/tapectl-ops".into()
                }
            );
        }
        // Shown, and replaced after a yes of its own.
        let mut world = another_rule(WIDER);
        world.input = "y\n\n";
        world.run().unwrap();
        assert_eq!(world.changes(), [CHECK, INSTALL]);
        assert!(world.says(&format!("    {WIDER}")));
        // Or removed.
        let mut world = another_rule(WIDER);
        world.root(&["rm", "/etc/sudoers.d/tapectl-ops"]);
        world.flags.operator_sudo = Some(false);
        world.input = "y\n\n";
        world.run().unwrap();
        assert_eq!(
            world.changes(),
            [RECORD, "sudo rm /etc/sudoers.d/tapectl-ops"]
        );
        // With no record it is no answer, and the older rule is not said to
        // be replaced by it.
        let mut world = another_rule("");
        world.host.remove(Path::new("/etc/default/tapectl"));
        world.old_rule(OLD);
        world.input = "y\n\nn\n";
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says("Let them?: yes"));
        assert!(world.says("Without it, `sudo -u tapectl` asks for a password."));
        // A dry run shows it too.
        let mut world = another_rule(WIDER);
        world.mode = Mode::DryRun;
        world.run().unwrap();
        assert!(world.says(&format!("  would:   {WIDER}")));
    }

    #[test]
    fn a_no_to_the_config_folders_group_stops_before_a_config_is_in_it() {
        let mut world = World::finished(true);
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(990, 990, 0o755));
        world.input = "n\n";
        let err = world.with(|cx| HostStep.run(cx)).unwrap_err();
        assert!(matches!(
            err,
            StepError::Declined { what } if what.contains("could not read it")
        ));
        assert_eq!(world.changes(), Vec::<String>::new());
        // Beside a config, the way out is the config's too.
        world.state.config = ConfigState::Loaded(Box::<ConfigFacts>::default());
        let StepState::Done(note) = world.state() else {
            panic!("not done");
        };
        for way_out in [
            "`sudo chgrp tapectl-ops /etc/tapectl /etc/tapectl/config.toml`",
            "`sudo chmod 0640 /etc/tapectl/config.toml`",
        ] {
            assert!(note.contains(way_out), "{note}");
        }
    }

    /// Step 3's advice for an archive that is to move
    /// (`an_archive_is_never_moved`) makes this folder again.
    #[test]
    fn the_packages_state_folder_is_needed_wherever_the_archive_is() {
        let mut world = World::finished(true);
        world.state.paths = Some(PathsFacts {
            state: Some("/data/tapectl".into()),
            logs: None,
        });
        assert!(matches!(world.state(), StepState::Done(_)));
        world.host.remove(Path::new("/var/lib/tapectl"));
        assert!(matches!(
            world.refused(),
            HostRefusal::PackageIncomplete { missing, .. } if missing == ["/var/lib/tapectl"]
        ));
    }

    #[test]
    fn a_closed_sudoers_folder_is_looked_at_as_root() {
        let look = [
            "stat",
            "-c",
            "%n",
            "/",
            "/etc/sudoers.d/tapectl-ops",
            "/etc/sudoers.d/tapectl-operator",
        ];
        let mut world = World::finished(true);
        world.host.close_dir("/etc/sudoers.d");
        world
            .host
            .script_root_look(&look, Output::exited(1, "/\n/etc/sudoers.d/tapectl-ops\n"));
        assert!(matches!(world.state(), StepState::Done(_)));
    }
}
