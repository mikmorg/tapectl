//! The startup path: which tapectl home an invocation operates on, and the
//! pre-subscriber `[logging]` peek that decides how loudly it talks.
//!
//! Extracted from `src/main.rs` (issue #228). It lived there as two private
//! `fn`s in the **bin** target, which put the single most consequential
//! resolution in the program — *which archive am I about to write to* —
//! beyond the reach of every test that does not spawn a subprocess with
//! bespoke environment. `CLAUDE.md` is explicit that `main.rs` is a thin
//! wrapper and logic belongs in the library; a path-precedence engine and a
//! second TOML parser are not dispatch.
//!
//! The shape that makes it testable is [`resolve_from`]: the environment
//! arrives as **parameters**, not as `std::env` reads, so the whole input
//! table is exercised by ordinary parallel unit tests with no `set_var`
//! (which is `unsafe` since Rust 2024 and racy in a threaded test binary
//! regardless). [`resolve`] is the thin wrapper that reads the real
//! environment and is the only impure thing here.
//!
//! ## Precedence
//!
//! `--home` > `TAPECTL_HOME` > `--config`'s parent directory > an existing
//! `$HOME/.tapectl` > the system config (below) > the system home pointer
//! (below) > `$HOME/.tapectl` as the place a new home will be made.
//!
//! ## `[paths]`: one folder, or a config that says where the rest is
//!
//! Each rung chooses a config file, and until 2.6.0 everything else was
//! beside it. Since 2.6.0 (ADR-0012 item 372,
//! `docs/design/v2.6-install-plan.md` 3.1 and 3.3) a config may carry a
//! `[paths]` table, and **after any rung has chosen the config file, that
//! table places the state folder and the session logs**
//! ([`TapectlPaths::with_layout`]). A config without the table, which is
//! every config written before 2.6.0, resolves exactly as it did: `--home
//! DIR`, `TAPECTL_HOME` and `--config FILE` mean what they meant. A table
//! without `state` leaves the home where the rung put it.
//!
//! Reading the table is the one thing here that can go wrong after a rung
//! has won, and a wrong answer is a different archive. So it is never a
//! guess: a config that is not TOML, a system config that is named and is
//! not there or cannot be read, a `[paths]` that is not the table it
//! must be, and a `state` folder that is not there (an unmounted
//! filesystem; never created) each leave [`Startup::layout_fault`] set, and
//! [`Startup::require_layout`] turns it into the typed refusal. It is a fact
//! on the `Startup` and not an error of [`resolve`] because two commands
//! must still run: `config check`, which names the fault, and `setup`,
//! which makes the missing folder. `main` knows which command it has;
//! nothing here reads the command line.
//!
//! One pair of flags is refused outright, for every command: `--home DIR`
//! with a `--config FILE` whose `[paths] state` is another folder names two
//! archives ([`LayoutRefusal::HomeAndConfigDisagree`]).
//!
//! The **system config** is `/etc/tapectl/config.toml`, the config of a
//! host the package installed. It is a rung of its own at the pointer's
//! rank and under the pointer's rules: used only when nothing above names a
//! home and this account has no `~/.tapectl`; never read as root, who is
//! refused on a host that has one ([`root_refusal_beside_system_config`]);
//! its location a parameter, `TAPECTL_SYSTEM_CONFIG`, read once in
//! [`resolve`]. A system config that cannot be read at all is a fault like
//! the others, not a fall-through to a fresh `~/.tapectl`. And an account
//! that has a `~/.tapectl` AND owns the state folder the system config
//! places is refused by name, unless the two are the same folder: two
//! archives would answer for the service user. Where that folder cannot be
//! asked (a config at fault, a filesystem not mounted), the owner of the
//! config is the one refused.
//!
//! The **system home pointer** (issue #437, ADR-0012 2026-10-15 item 62) is
//! `/etc/tapectl/home`: one absolute path, the service user's tapectl home,
//! written by the shell installer of tapectl 2.5 and before; a host set up
//! with the package has `/etc/tapectl/config.toml` instead. It is what
//! lets an `[ops] group` member run a plain `tapectl status` — their `$HOME`
//! is their own, not the service user's. It is consulted only when nothing
//! above it names a home AND this account has no `~/.tapectl` of its own, so
//! every invocation that resolved before it existed (the mhvtl gate's
//! `--config` isolation, a test's `HOME=<tmp>`, the service user itself)
//! resolves exactly as it did. Three rules keep it from changing which
//! archive is written:
//!
//! - **Never as root** (euid 0): root acting on the service home would leave
//!   root-owned files in it. The pointer is not even read. And since root
//!   would otherwise open `/root/.tapectl`, an archive nobody chose, root is
//!   refused outright on a host that has a pointer unless `--home` or
//!   `TAPECTL_HOME` names the home ([`root_refusal`], ADR-0012 item 213):
//!   the service user's commands go through `tapectl-op`.
//! - **A pointer that is present but wrong is an error naming the file** — a
//!   relative path, an empty file, a target that is missing or not a
//!   directory, a file that cannot be read. Falling through to
//!   `$HOME/.tapectl` would create a fresh archive somewhere nobody chose.
//!   A pointer file that is simply absent (`ENOENT`) is "no pointer".
//! - **The location is a parameter.** `TAPECTL_HOME_POINTER` overrides
//!   `/etc/tapectl/home`; it is read once, in [`resolve`], like every other
//!   environment input, so no test touches `/etc` or sets a variable. Point
//!   it at a path that does not exist to switch the pointer off.
//!
//! `--config` on its own relocating the entire home is deliberate and
//! load-bearing (issue #109): it is how every test harness — and
//! `scripts/mhvtl-verify-gate.sh` — obtains an isolated archive. Removing it
//! would mean a script that used `--config` for isolation silently starts
//! operating on the operator's REAL `~/.tapectl`. So it still works, and it
//! announces itself through [`ambiguous_config_notice`].
//!
//! ## Leniency, and where it stops
//!
//! tapectl must stay usable on a rebuilt machine that has keys and no
//! `drive add` (ADR-0005's DR path), so leniency is not a defect in
//! itself. The line this module draws is narrower: **leniency that changes
//! which home is used is a defect.** Hence an empty `TAPECTL_HOME` falls
//! back (it is an unset variable a wrapper forgot to expand, and falling
//! back reaches the home the operator already has), while a non-UTF-8 one
//! is refused (silently swapping in the production catalog is exactly the
//! failure the variable was meant to avoid), and an unset `HOME` is refused
//! rather than guessed as `/root`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::config::{self, LayoutRefusal, LoggingConfig, PathsConfig, TapectlPaths};
use crate::error::{Result, TapectlError};

/// Everything the startup path resolves, in one value.
#[derive(Debug, Clone)]
pub struct Startup {
    /// The archive this invocation operates on.
    pub paths: TapectlPaths,

    /// `Some(home)` when `--config` alone derived the home — the subject of
    /// [`ambiguous_config_notice`]. `None` whenever the home was named
    /// explicitly (`--home`/`TAPECTL_HOME`), came from the system home
    /// pointer, or defaulted, because none of those
    /// is surprising and a notice on the invocation that got it right is
    /// just noise.
    pub ambiguous_config_home: Option<PathBuf>,

    /// Which rule chose the home (ADR-0012 item 213): `status`, `config
    /// check` and the "not initialized" error name it.
    pub source: HomeSource,

    /// The system home pointer's file when one is present (a stat, never a
    /// read), whether or not it chose the home: an installed host's home is
    /// not made with `tapectl init`, so the "not initialized" error offers
    /// `init` only where there is none.
    pub pointer_file: Option<PathBuf>,

    /// Whether a non-empty `TAPECTL_HOME` was set, whatever outranked it.
    pub tapectl_home_set: bool,

    /// The system config's file when one is present (a stat, never a read),
    /// whether or not it chose the home, as [`Self::pointer_file`] is for
    /// the pointer.
    pub system_config_file: Option<PathBuf>,

    /// Whether this archive's config is this host's system config
    /// ([`Self::is_system_config`]).
    on_system_config: bool,

    /// The `[paths]` table of this archive's config, as written; `None` for
    /// a config without one (and for one that is not there), which is the
    /// single folder.
    pub layout: Option<PathsConfig>,

    /// Why where this archive is could not be settled, when it could not: a
    /// config that does not parse, a `[paths]` that is not the table it must
    /// be, a state folder that is not there. `paths` is then the best the
    /// rung could say (the single folder beside an unreadable config; the
    /// layout as written for a missing state folder), for the two commands
    /// that run anyway. Every other command asks [`Self::require_layout`].
    pub layout_fault: Option<LayoutRefusal>,

    /// Whether `paths` is the archive's own in spite of
    /// [`Self::layout_fault`] ([`Self::require_layout`]).
    single_all_the_same: bool,
}

/// The rule that chose an invocation's home, one per rung of the precedence
/// in the module doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeSource {
    /// `--home`.
    HomeFlag,
    /// `TAPECTL_HOME`.
    TapectlHomeEnv,
    /// `--config` alone: its file's directory.
    ConfigFlag,
    /// This account's `~/.tapectl`, which existed.
    OwnHome,
    /// The system config, at this path: its `[paths]` places the archive.
    SystemConfig(PathBuf),
    /// The system home pointer, at this path.
    Pointer(PathBuf),
    /// `~/.tapectl` because nothing else named a home: it did not exist, and
    /// no system config or pointer named another (or, as root, none was
    /// read).
    Default,
}

impl HomeSource {
    /// Why this home, in a few words: `home: <path> (<why>)`.
    pub fn describe(&self) -> String {
        match self {
            HomeSource::HomeFlag => "named by --home".to_string(),
            HomeSource::TapectlHomeEnv => "named by TAPECTL_HOME".to_string(),
            HomeSource::ConfigFlag => "the directory of --config".to_string(),
            HomeSource::OwnHome => "this account's ~/.tapectl".to_string(),
            HomeSource::SystemConfig(file) => {
                format!("named by the system config {}", file.display())
            }
            HomeSource::Pointer(file) => {
                format!("named by the home pointer {}", file.display())
            }
            HomeSource::Default => {
                "~/.tapectl, the default: nothing named another home".to_string()
            }
        }
    }

    /// The `--json` spelling (`home_source`).
    pub fn key(&self) -> &'static str {
        match self {
            HomeSource::HomeFlag => "home_flag",
            HomeSource::TapectlHomeEnv => "tapectl_home",
            HomeSource::ConfigFlag => "config_flag",
            HomeSource::OwnHome => "own_home",
            HomeSource::SystemConfig(_) => "system_config",
            HomeSource::Pointer(_) => "pointer",
            HomeSource::Default => "default",
        }
    }
}

impl Startup {
    /// `home: <path> (<why>)`, the line `status` and `config check` begin
    /// with.
    ///
    /// The why is the rule that chose the home, except where the rule chose
    /// a config and that config's `[paths] state` then placed the home
    /// elsewhere: "the directory of --config" would be false of
    /// `/var/lib/tapectl` on every command the wrapper runs, so the line
    /// names the file that placed it. The system config's own sentence
    /// already does. The rule stays in `--json` (`home_source`).
    pub fn home_line(&self) -> String {
        format!("home: {} ({})", self.paths.home.display(), self.why())
    }

    /// The why of [`Self::home_line`].
    pub fn why(&self) -> String {
        match &self.source {
            HomeSource::SystemConfig(_) => self.source.describe(),
            _ if self.state_is_placed() => {
                format!("placed by [paths] in {}", self.paths.config_file.display())
            }
            _ => self.source.describe(),
        }
    }

    /// Whether this archive's config is this host's system config: found by
    /// the rung, or named by the `--config` the wrapper and the units pass.
    /// By its path, so a file that is not there or cannot be read is still
    /// the host's.
    pub fn is_system_config(&self) -> bool {
        self.on_system_config
    }

    /// Whether this config's `[paths] state` named the home, as against the
    /// rung that chose the config.
    fn state_is_placed(&self) -> bool {
        self.layout.as_ref().is_some_and(|l| l.state.is_some())
    }

    /// How a next command is spelled so that it reaches this home: `tapectl`,
    /// or `tapectl --home <DIR>` when `--home` named the home (review 16
    /// CSD-4). A home named only on the command line is not the one a bare
    /// `tapectl` finds, so a printed next step that left the flag out went
    /// to `~/.tapectl`, another archive or none. `--config FILE` alone names
    /// the home the same way, as its file's directory, and is spelled
    /// `--home <that directory>`, which is the same home without the
    /// ambiguous-`--config` notice. Every other source is found again
    /// without a flag (the environment, the system config, the pointer,
    /// `~/.tapectl`).
    /// The directory is printed absolute and as one shell word, so the line
    /// works from another directory and with a space in the path.
    ///
    /// A config whose `[paths] state` placed the home is named too: the
    /// state folder holds no `config.toml`, so `--home <state>` alone would
    /// reach the catalog with every default in place of this config.
    ///
    /// This host's own archive, whichever rung chose it, is the service
    /// user's: an operator, who reads the line, reaches it by the wrapper,
    /// and cannot enter the state folder a `--home` would name.
    pub fn command_word(&self) -> String {
        if self.on_system_config {
            return "tapectl-op".to_string();
        }
        let word = |path: &Path| {
            let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            crate::unit::shell_word(&absolute.display().to_string())
        };
        match self.source {
            HomeSource::HomeFlag | HomeSource::ConfigFlag => {
                let home = format!("tapectl --home {}", word(&self.paths.home));
                if self.state_is_placed() {
                    format!("{home} --config {}", word(&self.paths.config_file))
                } else {
                    home
                }
            }
            _ => "tapectl".to_string(),
        }
    }

    /// Refuse, by its typed refusal, when where this archive is could not be
    /// settled ([`Self::layout_fault`]). `main` asks for every command but
    /// `config check`, which is how the operator learns what is wrong with
    /// the file, and `setup`, which makes a state folder that is missing:
    /// any other command would act on a guess.
    ///
    /// One fault is no guess: a config that is not TOML, not the system
    /// config, with no sign of a `[paths]` in it ([`PathsConfig::may_be_in`]).
    /// That is the single folder of every release before 2.6.0, and each
    /// command says of the file what it always said (`db import` and
    /// `status` do not need it). What stands beside the file is no evidence:
    /// a catalog there may be the one left when the state was moved out.
    pub fn require_layout(&self) -> Result<()> {
        match &self.layout_fault {
            Some(fault) if !self.single_all_the_same => Err(TapectlError::Layout(fault.clone())),
            _ => Ok(()),
        }
    }

    /// `text` with each `tapectl` command in it spelled as
    /// [`Self::command_word`] spells it: the word `tapectl` followed by a
    /// space, at the start or after a space, a backtick or a bracket.
    pub fn commands_for_this_home(&self, text: &str) -> String {
        self.respell(text, &[None, Some(' '), Some('`'), Some('('), Some('\n')])
    }

    /// [`Self::commands_for_this_home`] for a sentence, an error's say: only
    /// a `tapectl ` that opens a backtick is a command there, and the one in
    /// "tapectl writes with GNU tar" is the program's name.
    pub fn quoted_commands_for_this_home(&self, text: &str) -> String {
        self.respell(text, &[Some('`')])
    }

    /// `text` with each `tapectl ` that follows one of `after` spelled as
    /// [`Self::command_word`] spells it (`None`: the text's own start). The
    /// two an operator runs without the wrapper stay as they are.
    fn respell(&self, text: &str, after: &[Option<char>]) -> String {
        let word = self.command_word();
        if word == "tapectl" {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len() + word.len());
        let mut rest = text;
        while let Some(at) = rest.find("tapectl ") {
            // After the first match `rest` begins with the space that
            // followed it, so only the text's own start has nothing before.
            let prev = rest[..at].chars().next_back();
            out.push_str(&rest[..at]);
            let operators_own = self.on_system_config
                && ["tapectl setup --system", "tapectl rehearse"]
                    .iter()
                    .any(|own| rest[at..].starts_with(own));
            if after.contains(&prev) && !operators_own {
                out.push_str(&word);
            } else {
                out.push_str("tapectl");
            }
            rest = &rest[at + "tapectl".len()..];
        }
        out.push_str(rest);
        out
    }
}

/// Where the system-wide home pointer lives unless `TAPECTL_HOME_POINTER`
/// says otherwise (issue #437).
pub const DEFAULT_HOME_POINTER: &str = "/etc/tapectl/home";

/// The inputs the system home pointer needs beyond the environment: where it
/// is, and who is asking. Passed in so the rule is a function of its
/// arguments — a test names a temp file and any euid it likes, with no root
/// and no `/etc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomePointer {
    /// The pointer file: [`DEFAULT_HOME_POINTER`], or `TAPECTL_HOME_POINTER`.
    pub path: PathBuf,
    /// The effective uid of this process. 0 switches the pointer off.
    pub euid: u32,
}

/// The pointer file's location from `TAPECTL_HOME_POINTER`: unset or empty
/// is the default, anything else is the path (an empty value is a variable
/// a wrapper forgot to expand, as with `TAPECTL_HOME`).
fn pointer_path_from_env(value: Option<&OsStr>) -> PathBuf {
    match value {
        Some(raw) if !raw.is_empty() => PathBuf::from(raw),
        _ => PathBuf::from(DEFAULT_HOME_POINTER),
    }
}

/// Where the system config lives unless `TAPECTL_SYSTEM_CONFIG` says
/// otherwise (2.6.0, ADR-0012 item 372).
pub const DEFAULT_SYSTEM_CONFIG: &str = "/etc/tapectl/config.toml";

/// The inputs the system config's rung needs beyond the environment: where
/// the file is, and who is asking. Passed in for the reason [`HomePointer`]
/// is: a test names a temp file and any euid, with no root and no `/etc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemConfigFile {
    /// The config file: [`DEFAULT_SYSTEM_CONFIG`], or `TAPECTL_SYSTEM_CONFIG`.
    pub path: PathBuf,
    /// The effective uid of this process. 0 switches the rung off; any
    /// other is compared with the owner of the state folder the config
    /// places, for the two-archives refusal.
    pub euid: u32,
}

/// The system config's location from `TAPECTL_SYSTEM_CONFIG`: unset or empty
/// is the default, anything else is the path, as [`pointer_path_from_env`]
/// reads the pointer's.
fn system_config_path_from_env(value: Option<&OsStr>) -> PathBuf {
    match value {
        Some(raw) if !raw.is_empty() => PathBuf::from(raw),
        _ => PathBuf::from(DEFAULT_SYSTEM_CONFIG),
    }
}

/// Resolve against the real process environment. The only impure function
/// in this module; everything it does is [`resolve_from_host`].
pub fn resolve(home_flag: Option<&str>, config_flag: Option<&str>) -> Result<Startup> {
    let tapectl_home = std::env::var_os("TAPECTL_HOME");
    let home_env = std::env::var_os("HOME");
    let euid = nix::unistd::geteuid().as_raw();
    let pointer = HomePointer {
        path: pointer_path_from_env(std::env::var_os("TAPECTL_HOME_POINTER").as_deref()),
        euid,
    };
    let system_config = SystemConfigFile {
        path: system_config_path_from_env(std::env::var_os("TAPECTL_SYSTEM_CONFIG").as_deref()),
        euid,
    };
    resolve_from_host(
        home_flag,
        config_flag,
        tapectl_home.as_deref(),
        home_env.as_deref(),
        Some(&pointer),
        Some(&system_config),
    )
}

/// [`resolve_from_host`] on a host with no system config: the five inputs
/// every release before 2.6.0 resolved from, and still the whole of the
/// resolution for a test that names its home.
///
/// `tapectl_home_env` and `home_env` are `OsStr`, not `str`, on purpose:
/// the difference between "unset", "set to the empty string" and "set to
/// something that is not UTF-8" is precisely where two of issue #228's
/// defects lived, and `std::env::var(..).ok()` collapses all three into
/// `None`-or-`Some`.
///
/// `pointer` is the system home pointer (issue #437); `None` switches it off
/// outright.
pub fn resolve_from(
    home_flag: Option<&str>,
    config_flag: Option<&str>,
    tapectl_home_env: Option<&OsStr>,
    home_env: Option<&OsStr>,
    pointer: Option<&HomePointer>,
) -> Result<Startup> {
    resolve_from_host(
        home_flag,
        config_flag,
        tapectl_home_env,
        home_env,
        pointer,
        None,
    )
}

/// The resolution itself: a function of exactly six inputs, which is what
/// lets the input table be a unit test rather than a subprocess. The
/// environment is never read here.
///
/// `system_config` is the system config (2.6.0) and `pointer` the system
/// home pointer (issue #437); `None` switches either off outright. The
/// filesystem is read for three things only: whether those two files and
/// this account's `~/.tapectl` are there (a stat each); the pointer's one
/// line and the state folder's owner, only when nothing ranked above them
/// has named a home; and the `[paths]` table of the config file the winning
/// rung chose, with a stat of the state folder it names. Nothing is
/// created, and no path is canonicalized or made absolute.
pub fn resolve_from_host(
    home_flag: Option<&str>,
    config_flag: Option<&str>,
    tapectl_home_env: Option<&OsStr>,
    home_env: Option<&OsStr>,
    pointer: Option<&HomePointer>,
    system_config: Option<&SystemConfigFile>,
) -> Result<Startup> {
    // Facts the messages need whatever rule wins: a stat of the pointer
    // file and of the system config (never a read, so a broken one still
    // cannot break what outranks it) and whether TAPECTL_HOME was set.
    let pointer_file = pointer.map(|p| p.path.clone()).filter(|p| exists(p));
    let system_config_file = system_config.map(|s| s.path.clone()).filter(|p| exists(p));
    let tapectl_home_set = tapectl_home_env.is_some_and(|v| !v.is_empty());
    // `single` is the one folder the rung chose, as every rung chose before
    // 2.6.0; its config's `[paths]` then places it. `ambiguous`: `--config`
    // alone chose it.
    let startup = |single: TapectlPaths, ambiguous: bool, source: HomeSource| {
        // Which file it is, not which rung chose it: the wrapper and the
        // units name the system config with `--config`, and what holds for
        // the rung holds for them.
        let system = system_config.is_some_and(|s| config::same_file(&s.path, &single.config_file));
        let placed = place(single, system);
        let single_all_the_same = !system
            && matches!(placed.fault, Some(LayoutRefusal::ConfigNotToml { .. }))
            && !PathsConfig::may_be_in(&placed.paths.config_file);
        // A config that has `[paths]` names its own archive (plan 3.3), so
        // `--config` alone is not ambiguous about it: the wrapper and the
        // units pass it on every command, and the notice is for a config
        // that says nothing of where its archive is.
        let names_its_own = placed.layout.is_some();
        let mut startup = Startup {
            ambiguous_config_home: None,
            paths: placed.paths,
            source,
            pointer_file: pointer_file.clone(),
            tapectl_home_set,
            system_config_file: system_config_file.clone(),
            on_system_config: system,
            layout: placed.layout,
            layout_fault: placed.fault,
            single_all_the_same,
        };
        // Nor about one that is refused: no home is taken from it.
        if ambiguous && !names_its_own && startup.require_layout().is_ok() {
            startup.ambiguous_config_home = Some(startup.paths.home.clone());
        }
        startup
    };

    // --home wins outright, and is checked BEFORE the environment: an
    // explicit flag must not be blocked by a broken `TAPECTL_HOME` it
    // overrides anyway.
    let named_home: Option<(PathBuf, HomeSource)> = match home_flag {
        Some("") => return Err(empty_path_error("--home")),
        Some(home) => Some((PathBuf::from(home), HomeSource::HomeFlag)),
        None => {
            tapectl_home_from_env(tapectl_home_env)?.map(|home| (home, HomeSource::TapectlHomeEnv))
        }
    };

    if let Some((home, source)) = named_home {
        let mut paths = TapectlPaths::new(home.clone());
        if let Some(config_path) = config_flag {
            // Both given: --home selects the archive, --config selects the
            // file within it. Unambiguous, so no notice, unless the file
            // says that its archive is somewhere else.
            paths.config_file = PathBuf::from(non_empty_config(config_path)?);
            refuse_two_named(&paths, source == HomeSource::TapectlHomeEnv)?;
        }
        let mut named = startup(paths, false, source);
        // Root passed `main`'s first refusal because it named the home. A
        // `[paths] state` that is another folder has just taken that away.
        let root = system_config.is_some_and(|s| s.euid == 0) && system_config_file.is_some();
        if root
            && named.state_is_placed()
            && config::real_path(&named.paths.home) != config::real_path(&home)
        {
            named.layout_fault = Some(LayoutRefusal::RootNamedAnotherHome {
                config_file: named.paths.config_file.clone(),
                state: named.paths.home.clone(),
                named: home,
            });
        }
        return Ok(named);
    }

    if let Some(config_path) = config_flag {
        let home = config_home(non_empty_config(config_path)?);
        return Ok(startup(
            TapectlPaths::new(home),
            true,
            HomeSource::ConfigFlag,
        ));
    }

    // Nothing named a home. An account that already has a `~/.tapectl` keeps
    // it (the service user of a 2.5 install, a developer, every harness
    // that sets HOME); only an account with none of its own is sent to the
    // system config, and after it to the pointer.
    let own_home = config::default_home_from(home_env).filter(|d| exists(d));
    if let Some(system) = system_config.filter(|s| s.euid != 0) {
        if system_config_file.is_some() {
            // The file as given, not `<its folder>/config.toml`: unlike
            // `--config` alone, this rung is told the file.
            let mut paths = TapectlPaths::new(config::folder_of(&system.path));
            paths.config_file = system.path.clone();
            let by_system = startup(paths, false, HomeSource::SystemConfig(system.path.clone()));
            match &own_home {
                None => return Ok(by_system),
                // The host's archive cannot be found, and it is this
                // account's: its `~/.tapectl` is not to answer in its place.
                // The fault is what is refused, and `config check` names it.
                Some(_) if by_system.layout_fault.is_some() => {
                    if owns_config(system) {
                        return Ok(by_system);
                    }
                }
                Some(own_home) => {
                    if let Some(refusal) = two_archives(own_home, system, &by_system.paths.home) {
                        return Err(TapectlError::Layout(refusal));
                    }
                }
            }
        }
    }
    if let Some(pointer) = pointer.filter(|p| p.euid != 0) {
        if own_home.is_none() {
            if let Some(home) = read_home_pointer(&pointer.path)? {
                return Ok(startup(
                    TapectlPaths::new(home),
                    false,
                    HomeSource::Pointer(pointer.path.clone()),
                ));
            }
        }
    }

    let home = default_home(home_env)?;
    let source = if own_home.is_some() {
        HomeSource::OwnHome
    } else {
        HomeSource::Default
    };
    Ok(startup(TapectlPaths::new(home), false, source))
}

/// What [`place`] made of the one folder a rung chose.
struct Placed {
    paths: TapectlPaths,
    layout: Option<PathsConfig>,
    fault: Option<LayoutRefusal>,
}

/// `single`, the one folder a rung chose, as the `[paths]` table of its
/// config file places it (`docs/design/v2.6-install-plan.md` 3.3, rule 1).
/// A config without the table, or one that is not there, is `single`
/// unchanged: the resolution of every release before 2.6.0.
///
/// A table without `state` leaves the home where the rung put it. That is
/// the config's own folder on every rung but `--home DIR --config FILE`,
/// where `--home` chose the archive and a `logs` key must not move it.
///
/// A config this account may not read is the single folder too, for every
/// file but the system config (`system`, whichever rung chose it): that is an
/// `[ops] group` member's view of a single-folder service home, whose
/// `config.toml` the home's mode sweep closes to the group, and such a member
/// reads `<home>/logs` today. The system config has no such past: one that
/// cannot be read is a fault, as a pointer that cannot be read is an error.
fn place(single: TapectlPaths, system: bool) -> Placed {
    let unplaced = |paths: TapectlPaths, fault: Option<LayoutRefusal>| Placed {
        paths,
        layout: None,
        fault,
    };
    let layout = match PathsConfig::peek(&single.config_file) {
        Ok(Some(layout)) => layout,
        // A link to a file that is not there (one on an unmounted
        // filesystem, say) is no config, and "beside it" would be the guess
        // this never makes.
        Ok(None) if system && single.config_file.is_symlink() && !single.config_file.exists() => {
            let fault = LayoutRefusal::ConfigUnreadable {
                config_file: single.config_file.clone(),
                why: "it is a link to a file that is not there".to_string(),
            };
            return unplaced(single, Some(fault));
        }
        // Named by `--config` or `--home` (the rung needs the file): an
        // archive made beside it would be a second one, in the folder the
        // package made for the config alone.
        Ok(None) if system && !single.config_file.exists() => {
            let fault = LayoutRefusal::SystemConfigMissing {
                system_config: single.config_file.clone(),
            };
            return unplaced(single, Some(fault));
        }
        Ok(None) => return unplaced(single, None),
        Err(LayoutRefusal::ConfigUnreadable { .. }) if !system => return unplaced(single, None),
        Err(fault) => return unplaced(single, Some(fault)),
    };
    let fault = layout
        .state
        .as_ref()
        .and_then(|state| state_fault(&single.config_file, state));
    let paths = TapectlPaths::with_layout(
        single.config_file,
        &PathsConfig {
            state: Some(layout.state.clone().unwrap_or(single.home)),
            logs: layout.logs.clone(),
        },
    );
    Placed {
        paths,
        layout: Some(layout),
        fault,
    }
}

/// What is wrong with the folder `[paths] state` names, if anything: it is
/// not there ("is its filesystem mounted?"), or it is not a folder. It is
/// never created here. A folder this account cannot reach is no fault: an
/// operator's account is not meant to read the state folder, and `status`
/// says so in its own words.
fn state_fault(config_file: &Path, state: &Path) -> Option<LayoutRefusal> {
    let named = || (config_file.to_path_buf(), state.to_path_buf());
    match std::fs::metadata(state) {
        Ok(meta) if meta.is_dir() => None,
        Ok(_) => {
            let (config_file, state) = named();
            Some(LayoutRefusal::StateNotAFolder { config_file, state })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let (config_file, state) = named();
            Some(LayoutRefusal::StateMissing { config_file, state })
        }
        Err(_) => None,
    }
}

/// Refuse `--home DIR --config FILE`, or `TAPECTL_HOME` in `--home`'s place
/// (the plan's section 16), where FILE's `[paths] state` is another
/// folder than DIR: two archives were named, and acting on either would be a
/// choice the command did not make. The same folder named twice is one
/// archive ([`Startup::command_word`] prints such a line). A file whose
/// `[paths]` cannot be read is [`place`]'s to judge.
fn refuse_two_named(paths: &TapectlPaths, by_env: bool) -> Result<()> {
    let Ok(Some(PathsConfig {
        state: Some(state), ..
    })) = PathsConfig::peek(&paths.config_file)
    else {
        return Ok(());
    };
    if same_folder(&paths.home, &state) {
        return Ok(());
    }
    Err(TapectlError::Layout(LayoutRefusal::HomeAndConfigDisagree {
        home: paths.home.clone(),
        config_file: paths.config_file.clone(),
        state,
        by_env,
    }))
}

/// Whether `a` and `b` name one folder: by the folder itself when both are
/// there, by the path when one is not.
fn same_folder(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => {
            let whole = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
            // Compared part by part, so a closing slash is no difference.
            whole(a).components().eq(whole(b).components())
        }
    }
}

/// What on the command line, or in `TAPECTL_HOME`, names an archive, by the
/// module's order: for `setup --system`, which works on none but this host's
/// and must be able to say so where [`resolve`] itself would fail (an older
/// install's pointer that names a folder gone since is one of the things its
/// first step removes). [`HomeSource::Default`] when nothing does.
pub fn named_source(
    home_flag: Option<&str>,
    config_flag: Option<&str>,
    tapectl_home_env: Option<&OsStr>,
) -> HomeSource {
    if home_flag.is_some() {
        HomeSource::HomeFlag
    } else if tapectl_home_env.is_some_and(|v| !v.is_empty()) {
        HomeSource::TapectlHomeEnv
    } else if config_flag.is_some() {
        HomeSource::ConfigFlag
    } else {
        HomeSource::Default
    }
}

/// The refusal for an account that has a `~/.tapectl` (`own_home`) on a host
/// whose system config places a state folder (`state`) this same account owns: two
/// archives answer for it (the service user with a stray or an old
/// `~/.tapectl`), and which one a plain command reached would turn on a
/// folder's mere existence. `None` when the two are one folder, and for
/// every account that does not own the state folder: an operator's or a
/// developer's own `~/.tapectl` is theirs, and outranks the system config
/// as it outranks the pointer.
///
/// A state folder that cannot say whose archive it is, one this account
/// cannot reach or root's (an empty mount point: root has no archive), leaves
/// it to the config ([`owns_config`]).
fn two_archives(own_home: &Path, system: &SystemConfigFile, state: &Path) -> Option<LayoutRefusal> {
    use std::os::unix::fs::MetadataExt;
    let state_meta = std::fs::metadata(state).ok();
    let owned = match state_meta.as_ref().map(|m| m.uid()) {
        None | Some(0) => owns_config(system),
        Some(uid) => uid == system.euid,
    };
    if !owned {
        return None;
    }
    let same_folder = match (std::fs::metadata(own_home), state_meta) {
        (Ok(own), Some(state)) => own.dev() == state.dev() && own.ino() == state.ino(),
        _ => own_home == state,
    };
    (!same_folder).then(|| LayoutRefusal::TwoArchives {
        own_home: own_home.to_path_buf(),
        system_config: system.path.clone(),
        state: state.to_path_buf(),
    })
}

/// Whether the asking account owns the system config or its folder, as the
/// service user owns both on a host the package installed: whose archive it
/// is when the state folder cannot say.
fn owns_config(system: &SystemConfigFile) -> bool {
    use std::os::unix::fs::MetadataExt;
    [system.path.clone(), config::folder_of(&system.path)]
        .iter()
        .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() == system.euid))
}

/// The refusal for root on a host with a home pointer (ADR-0012 item 213,
/// the 1.9.0 coordinator's OQ10), or `None`. Root is refused only when the
/// pointer file is present and neither `--home` nor a non-empty
/// `TAPECTL_HOME` names the home: as root the pointer is never read (item
/// 62), so such a command would open `/root/.tapectl`, an archive nobody
/// chose, instead of the service user's. `main` asks before resolving the
/// home, for every command but `host check` (`--help`, `--version` and
/// `completions` never reach it).
pub fn root_refusal(
    euid: u32,
    pointer_file: &Path,
    home_flag: Option<&str>,
    tapectl_home_env: Option<&OsStr>,
) -> Option<String> {
    let named = home_flag.is_some() || tapectl_home_env.is_some_and(|v| !v.is_empty());
    if euid != 0 || named || !exists(pointer_file) {
        return None;
    }
    // Named when it can be read; the refusal stands either way.
    let home = std::fs::read_to_string(pointer_file)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && !t.contains('\n'))
        .map(|t| format!(" ({t})"))
        .unwrap_or_default();
    Some(format!(
        "refusing to run as root: the home pointer {} names this host's tapectl home{home}, \
         which belongs to the service user, and as root tapectl would open /root/.tapectl \
         instead. Run it as the service user: tapectl-op <command>, e.g. `tapectl-op status`. \
         To act on a home as root on purpose, name it with --home <dir> or TAPECTL_HOME.",
        pointer_file.display()
    ))
}

/// The refusal for root on a host with a system config (2.6.0), or `None`:
/// [`root_refusal`]'s rule and its exceptions, for the file that takes the
/// pointer's place. As root the system config is never read as a rung
/// (item 62: root acting on the service user's archive would leave
/// root-owned files in it), so a plain command would open `/root/.tapectl`,
/// an archive nobody chose (item 213). `--home` and a non-empty
/// `TAPECTL_HOME` name a home on purpose and pass; `--config` does not, as
/// beside a pointer. The resolution then holds them to it: a config whose
/// `[paths] state` is another folder than the one named is refused
/// ([`LayoutRefusal::RootNamedAnotherHome`]).
pub fn root_refusal_beside_system_config(
    euid: u32,
    system_config: &Path,
    home_flag: Option<&str>,
    tapectl_home_env: Option<&OsStr>,
) -> Option<LayoutRefusal> {
    let named = home_flag.is_some() || tapectl_home_env.is_some_and(|v| !v.is_empty());
    if euid != 0 || named || !exists(system_config) {
        return None;
    }
    // Named when it can be read; the refusal stands either way.
    let state = PathsConfig::peek(system_config).ok().map(|layout| {
        layout
            .and_then(|l| l.state)
            .unwrap_or_else(|| config::folder_of(system_config))
    });
    Some(LayoutRefusal::RootBesideSystemConfig {
        system_config: system_config.to_path_buf(),
        state,
    })
}

/// The root refusals for this process: its euid, `TAPECTL_SYSTEM_CONFIG`,
/// `TAPECTL_HOME_POINTER` and `TAPECTL_HOME`. The system config is asked
/// first, as it is read first.
pub fn root_refusal_now(home_flag: Option<&str>) -> Option<String> {
    let euid = nix::unistd::geteuid().as_raw();
    let tapectl_home = std::env::var_os("TAPECTL_HOME");
    root_refusal_beside_system_config(
        euid,
        &system_config_path_from_env(std::env::var_os("TAPECTL_SYSTEM_CONFIG").as_deref()),
        home_flag,
        tapectl_home.as_deref(),
    )
    .map(|refusal| refusal.to_string())
    .or_else(|| {
        root_refusal(
            euid,
            &pointer_path_from_env(std::env::var_os("TAPECTL_HOME_POINTER").as_deref()),
            home_flag,
            tapectl_home.as_deref(),
        )
    })
}

/// The "not initialized" error (ADR-0012 item 213): the path looked at, the
/// rule that chose it, and `tapectl init` only where this looks like a new
/// archive — no home pointer on the host and no `TAPECTL_HOME`. Where one
/// is set, the archive is meant to exist already, and an `init` would make a
/// second one beside it.
///
/// A home with no catalog that still holds an archive's keys or its
/// `config.toml` is not a new one, whatever named it: its catalog is lost
/// (review 17 P-3). The message then gives the ways back in order, and
/// `init` and `setup` only as what a new archive needs.
pub fn not_initialized_message(startup: &Startup) -> String {
    let home = &startup.paths.home;
    let db = &startup.paths.db_file;
    // An account that cannot see into the home is told so, not that there is
    // no archive there.
    if let Err(e) = std::fs::symlink_metadata(db) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            return format!(
                "cannot reach the catalog {} ({}): permission denied. The home belongs to \
                 another account: run the command as that account (`tapectl-op <command>` \
                 runs it as the service user), or, as a member of its [ops] group, use \
                 `tapectl status`.",
                db.display(),
                startup.source.describe()
            );
        }
    }
    let remains = archive_remains(&startup.paths);
    let split = startup.paths.is_split();
    let system_config = startup
        .system_config_file
        .as_ref()
        .filter(|_| startup.is_system_config());
    let config_file = startup.paths.config_file.display();
    let rule = match &startup.source {
        HomeSource::SystemConfig(p) => format!("the system config {} named it", p.display()),
        _ if startup.state_is_placed() => format!("`[paths]` in {config_file} placed it"),
        HomeSource::HomeFlag => "--home named it".to_string(),
        HomeSource::TapectlHomeEnv => "TAPECTL_HOME named it".to_string(),
        HomeSource::ConfigFlag => {
            "it is the directory of --config (--config alone moves the whole home)".to_string()
        }
        HomeSource::OwnHome => format!(
            "it is this account's ~/.tapectl, which exists{}",
            match &startup.pointer_file {
                Some(p) if remains.is_some() =>
                    format!(" and so outranks the home pointer {}", p.display()),
                Some(p) => format!(
                    " and so outranks the home pointer {}: remove the empty ~/.tapectl to use \
                     the home the pointer names",
                    p.display()
                ),
                None => String::new(),
            }
        ),
        HomeSource::Pointer(p) => format!("the home pointer {} named it", p.display()),
        HomeSource::Default => {
            "nothing named a home (no --home, TAPECTL_HOME or --config, no ~/.tapectl and no \
             home pointer), so it is ~/.tapectl"
                .to_string()
        }
    };
    if let Some((remains, keys)) = remains {
        // The home a pointer or the system config names is the service
        // user's, reached through `tapectl-op`; any other is reached as
        // this command reached it.
        let tapectl = match &startup.source {
            HomeSource::Pointer(_) => "tapectl-op".to_string(),
            _ if system_config.is_some() => "tapectl-op".to_string(),
            _ => startup.command_word(),
        };
        // `init` refuses while key files are there ([`refuse_a_lost_catalog`]).
        let holder = if split {
            "the state folder"
        } else {
            "the home"
        };
        let (aside, key) = if keys {
            let shown = startup.paths.keys_shown();
            let that = if split { "folder" } else { "keys/" };
            (
                format!("move {shown}/ out of {holder} and keep it, "),
                format!(
                    "the *-escrow.age.pub file of that {that}, or the one on the Heir Kit's sheet"
                ),
            )
        } else {
            (String::new(), "it is on the Heir Kit's sheet".to_string())
        };
        return format!(
            "tapectl is not initialized at {}: there is no catalog {} there, but {holder} holds \
             {remains}, so it is an archive's home whose catalog is missing, not a new one. The \
             home was chosen because {rule}. If that is the right home, put the catalog back. \
             With a `db backup` copy: `{tapectl} db import BACKUP` (the newest one), then \
             `{tapectl} status` (docs/keys-and-recovery.md, runbook D). With none, it comes \
             back from the Heir Kit and the tapes (runbook C there): {aside}make the \
             catalog with this archive's own escrow public key, `{tapectl} init --operator NAME \
             --escrow-public-key KEY` (KEY: {key}), then `{tapectl} catalog rebuild --from-volume --key \
             OPERATOR-KEY --device DEVICE` for each tape. `init` without that KEY, and `setup`, \
             are for a NEW archive: they mint an escrow identity that no tape of this one knows.",
            home.display(),
            db.display()
        );
    }
    let mut msg = format!(
        "tapectl is not initialized at {}: there is no catalog {} there. The home was chosen \
         because {rule}.",
        home.display(),
        db.display()
    );
    if startup.source == HomeSource::TapectlHomeEnv {
        msg.push_str(
            " TAPECTL_HOME is set, so the archive is meant to be there already: check that it \
             names the directory holding tapectl.db.",
        );
    } else if let Some(file) = system_config {
        // As beside a pointer: an installed host's archive is not made with
        // a plain `init`, which is offered only where nothing says one
        // should exist.
        msg.push_str(&format!(
            " This host has a system config ({}), so its archive is meant to exist already: \
             check `[paths]` in that file and that the state folder's filesystem is mounted, \
             or run the command as the service user (`tapectl-op <command>`). A catalog that \
             is lost comes back from a `db backup` copy: `tapectl-op db import BACKUP`.",
            file.display()
        ));
    } else if let (Some(p), false) = (&startup.pointer_file, startup.source == HomeSource::OwnHome)
    {
        msg.push_str(&format!(
            " This host has a home pointer ({}), so its archive is meant to exist already: \
             check the pointer, or run the command as the service user (`tapectl-op \
             <command>`).",
            p.display()
        ));
    } else if split && !startup.tapectl_home_set {
        // The state folder is there and holds nothing: a new archive's, or
        // the empty mount point of one that is not mounted. `setup` is not
        // offered: it is for a folder that holds the whole home.
        let init = format!("{} init", startup.command_word());
        msg.push_str(&format!(
            " If this archive exists already, check `[paths]` in {config_file} and that the \
             state folder's filesystem is mounted. To start a new one there: `{init}`, which \
             mints a NEW escrow identity with a new secret shown once, that no tape knows. To \
             read tapes of an existing archive, give it that archive's escrow public key (it \
             is on the Heir Kit's sheet): `{init} --operator NAME --escrow-public-key KEY`."
        ));
    } else if startup.pointer_file.is_none() && !startup.tapectl_home_set {
        let tapectl = match &startup.source {
            HomeSource::HomeFlag | HomeSource::ConfigFlag => {
                format!("tapectl --home {}", home.display())
            }
            _ => "tapectl".to_string(),
        };
        let init = format!("{tapectl} init");
        // Review 15 UX1-3 (items 227, 228): the docs send a new operator to
        // `setup`, so the first refusal they meet names it too.
        let setup = format!("{tapectl} setup");
        // #524: a reader from the Heir Kit's sheet must not take the plain
        // form for a way in to an existing archive.
        msg.push_str(&format!(
            " To start a new archive there: `{setup}` (one drive on your own account, step by \
             step), or `{init}` (the catalog and keys alone), which mints a NEW escrow identity \
             with a new secret shown once, that no tape knows. To read tapes of an existing archive, \
             give the home that archive's escrow public key (it is on the Heir Kit's sheet): \
             `{init} --operator NAME --escrow-public-key KEY`."
        ));
    }
    msg
}

/// Refuse to make an archive in a home that holds key files and no catalog,
/// whatever operator is named: its catalog is missing, and a new one would
/// come with an escrow identity none of its tapes knows. `init` and `setup`
/// ask this before anything else is read or made, their dry runs too. The
/// way back is [`not_initialized_message`]'s, the one wording. A
/// `config.toml` alone passes: a recovery restores it before `init`.
pub fn refuse_a_lost_catalog(startup: &Startup) -> crate::error::Result<()> {
    if startup.paths.is_initialized() {
        return Ok(());
    }
    match archive_remains(&startup.paths) {
        Some((_, true)) => Err(crate::error::TapectlError::Other(format!(
            "refused, nothing was made: {}",
            not_initialized_message(startup)
        ))),
        _ => Ok(()),
    }
}

/// What an archive left in a home that has no catalog: its keys, its
/// `config.toml`, or both; `None` in a home that holds neither. A `keys/`
/// this account may not list counts as one that holds keys. With it, whether
/// there are keys.
///
/// In a split layout only the keys count: the config is what named the state
/// folder, so it is there before any archive is.
fn archive_remains(paths: &TapectlPaths) -> Option<(String, bool)> {
    let keys = holds_keys(paths);
    let shown = paths.keys_shown();
    if paths.is_split() {
        return keys.then(|| (format!("keys ({shown}/)"), true));
    }
    match (keys, paths.config_file.is_file()) {
        (true, true) => Some((format!("keys ({shown}/) and a config.toml"), true)),
        (true, false) => Some((format!("keys ({shown}/)"), true)),
        (false, true) => Some(("a config.toml".to_string(), false)),
        (false, false) => None,
    }
}

/// Whether the keys folder holds anything; one this account may not list
/// counts as one that does.
pub(crate) fn holds_keys(paths: &TapectlPaths) -> bool {
    match std::fs::read_dir(&paths.keys_dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

/// Whether something is at `path`. Only a definite "not there" is false: a
/// dangling symlink, or a path this account cannot stat, still counts as
/// present, so the pointer can never redirect an account that has a
/// `~/.tapectl` it merely cannot read — that account keeps today's error.
fn exists(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// The home the system pointer names: `Ok(None)` when there is no pointer
/// file, `Ok(Some(dir))` for a usable one, and an error naming the file for
/// any pointer that is present but wrong (issue #437).
///
/// Strict on purpose. The caller has found no home anywhere else, so the
/// alternative to an error is `$HOME/.tapectl`, which a read-only command
/// would not create but `init` or `unit init` would — a second, unintended
/// archive. Only an absent file (`ENOENT`) is "no pointer".
fn read_home_pointer(file: &Path) -> Result<Option<PathBuf>> {
    let bad = |why: String| {
        TapectlError::Config(format!(
            "the tapectl home pointer {} {why}. It names the tapectl home an account without \
             a ~/.tapectl uses; fix or remove it, or name the home with --home <dir> \
             (or TAPECTL_HOME).",
            file.display()
        ))
    };
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(bad(format!("cannot be read ({e})"))),
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| bad("is not valid UTF-8".to_string()))?
        .trim();
    if text.is_empty() {
        return Err(bad("is empty; it must hold one absolute path".to_string()));
    }
    if text.contains('\n') {
        return Err(bad(
            "holds more than one line; it must hold one absolute path".to_string(),
        ));
    }
    let home = PathBuf::from(text);
    if !home.is_absolute() {
        return Err(bad(format!(
            "names '{text}', which is not an absolute path (a relative path would mean a \
             different home for every directory the command is run from)"
        )));
    }
    match std::fs::metadata(&home) {
        Ok(meta) if meta.is_dir() => Ok(Some(home)),
        Ok(_) => Err(bad(format!(
            "names {}, which is not a directory",
            home.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(bad(format!(
            "names {}, which does not exist",
            home.display()
        ))),
        Err(e) => Err(bad(format!(
            "names {}, which this account cannot reach ({e}); an `[ops] group` member can, \
             anyone else is not meant to",
            home.display()
        ))),
    }
}

/// The home `--config <path>` implies: the config file's directory.
///
/// Issue #228, finding 4: `Path::new("config.toml").parent()` returns
/// `Some("")`, **not** `None`, so an `unwrap_or(".")` guard alone never
/// fires for the common bare-relative case. The empty home that produced
/// then rendered as nothing at all in the one message whose whole job is to
/// name the home, and went on to reach `secure_path(Path::new(""), 0o700)`,
/// whose ENOENT surfaced as a second, entirely confusing warning about
/// permissions on a path the operator never named. Filtering the empty
/// parent out is what makes both go away — the resolution is identical
/// either way, since `""` and `"."` name the same directory.
fn config_home(config_path: &str) -> PathBuf {
    config::folder_of(Path::new(config_path))
}

/// `TAPECTL_HOME`, read strictly enough that it cannot silently name a
/// different archive than the operator meant (issue #228, finding 2).
///
/// - **Unset** → `None`, fall through the precedence chain.
/// - **Empty** → `None`. `std::env::var` reports an empty-but-set variable
///   as `Ok("")`, which `TapectlPaths::new` then resolves *relative to the
///   current working directory* — so `TAPECTL_HOME=$ARCHIVE_ROOT tapectl
///   init` with `ARCHIVE_ROOT` unset did not fall back to `~/.tapectl`, it
///   invented a complete new archive (db, keys, config) wherever the
///   process happened to be started, and printed `tapectl initialized at `
///   with nothing after it. Treating it as unset reaches the archive the
///   operator already has.
/// - **Not UTF-8** → refused. The same value passed as `--home` is a hard
///   clap error (`Error::invalid_utf8`); `.ok()` on `std::env::var` instead
///   swallowed `VarError::NotUnicode` and fell through to the REAL
///   `~/.tapectl`, with no message of any kind. The flag refusing loudly
///   while the variable fails silently into the production catalog is the
///   asymmetry worth removing.
fn tapectl_home_from_env(value: Option<&OsStr>) -> Result<Option<PathBuf>> {
    match value {
        None => Ok(None),
        Some(raw) if raw.is_empty() => Ok(None),
        Some(raw) => match raw.to_str() {
            Some(home) => Ok(Some(PathBuf::from(home))),
            None => Err(TapectlError::Config(format!(
                "TAPECTL_HOME is not valid UTF-8 (bytes, lossily: {}). The same value passed \
                 as --home is refused by the argument parser, so it is refused here too \
                 rather than being ignored — ignoring it would silently operate on \
                 ~/.tapectl instead, which is the archive TAPECTL_HOME was set to avoid.",
                raw.to_string_lossy()
            ))),
        },
    }
}

/// `$HOME/.tapectl`, or a refusal (issue #228, finding 2, same class).
///
/// [`config::default_home_from`] answers `None` when `HOME` names nothing
/// usable; the pre-#228 code turned that into `/root` — so a cron, systemd
/// or container invocation silently operated on `/root/.tapectl`, an
/// archive nobody chose. It is refused here instead, and the refusal names
/// the two ways to say what was meant.
///
/// The check is **lazy** on purpose: it is only reached when `HOME` is
/// genuinely what the home would be derived from. `--home`/`TAPECTL_HOME`
/// with `HOME` unset is precisely the cron/systemd invocation this refusal
/// exists to help, and must keep working.
///
/// A non-UTF-8 `HOME` is accepted (a `PathBuf` holds it exactly) rather
/// than refused: unlike `TAPECTL_HOME` it has no flag counterpart to stay
/// consistent with, and using the operator's actual home directory is the
/// right answer where the pre-#228 `std::env::var` path quietly substituted
/// `/root`.
fn default_home(home_env: Option<&OsStr>) -> Result<PathBuf> {
    config::default_home_from(home_env).ok_or_else(|| {
        TapectlError::Config(
            "HOME is not set (or is empty), so there is no ~/.tapectl to default to. Name \
             the archive explicitly with --home <dir>, or set TAPECTL_HOME=<dir> — a cron, \
             systemd or container invocation normally needs one of the two. Refusing rather \
             than guessing /root/.tapectl, which is not an archive anyone chose."
                .to_string(),
        )
    })
}

fn non_empty_config(config_path: &str) -> Result<&str> {
    if config_path.is_empty() {
        return Err(empty_path_error("--config"));
    }
    Ok(config_path)
}

fn empty_path_error(flag: &str) -> TapectlError {
    TapectlError::Config(format!(
        "{flag} was given an empty path. An empty path resolves relative to the current \
         working directory, so tapectl would create or open an archive wherever it happened \
         to be run from — name the directory explicitly."
    ))
}

/// The "`--config` given without `--home`" notice, as text.
///
/// Issue #228, finding 1: this notice is emitted by `main()` through
/// `eprintln!`, **not** `tracing::warn!`, and that is the whole point of it
/// being a function returning a `String`.
///
/// Wiring `logging.level` to the subscriber (issue #172) is correct and
/// deliberately governs every other `warn!` in the codebase. But the level
/// is read out of the very file `--config` names, so `logging.level =
/// "error"` in a relocated config silenced the notice announcing that that
/// same file had relocated the home — leaving `tapectl --config
/// /mnt/usb/archive/config.toml audit` printing nothing at all. Before
/// issue #172's range the notice was unconditional; a config file must not
/// be able to switch off the message about the resolution it itself caused.
/// The precedent for stepping outside the tracing pipeline for a
/// must-be-seen notice is `cli::key::print_escrow_secret_warning`.
///
/// The trailing `home=<path>` token is the pre-#228 tracing field
/// rendering, kept so the message still names its subject in a form tests
/// can assert on without pinning the prose.
pub fn ambiguous_config_notice(home: &Path) -> String {
    format!(
        "warning: --config given without --home: the tapectl home (database, keys, \
         catalogs, stage reports) is being taken from the config file's parent directory. \
         Pass --home to say that explicitly. home={}",
        home.display()
    )
}

/// Whether log output on stderr carries ANSI colour codes (issue #357).
///
/// Only when stderr is a terminal: a log captured to a file, a pipe, a
/// systemd journal or a transcript otherwise fills with raw escape
/// sequences. And never when `NO_COLOR` is set to a non-empty value
/// (<https://no-color.org>) — tracing-subscriber honours that variable by
/// default, but only until `with_ansi` is called, which overrides it; so
/// this decision has to honour it itself. An empty `NO_COLOR` is "unset",
/// as the convention specifies.
///
/// Pure, like [`resolve_from`]: `main()` passes the real
/// `stderr().is_terminal()` and `var_os("NO_COLOR")`.
pub fn log_ansi(stderr_is_terminal: bool, no_color: Option<&OsStr>) -> bool {
    let no_color_requested = no_color.is_some_and(|value| !value.is_empty());
    stderr_is_terminal && !no_color_requested
}

/// Best-effort peek at `[logging]` before a subscriber exists (issue #172).
///
/// Reads just the `logging` table, not the full `Config` — deserializing
/// the whole file here would mean a stale key ANYWHERE else in it (which
/// `run()`'s `Config::load` still rejects, loudly, as the one authoritative
/// parse) also swallows the very `logging.level = "debug"` an operator set
/// to go diagnose that failure.
///
/// Never fails: a missing home, unreadable file, unparseable TOML, absent
/// `[logging]` table, or a `[logging]` table that itself fails to
/// deserialize all fall back to `LoggingConfig::default()` silently. That
/// silence is intentional — this is a convenience for picking the right
/// verbosity/format, not a second validation pass; the authoritative error
/// for a genuinely broken config still surfaces once `run()` loads it for
/// real.
pub fn peek_logging_config(paths: &TapectlPaths) -> LoggingConfig {
    std::fs::read_to_string(&paths.config_file)
        .ok()
        .and_then(|content| content.parse::<toml::Value>().ok())
        .and_then(|value| value.get("logging").cloned())
        .and_then(|logging_value| toml::to_string(&logging_value).ok())
        .and_then(|logging_str| toml::from_str(&logging_str).ok())
        .unwrap_or_default()
}

/// `[ops] group` from the config file, read leniently like
/// [`peek_logging_config`] (issue #393): `main` needs it before the strict
/// load, because the home's modes are set and the session log is created
/// before that load runs. A file that is unreadable or does not parse, or
/// an `[ops]` table without a string `group`, is `None` — the private
/// default; the strict load then refuses a malformed table by name.
pub fn peek_ops_group(paths: &TapectlPaths) -> Option<String> {
    std::fs::read_to_string(&paths.config_file)
        .ok()
        .and_then(|content| content.parse::<toml::Value>().ok())
        .and_then(|value| value.get("ops")?.get("group")?.as_str().map(str::to_string))
        .filter(|g| !g.trim().is_empty())
}

#[cfg(test)]
mod tests {
    //! Issue #228, finding 3: the input table, as a test.
    //!
    //! Before the extraction these rows were reachable only by spawning the
    //! binary with bespoke environment, which is why `tests/cli_smoke.rs`
    //! covered four of them and why nobody could check that `main`'s
    //! pre-subscriber resolution and `run`'s authoritative one agree — the
    //! check was not expressible. Every row below is now an ordinary,
    //! parallel-safe unit test, because the environment is a parameter.
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStrExt;

    /// Review 16 CSD-4: a home named by `--home` is carried by each command
    /// printed for it, quoted where the shell needs it; a home any other rule
    /// chose needs no flag and gets none.
    #[test]
    fn a_home_named_by_the_flag_is_carried_by_the_commands_printed_for_it() {
        let flag = resolve_from(Some("/mnt/my archive"), None, None, None, None).expect("--home");
        assert_eq!(flag.command_word(), "tapectl --home '/mnt/my archive'");
        assert_eq!(
            flag.commands_for_this_home(
                "next:\n  tapectl volume resume L6-0001\n  tapectl key generate --escrow  \
                 (or adopt one you hold: tapectl key import K)\n  see `tapectl audit`; the \
                 tapectl-op wrapper and mytapectl are not it\n"
            ),
            "next:\n  tapectl --home '/mnt/my archive' volume resume L6-0001\n  tapectl --home \
             '/mnt/my archive' key generate --escrow  (or adopt one you hold: tapectl --home \
             '/mnt/my archive' key import K)\n  see `tapectl --home '/mnt/my archive' audit`; \
             the tapectl-op wrapper and mytapectl are not it\n"
        );
        // The command as a shell reads it is one the CLI takes.
        use clap::Parser;
        crate::cli::Cli::try_parse_from(["tapectl", "--home", "/mnt/my archive", "status"])
            .expect("--home before the subcommand");

        // `--config FILE` alone makes its file's directory the home: the
        // same home, spelled by `--home`, and what `--home` resolves it to.
        let config = resolve_from(None, Some("/mnt/arc/config.toml"), None, None, None)
            .expect("--config alone");
        assert_eq!(config.source, HomeSource::ConfigFlag);
        assert_eq!(config.command_word(), "tapectl --home /mnt/arc");
        let again = resolve_from(Some("/mnt/arc"), None, None, None, None).expect("--home");
        assert_eq!(again.paths.home, config.paths.home);
        assert_eq!(again.paths.config_file, config.paths.config_file);
        assert_eq!(again.paths.db_file, config.paths.db_file);

        // In a sentence only a command in backticks is one (review of r31-a, F3).
        assert_eq!(
            flag.quoted_commands_for_this_home(
                "tapectl writes with GNU tar; tapectl 2.2.0 too. Then run `tapectl setup` again"
            ),
            "tapectl writes with GNU tar; tapectl 2.2.0 too. Then run `tapectl --home \
             '/mnt/my archive' setup` again"
        );

        let env = std::ffi::OsString::from("/mnt/from-env");
        let by_env = resolve_from(None, None, Some(&env), None, None).expect("TAPECTL_HOME");
        assert_eq!(by_env.command_word(), "tapectl");
        let text = "next:\n  tapectl status\n";
        assert_eq!(by_env.commands_for_this_home(text), text);
    }

    /// A row of the precedence table (`--home`, `--config`, `TAPECTL_HOME`,
    /// `HOME` — exactly [`resolve_from`]'s parameters) plus the two outputs
    /// the whole-table test below pins:
    /// the resolved home, and `ambiguous_config_home` (`None`, or `Some`
    /// naming the same path as the home).
    type ExpectedRow<'a> = (
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a OsStr>,
        Option<&'a OsStr>,
        &'a str,
        Option<&'a str>,
    );

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    /// No flags, no `TAPECTL_HOME`, `HOME` set: `$HOME/.tapectl`.
    #[test]
    fn neither_flag_defaults_under_home() {
        let home = os("/home/op");
        let r = resolve_from(None, None, None, Some(&home), None).expect("should resolve");
        assert_eq!(r.paths.home, PathBuf::from("/home/op/.tapectl"));
        assert_eq!(
            r.paths.config_file,
            PathBuf::from("/home/op/.tapectl/config.toml")
        );
        assert_eq!(
            r.paths.db_file,
            PathBuf::from("/home/op/.tapectl/tapectl.db")
        );
        assert!(r.ambiguous_config_home.is_none());
    }

    /// `--home` alone selects the archive and takes its config from within it.
    #[test]
    fn home_flag_alone_selects_the_archive() {
        let home = os("/home/op");
        let r = resolve_from(Some("/mnt/archive"), None, None, Some(&home), None).expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert_eq!(
            r.paths.config_file,
            PathBuf::from("/mnt/archive/config.toml")
        );
        assert!(r.ambiguous_config_home.is_none());
    }

    /// `--config` alone still relocates the whole home (issue #109's
    /// compatibility guarantee) — and says so.
    #[test]
    fn config_flag_alone_relocates_the_home_and_reports_it() {
        let home = os("/home/op");
        let r = resolve_from(
            None,
            Some("/mnt/archive/config.toml"),
            None,
            Some(&home),
            None,
        )
        .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert_eq!(r.paths.db_file, PathBuf::from("/mnt/archive/tapectl.db"));
        assert_eq!(
            r.ambiguous_config_home,
            Some(PathBuf::from("/mnt/archive")),
            "the derived home is the notice's subject"
        );
    }

    /// A `--config` that points nowhere near a tapectl home behaves the
    /// same way — the surprise the notice exists for.
    #[test]
    fn config_flag_outside_any_home_still_derives_from_its_parent() {
        let home = os("/home/op");
        let r = resolve_from(
            None,
            Some("/etc/somewhere/config.toml"),
            None,
            Some(&home),
            None,
        )
        .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/etc/somewhere"));
        assert_eq!(
            r.ambiguous_config_home,
            Some(PathBuf::from("/etc/somewhere"))
        );
    }

    /// Both flags, agreeing: `--home` selects the archive, `--config` the
    /// file within it, and there is nothing ambiguous to announce.
    #[test]
    fn both_flags_agreeing_do_not_warn() {
        let home = os("/home/op");
        let r = resolve_from(
            Some("/mnt/archive"),
            Some("/mnt/archive/config.toml"),
            None,
            Some(&home),
            None,
        )
        .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert_eq!(
            r.paths.config_file,
            PathBuf::from("/mnt/archive/config.toml")
        );
        assert!(r.ambiguous_config_home.is_none());
    }

    /// Both flags, disagreeing: `--home` decides the archive, and
    /// `--config` is taken verbatim — it does NOT drag the home with it.
    #[test]
    fn both_flags_disagreeing_let_home_decide_the_archive() {
        let home = os("/home/op");
        let r = resolve_from(
            Some("/mnt/archive"),
            Some("/etc/elsewhere/other.toml"),
            None,
            Some(&home),
            None,
        )
        .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert_eq!(r.paths.db_file, PathBuf::from("/mnt/archive/tapectl.db"));
        assert_eq!(
            r.paths.config_file,
            PathBuf::from("/etc/elsewhere/other.toml"),
            "--config must be honoured literally when --home is explicit"
        );
        assert!(r.ambiguous_config_home.is_none());
    }

    /// A relative `--config` with a directory component resolves to that
    /// directory, relative to the working directory — unchanged.
    #[test]
    fn relative_config_derives_its_directory() {
        let home = os("/home/op");
        let r = resolve_from(None, Some("sub/dir/config.toml"), None, Some(&home), None)
            .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("sub/dir"));
        assert_eq!(r.ambiguous_config_home, Some(PathBuf::from("sub/dir")));
    }

    /// Issue #228, finding 4. `Path::new("config.toml").parent()` is
    /// `Some("")`, so the home used to come out as the empty string: the
    /// notice rendered `home=` with nothing after it, and `secure_path("")`
    /// added a spurious ENOENT permissions warning. `"."` names the same
    /// directory and renders.
    #[test]
    fn bare_relative_config_yields_dot_not_an_empty_home() {
        let home = os("/home/op");
        let r = resolve_from(None, Some("config.toml"), None, Some(&home), None).expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("."));
        assert_eq!(r.ambiguous_config_home, Some(PathBuf::from(".")));
        assert!(
            !r.paths.home.as_os_str().is_empty(),
            "an empty home is what finding 4 was"
        );
        let notice = ambiguous_config_notice(r.ambiguous_config_home.as_ref().unwrap());
        assert!(notice.ends_with("home=."), "notice was: {notice}");
    }

    /// `--config /` is finding 4's mirror: `Path::new("/").parent()` really
    /// IS `None`, so the `unwrap_or(".")` guard fires and the home becomes
    /// `"."`. Pinned as-is, not changed — `/` is not a config file and
    /// every path from here fails loudly on the read.
    #[test]
    fn config_at_the_filesystem_root_falls_back_to_dot() {
        let home = os("/home/op");
        let r = resolve_from(None, Some("/"), None, Some(&home), None).expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("."));
        assert_eq!(r.ambiguous_config_home, Some(PathBuf::from(".")));
    }

    /// Pre-existing and deliberately NOT changed (issue #228 flags it, the
    /// task's trap section forbids touching the derivation): with `--config`
    /// alone, `TapectlPaths::new(home)` rebuilds `config_file` as
    /// `<home>/config.toml`, so a non-`config.toml` basename is discarded.
    /// Pinned so the next person meets it as a recorded fact, not a
    /// surprise.
    #[test]
    fn config_alone_discards_a_non_default_basename_pre_existing() {
        let home = os("/home/op");
        let r = resolve_from(
            None,
            Some("/mnt/archive/other.toml"),
            None,
            Some(&home),
            None,
        )
        .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert_eq!(
            r.paths.config_file,
            PathBuf::from("/mnt/archive/config.toml"),
            "pre-existing: the basename is discarded unless --home is also given"
        );
    }

    /// An explicitly empty `--config` would name a file relative to the
    /// working directory and derive a home from it. Refused.
    #[test]
    fn empty_config_flag_is_refused() {
        let home = os("/home/op");
        let err = resolve_from(None, Some(""), None, Some(&home), None).expect_err("must refuse");
        assert!(err.to_string().contains("--config"), "{err}");
    }

    /// Likewise an explicitly empty `--home`, which would create an archive
    /// in the working directory.
    #[test]
    fn empty_home_flag_is_refused() {
        let home = os("/home/op");
        let err = resolve_from(Some(""), None, None, Some(&home), None).expect_err("must refuse");
        assert!(err.to_string().contains("--home"), "{err}");
    }

    /// An empty `--home` is refused even when `--config` could have
    /// answered instead — an explicit flag with a bad value is an error,
    /// not an invitation to pick something else.
    #[test]
    fn empty_home_flag_is_refused_even_with_a_config_flag() {
        let home = os("/home/op");
        let err = resolve_from(
            Some(""),
            Some("/mnt/archive/config.toml"),
            None,
            Some(&home),
            None,
        )
        .expect_err("must refuse");
        assert!(err.to_string().contains("--home"), "{err}");
    }

    /// `TAPECTL_HOME` does what `--home` does, so a shell can export it once.
    #[test]
    fn tapectl_home_env_selects_the_archive() {
        let home = os("/home/op");
        let env = os("/mnt/archive");
        let r = resolve_from(None, None, Some(&env), Some(&home), None).expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert!(r.ambiguous_config_home.is_none());
    }

    /// `--home` outranks `TAPECTL_HOME`.
    #[test]
    fn home_flag_outranks_the_env_var() {
        let home = os("/home/op");
        let env = os("/mnt/from-env");
        let r = resolve_from(Some("/mnt/from-flag"), None, Some(&env), Some(&home), None)
            .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/from-flag"));
    }

    /// Issue #228, finding 2(a). `TAPECTL_HOME=""` is a wrapper's unset
    /// variable, not a request to build an archive in the working
    /// directory. It falls back to `~/.tapectl`.
    #[test]
    fn empty_tapectl_home_env_is_treated_as_unset() {
        let home = os("/home/op");
        let env = os("");
        let r = resolve_from(None, None, Some(&env), Some(&home), None).expect("resolve");
        assert_eq!(
            r.paths.home,
            PathBuf::from("/home/op/.tapectl"),
            "an empty TAPECTL_HOME must not resolve relative to the working directory"
        );
        assert!(r.ambiguous_config_home.is_none());
    }

    /// An empty `TAPECTL_HOME` falls through the whole chain, so `--config`
    /// gets its usual turn.
    #[test]
    fn empty_tapectl_home_env_falls_through_to_the_config_flag() {
        let home = os("/home/op");
        let env = os("");
        let r = resolve_from(
            None,
            Some("/mnt/archive/config.toml"),
            Some(&env),
            Some(&home),
            None,
        )
        .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
        assert_eq!(r.ambiguous_config_home, Some(PathBuf::from("/mnt/archive")));
    }

    /// Issue #228, finding 2(b). The same value as `--home` is a hard clap
    /// error; via the environment it must not silently become the real
    /// `~/.tapectl`.
    #[test]
    fn non_utf8_tapectl_home_env_is_refused() {
        let home = os("/home/op");
        let bad = OsString::from(OsStr::from_bytes(b"/mnt/archive-\xff"));
        let err = resolve_from(None, None, Some(&bad), Some(&home), None).expect_err("must refuse");
        assert!(
            err.to_string().contains("TAPECTL_HOME"),
            "the refusal must name the variable: {err}"
        );
    }

    /// ...but an explicit `--home` never consults the variable at all, so a
    /// broken one in the ambient environment cannot block the flag that
    /// overrides it.
    #[test]
    fn non_utf8_tapectl_home_env_does_not_block_an_explicit_home_flag() {
        let home = os("/home/op");
        let bad = OsString::from(OsStr::from_bytes(b"/mnt/archive-\xff"));
        let r = resolve_from(Some("/mnt/archive"), None, Some(&bad), Some(&home), None)
            .expect("resolve");
        assert_eq!(r.paths.home, PathBuf::from("/mnt/archive"));
    }

    /// Issue #228, finding 2, `src/config.rs` half: `HOME` unset used to
    /// mean `/root/.tapectl` — an archive nobody chose.
    #[test]
    fn unset_home_env_is_refused_rather_than_guessed() {
        let err = resolve_from(None, None, None, None, None).expect_err("must refuse");
        let msg = err.to_string();
        assert!(msg.contains("HOME"), "{msg}");
        assert!(
            msg.contains("--home") && msg.contains("TAPECTL_HOME"),
            "the refusal must name both ways to say what was meant: {msg}"
        );
    }

    /// An empty `HOME` is the same situation as an unset one.
    #[test]
    fn empty_home_env_is_refused_rather_than_guessed() {
        let empty = os("");
        let err = resolve_from(None, None, None, Some(&empty), None).expect_err("must refuse");
        assert!(err.to_string().contains("HOME"), "{err}");
    }

    /// The refusal is LAZY: `HOME` is only consulted when it is actually
    /// what the home would come from. These three rows are the cron,
    /// systemd and container invocations the refusal exists to help, and
    /// every one of them must keep working.
    #[test]
    fn unset_home_env_is_harmless_when_the_home_comes_from_elsewhere() {
        let from_flag = resolve_from(Some("/mnt/archive"), None, None, None, None).expect("--home");
        assert_eq!(from_flag.paths.home, PathBuf::from("/mnt/archive"));

        let env = os("/mnt/archive");
        let from_env = resolve_from(None, None, Some(&env), None, None).expect("TAPECTL_HOME");
        assert_eq!(from_env.paths.home, PathBuf::from("/mnt/archive"));

        let from_config = resolve_from(None, Some("/mnt/archive/config.toml"), None, None, None)
            .expect("--config");
        assert_eq!(from_config.paths.home, PathBuf::from("/mnt/archive"));
    }

    /// A non-UTF-8 `HOME` is USED, not refused and not swapped for `/root`:
    /// it names the operator's actual home directory, and a `PathBuf` holds
    /// it exactly. (`std::env::var` could not, which is how `/root` got
    /// substituted before.)
    #[test]
    fn non_utf8_home_env_is_used_as_given() {
        let weird = OsString::from(OsStr::from_bytes(b"/home/op-\xff"));
        let r = resolve_from(None, None, None, Some(&weird), None).expect("resolve");
        assert_eq!(
            r.paths.home,
            PathBuf::from(OsStr::from_bytes(b"/home/op-\xff/.tapectl"))
        );
    }

    /// The notice names the fix and its subject — the two things
    /// `tests/cli_smoke.rs` and the operator both look for.
    #[test]
    fn the_notice_names_both_the_flag_and_the_home() {
        let notice = ambiguous_config_notice(Path::new("/mnt/archive"));
        assert!(notice.contains("--home"), "{notice}");
        assert!(notice.contains("home=/mnt/archive"), "{notice}");
    }

    /// Issue #361: what the relocated home holds is listed with the words
    /// the rest of tapectl uses — stage reports, not "receipts", which now
    /// means only the recipient list a stage set was encrypted to.
    #[test]
    fn the_notice_lists_stage_reports_not_receipts() {
        let notice = ambiguous_config_notice(Path::new("/mnt/archive"));
        assert!(notice.contains("stage reports"), "{notice}");
        assert!(!notice.to_lowercase().contains("receipt"), "{notice}");
    }

    /// **Issue #258.** This test used to call [`resolve_from`] twice with
    /// the identical literal arguments and assert the two results equal
    /// each other -- `f(x) == f(x)` on a function with no interior
    /// mutability, no I/O and no randomness. That cannot fail for any
    /// implementation: a mutation that resolves every row to the wrong
    /// home just as consistently would still pass, because "consistent
    /// with itself" and "correct" are different properties, and only the
    /// first was ever checked. (The doc comment's actual claim --  that
    /// `main`'s pre-subscriber peek and `run`'s authoritative resolution
    /// cannot diverge -- is true, but for a reason no unit test proves: both
    /// call sites in `main.rs` are the identical `startup::resolve(...)`
    /// expression, so there is only ever one implementation to run.)
    ///
    /// Rewritten to pin what "the whole table" should have meant: each
    /// row's ACTUAL resolved `home` and `ambiguous_config_home`, against
    /// the same expected values the single-scenario tests above assert
    /// one precedence rule at a time. A wrong precedence decision now
    /// reddens this test, not just a nondeterministic one.
    #[test]
    fn the_resolution_matches_the_whole_precedence_table() {
        let home = os("/home/op");
        let env = os("/mnt/from-env");
        let empty = os("");
        let rows: &[ExpectedRow<'_>] = &[
            // neither flag: $HOME/.tapectl
            (
                None,
                None,
                None,
                Some(home.as_os_str()),
                "/home/op/.tapectl",
                None,
            ),
            // --home alone
            (
                Some("/mnt/a"),
                None,
                None,
                Some(home.as_os_str()),
                "/mnt/a",
                None,
            ),
            // --config alone relocates the home and is ambiguous about it
            (
                None,
                Some("/mnt/a/config.toml"),
                None,
                Some(home.as_os_str()),
                "/mnt/a",
                Some("/mnt/a"),
            ),
            // both flags, disagreeing: --home decides, unambiguously
            (
                Some("/mnt/a"),
                Some("/mnt/b/other.toml"),
                None,
                Some(home.as_os_str()),
                "/mnt/a",
                None,
            ),
            // bare relative --config: empty parent becomes "."
            (
                None,
                Some("config.toml"),
                None,
                Some(home.as_os_str()),
                ".",
                Some("."),
            ),
            // --config at the filesystem root: no parent, falls back to "."
            (
                None,
                Some("/"),
                None,
                Some(home.as_os_str()),
                ".",
                Some("."),
            ),
            // TAPECTL_HOME selects the archive like --home does
            (
                None,
                None,
                Some(env.as_os_str()),
                Some(home.as_os_str()),
                "/mnt/from-env",
                None,
            ),
            // empty TAPECTL_HOME is treated as unset, falls back to $HOME
            (
                None,
                None,
                Some(empty.as_os_str()),
                Some(home.as_os_str()),
                "/home/op/.tapectl",
                None,
            ),
            // --home alone needs no HOME at all
            (Some("/mnt/a"), None, None, None, "/mnt/a", None),
            // --home outranks TAPECTL_HOME too, not just --config
            (
                Some("/mnt/a"),
                None,
                Some(env.as_os_str()),
                Some(home.as_os_str()),
                "/mnt/a",
                None,
            ),
            // TAPECTL_HOME outranks --config
            (
                None,
                Some("/mnt/b/config.toml"),
                Some(env.as_os_str()),
                Some(home.as_os_str()),
                "/mnt/from-env",
                None,
            ),
        ];
        for (home_flag, config_flag, tapectl_home, home_env, expected_home, expected_ambiguous) in
            rows
        {
            let r = resolve_from(*home_flag, *config_flag, *tapectl_home, *home_env, None)
                .unwrap_or_else(|e| {
                    panic!("row {home_flag:?}/{config_flag:?} should resolve: {e}")
                });
            assert_eq!(
                r.paths.home,
                PathBuf::from(expected_home),
                "row {home_flag:?}/{config_flag:?}/{tapectl_home:?}/{home_env:?} \
                 resolved the wrong home"
            );
            assert_eq!(
                r.ambiguous_config_home,
                expected_ambiguous.map(PathBuf::from),
                "row {home_flag:?}/{config_flag:?} disagreed on ambiguous_config_home"
            );
        }
    }

    // ---- the system home pointer (issue #437) ----
    //
    // Every test names its pointer file inside a temp dir and its euid as a
    // parameter: nothing here reads /etc, sets a variable, or needs root.

    /// A row of the pointer's ranking: `--home`, `--config`, `TAPECTL_HOME`,
    /// `HOME`, the expected home, and what the row demonstrates.
    type PointerRow<'a> = (
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a OsStr>,
        &'a OsStr,
        PathBuf,
        &'a str,
    );

    /// A service home, an account with a `~/.tapectl` of its own, an account
    /// without one, and a way to write the pointer file.
    struct Pointer {
        dir: tempfile::TempDir,
        written: std::cell::Cell<usize>,
    }

    impl Pointer {
        const OPERATOR: u32 = 1000;

        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("svc/.tapectl")).unwrap();
            std::fs::create_dir_all(dir.path().join("dev/.tapectl")).unwrap();
            std::fs::create_dir_all(dir.path().join("op")).unwrap();
            Pointer {
                dir,
                written: std::cell::Cell::new(0),
            }
        }

        /// The service user's tapectl home, which a good pointer names.
        fn svc(&self) -> PathBuf {
            self.dir.path().join("svc/.tapectl")
        }

        /// `HOME` of an account with a `~/.tapectl` already.
        fn home_with_own(&self) -> OsString {
            self.dir.path().join("dev").into_os_string()
        }

        /// `HOME` of an account (the operator) with no `~/.tapectl`.
        fn home_without_own(&self) -> OsString {
            self.dir.path().join("op").into_os_string()
        }

        /// `<HOME>/.tapectl` for the account without one: where a fresh
        /// home would be made, and so what a fall-through would produce.
        fn fresh_default(&self) -> PathBuf {
            self.dir.path().join("op/.tapectl")
        }

        /// Write a pointer file holding `content` and return the input. Each
        /// call writes its own file, so a table of them can be built first.
        fn file(&self, content: impl AsRef<[u8]>, euid: u32) -> HomePointer {
            self.written.set(self.written.get() + 1);
            let path = self
                .dir
                .path()
                .join(format!("pointer-{}", self.written.get()));
            std::fs::write(&path, content).unwrap();
            HomePointer { path, euid }
        }

        /// A pointer whose file was never written.
        fn absent(&self, euid: u32) -> HomePointer {
            HomePointer {
                path: self.dir.path().join("no-such-pointer"),
                euid,
            }
        }

        fn good(&self) -> HomePointer {
            self.file(format!("{}\n", self.svc().display()), Self::OPERATOR)
        }
    }

    /// The whole ranking, one row per source that can compete with the
    /// pointer. The pointer is valid in every row, so each row shows what
    /// outranks it and the last shows it winning when nothing does.
    #[test]
    fn the_pointer_ranks_below_every_other_source() {
        let fx = Pointer::new();
        let ptr = fx.good();
        let env = os("/mnt/from-env");
        let own = fx.home_with_own();
        let none = fx.home_without_own();
        let own_default = PathBuf::from(&own).join(".tapectl");
        let rows: Vec<PointerRow<'_>> = vec![
            (
                Some("/mnt/flag"),
                None,
                None,
                none.as_os_str(),
                PathBuf::from("/mnt/flag"),
                "--home",
            ),
            (
                Some("/mnt/flag"),
                None,
                Some(env.as_os_str()),
                none.as_os_str(),
                PathBuf::from("/mnt/flag"),
                "--home over TAPECTL_HOME",
            ),
            (
                None,
                None,
                Some(env.as_os_str()),
                none.as_os_str(),
                PathBuf::from("/mnt/from-env"),
                "TAPECTL_HOME",
            ),
            (
                None,
                Some("/mnt/cfg/config.toml"),
                None,
                none.as_os_str(),
                PathBuf::from("/mnt/cfg"),
                "--config alone (the gate's isolation)",
            ),
            (
                None,
                None,
                None,
                own.as_os_str(),
                own_default.clone(),
                "an existing ~/.tapectl",
            ),
            (
                None,
                None,
                None,
                none.as_os_str(),
                fx.svc(),
                "nothing else: the pointer",
            ),
        ];
        for (home_flag, config_flag, env_home, home_env, expected, what) in rows {
            let r = resolve_from(home_flag, config_flag, env_home, Some(home_env), Some(&ptr))
                .unwrap_or_else(|e| panic!("{what}: should resolve: {e}"));
            assert_eq!(r.paths.home, expected, "{what}");
        }
    }

    /// Wiring: a pointer resolves like `--home` does — its config and
    /// database are inside it — and is not an ambiguous `--config`.
    #[test]
    fn a_pointer_home_is_an_ordinary_home() {
        let fx = Pointer::new();
        let home = fx.home_without_own();
        let r = resolve_from(None, None, None, Some(&home), Some(&fx.good())).unwrap();
        assert_eq!(r.paths.config_file, fx.svc().join("config.toml"));
        assert_eq!(r.paths.db_file, fx.svc().join("tapectl.db"));
        assert!(r.ambiguous_config_home.is_none());
    }

    /// Everything above the pointer wins even when the pointer is broken:
    /// a bad pointer must not turn a working invocation into an error.
    #[test]
    fn a_broken_pointer_cannot_break_what_outranks_it() {
        let fx = Pointer::new();
        let broken = fx.file("relative/home\n", Pointer::OPERATOR);
        let env = os("/mnt/from-env");
        let none = fx.home_without_own();
        let own = fx.home_with_own();
        let ok = |home_flag, config_flag, env_home, home_env: &OsString| {
            resolve_from(
                home_flag,
                config_flag,
                env_home,
                Some(home_env),
                Some(&broken),
            )
            .expect("outranks the pointer, so the pointer is never read")
        };
        assert_eq!(
            ok(Some("/mnt/flag"), None, None, &none).paths.home,
            PathBuf::from("/mnt/flag")
        );
        assert_eq!(
            ok(None, None, Some(env.as_os_str()), &none).paths.home,
            PathBuf::from("/mnt/from-env")
        );
        assert_eq!(
            ok(None, Some("/mnt/cfg/config.toml"), None, &none)
                .paths
                .home,
            PathBuf::from("/mnt/cfg")
        );
        assert_eq!(
            ok(None, None, None, &own).paths.home,
            PathBuf::from(&own).join(".tapectl")
        );
    }

    /// ADR-0012 2026-10-15 item 62: as root the pointer is ignored — not
    /// read, so not even a broken one is an error — and the home is the one
    /// root would have had without it.
    #[test]
    fn root_ignores_the_pointer_entirely() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        for (what, ptr) in [
            ("a valid pointer", fx.file(fx.svc().to_str().unwrap(), 0)),
            ("a broken pointer", fx.file("relative\n", 0)),
        ] {
            let r = resolve_from(None, None, None, Some(&none), Some(&ptr))
                .unwrap_or_else(|e| panic!("root with {what} must resolve: {e}"));
            assert_eq!(r.paths.home, fx.fresh_default(), "root with {what}");
        }
        // The same valid pointer for a non-root euid is what root skipped.
        let operator = fx.good();
        let r = resolve_from(None, None, None, Some(&none), Some(&operator)).unwrap();
        assert_eq!(
            r.paths.home,
            fx.svc(),
            "positive control: euid 1000 uses it"
        );
    }

    /// The pointer being switched off (`None`) is the pre-#437 behaviour.
    #[test]
    fn no_pointer_input_is_the_old_resolution() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        let r = resolve_from(None, None, None, Some(&none), None).unwrap();
        assert_eq!(r.paths.home, fx.fresh_default());
    }

    /// No pointer FILE is "no pointer" — every developer box and every
    /// harness — and resolves exactly as before, a fresh `~/.tapectl`.
    #[test]
    fn an_absent_pointer_file_changes_nothing() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        let r = resolve_from(
            None,
            None,
            None,
            Some(&none),
            Some(&fx.absent(Pointer::OPERATOR)),
        )
        .unwrap();
        assert_eq!(r.paths.home, fx.fresh_default());
    }

    /// A pointer that is present but wrong stops the command, naming the
    /// file — never a quiet fresh `~/.tapectl`.
    #[test]
    fn a_pointer_that_is_present_but_wrong_is_an_error_naming_it() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        let a_file = fx.dir.path().join("a-file");
        std::fs::write(&a_file, "x").unwrap();
        let missing = fx.dir.path().join("svc/gone");
        let cases: Vec<(&str, HomePointer, &str)> = vec![
            (
                "relative path",
                fx.file("svc/.tapectl", 1000),
                "not an absolute path",
            ),
            (
                "dot-relative path",
                fx.file("./svc/.tapectl\n", 1000),
                "not an absolute path",
            ),
            ("empty file", fx.file("", 1000), "empty"),
            ("blank file", fx.file("  \n\n", 1000), "empty"),
            (
                "two lines",
                fx.file(format!("{}\n/srv/other\n", fx.svc().display()), 1000),
                "more than one line",
            ),
            (
                "missing target",
                fx.file(missing.to_str().unwrap(), 1000),
                "does not exist",
            ),
            (
                "target is a file",
                fx.file(a_file.to_str().unwrap(), 1000),
                "not a directory",
            ),
            (
                "not UTF-8",
                fx.file(b"/srv/\xff\xfe", 1000),
                "not valid UTF-8",
            ),
            (
                // Readable by no one: a directory in the file's place.
                "unreadable",
                HomePointer {
                    path: fx.dir.path().join("svc"),
                    euid: 1000,
                },
                "cannot be read",
            ),
        ];
        for (what, ptr, reason) in cases {
            let err = resolve_from(None, None, None, Some(&none), Some(&ptr))
                .expect_err(&format!("{what}: must refuse"))
                .to_string();
            assert!(
                err.contains(&ptr.path.display().to_string()),
                "{what}: must name the pointer file: {err}"
            );
            assert!(err.contains(reason), "{what}: want '{reason}': {err}");
            assert!(err.contains("--home"), "{what}: must say how out: {err}");
            assert!(
                !fx.fresh_default().exists(),
                "{what}: resolving must not create a home"
            );
        }
    }

    /// Surrounding blanks and the newline `echo` adds are not part of the
    /// path.
    #[test]
    fn the_pointer_path_is_trimmed() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        for content in [
            format!("{}", fx.svc().display()),
            format!("{}\n", fx.svc().display()),
            format!("  {}  \r\n", fx.svc().display()),
        ] {
            let ptr = fx.file(content.as_bytes(), 1000);
            let r = resolve_from(None, None, None, Some(&none), Some(&ptr)).unwrap();
            assert_eq!(r.paths.home, fx.svc(), "{content:?}");
        }
    }

    /// A dangling `~/.tapectl` (or one this account cannot stat) is still
    /// "has a `~/.tapectl`": the pointer never redirects it.
    #[test]
    fn a_dangling_own_home_still_outranks_the_pointer() {
        let fx = Pointer::new();
        let dangling = fx.dir.path().join("dangling");
        std::fs::create_dir_all(&dangling).unwrap();
        std::os::unix::fs::symlink(fx.dir.path().join("nowhere"), dangling.join(".tapectl"))
            .unwrap();
        let home = dangling.clone().into_os_string();
        let r = resolve_from(None, None, None, Some(&home), Some(&fx.good())).unwrap();
        assert_eq!(r.paths.home, dangling.join(".tapectl"));
    }

    /// No `HOME` means there is no `~/.tapectl` to find, so the pointer
    /// applies — and with no pointer the old refusal stands.
    #[test]
    fn an_unset_home_uses_the_pointer_or_is_refused_as_before() {
        let fx = Pointer::new();
        let r = resolve_from(None, None, None, None, Some(&fx.good())).unwrap();
        assert_eq!(r.paths.home, fx.svc());
        let err = resolve_from(None, None, None, None, Some(&fx.absent(1000)))
            .expect_err("no HOME and no pointer must still refuse");
        assert!(err.to_string().contains("HOME is not set"), "{err}");
        let root = resolve_from(None, None, None, None, Some(&fx.file("/x", 0)))
            .expect_err("root with no HOME refuses too: the pointer is off");
        assert!(root.to_string().contains("HOME is not set"), "{root}");
    }

    /// `TAPECTL_HOME_POINTER` is read in `resolve`, here as a pure function.
    #[test]
    fn the_pointer_location_defaults_and_is_overridable() {
        assert_eq!(DEFAULT_HOME_POINTER, "/etc/tapectl/home");
        assert_eq!(
            pointer_path_from_env(None),
            PathBuf::from("/etc/tapectl/home")
        );
        assert_eq!(
            pointer_path_from_env(Some(OsStr::new(""))),
            PathBuf::from("/etc/tapectl/home"),
            "an empty variable is an unexpanded one: the default"
        );
        assert_eq!(
            pointer_path_from_env(Some(OsStr::new("/tmp/x/home"))),
            PathBuf::from("/tmp/x/home")
        );
    }

    // ---- the home's source, root, and "not initialized" (ADR-0012 item 213) ----

    /// `--home`, `--config`, `TAPECTL_HOME`, `HOME`, and the source expected.
    type SourceRow<'a> = (
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a OsStr>,
        &'a OsStr,
        HomeSource,
    );

    /// Every rung of the precedence names itself, so `status`, `config
    /// check` and the "not initialized" error can say why this home.
    #[test]
    fn each_rule_names_its_source() {
        let fx = Pointer::new();
        let ptr = fx.good();
        let env = os("/mnt/from-env");
        let own = fx.home_with_own();
        let none = fx.home_without_own();
        let rows: Vec<SourceRow<'_>> = vec![
            (
                Some("/mnt/flag"),
                None,
                None,
                none.as_os_str(),
                HomeSource::HomeFlag,
            ),
            (
                Some("/mnt/flag"),
                None,
                Some(env.as_os_str()),
                none.as_os_str(),
                HomeSource::HomeFlag,
            ),
            (
                None,
                None,
                Some(env.as_os_str()),
                none.as_os_str(),
                HomeSource::TapectlHomeEnv,
            ),
            (
                None,
                Some("/mnt/cfg/config.toml"),
                None,
                none.as_os_str(),
                HomeSource::ConfigFlag,
            ),
            (None, None, None, own.as_os_str(), HomeSource::OwnHome),
            (
                None,
                None,
                None,
                none.as_os_str(),
                HomeSource::Pointer(ptr.path.clone()),
            ),
        ];
        for (home_flag, config_flag, env_home, home_env, want) in rows {
            let r =
                resolve_from(home_flag, config_flag, env_home, Some(home_env), Some(&ptr)).unwrap();
            assert_eq!(r.source, want, "{home_flag:?}/{config_flag:?}/{env_home:?}");
        }
        // No pointer file and no ~/.tapectl: the default, where init makes one.
        let r = resolve_from(None, None, None, Some(&none), Some(&fx.absent(1000))).unwrap();
        assert_eq!(r.source, HomeSource::Default);
        assert_eq!(r.pointer_file, None);
        // The pointer file is recorded whatever chose the home.
        let r = resolve_from(Some("/mnt/flag"), None, None, Some(&none), Some(&ptr)).unwrap();
        assert_eq!(r.pointer_file.as_deref(), Some(ptr.path.as_path()));
    }

    /// The line `status` and `config check` print names the home and why.
    #[test]
    fn the_home_line_names_the_path_and_the_rule() {
        let fx = Pointer::new();
        let ptr = fx.good();
        let none = fx.home_without_own();
        let r = resolve_from(None, None, None, Some(&none), Some(&ptr)).unwrap();
        let line = r.home_line();
        assert!(
            line.starts_with(&format!("home: {} (", fx.svc().display())),
            "{line}"
        );
        assert!(
            line.contains(&format!("the home pointer {}", ptr.path.display())),
            "{line}"
        );
        let env = os("/mnt/e");
        let r = resolve_from(None, None, Some(&env), Some(&none), None).unwrap();
        assert_eq!(r.home_line(), "home: /mnt/e (named by TAPECTL_HOME)");
        let r = resolve_from(Some("/mnt/f"), None, None, Some(&none), None).unwrap();
        assert_eq!(r.home_line(), "home: /mnt/f (named by --home)");
        assert_eq!(r.source.key(), "home_flag");
    }

    /// OQ10: root is refused only with a pointer file present and neither
    /// `--home` nor a non-empty `TAPECTL_HOME`; it names `tapectl-op`.
    #[test]
    fn root_is_refused_beside_a_pointer_unless_the_home_is_named() {
        let fx = Pointer::new();
        let ptr = fx.good().path;
        let absent = fx.absent(0).path;
        let env = os("/mnt/e");
        let empty = os("");
        let refused = root_refusal(0, &ptr, None, None).expect("root beside a pointer");
        assert!(refused.contains("tapectl-op"), "{refused}");
        assert!(refused.contains(&ptr.display().to_string()), "{refused}");
        assert!(
            refused.contains(&fx.svc().display().to_string()),
            "names the home: {refused}"
        );
        assert!(refused.contains("--home"), "{refused}");
        // An empty TAPECTL_HOME is an unset one.
        assert!(root_refusal(0, &ptr, None, Some(&empty)).is_some());
        // Named: not refused.
        assert_eq!(root_refusal(0, &ptr, Some("/srv/h"), None), None);
        assert_eq!(root_refusal(0, &ptr, None, Some(&env)), None);
        // No pointer, or not root: not refused.
        assert_eq!(root_refusal(0, &absent, None, None), None);
        assert_eq!(root_refusal(1000, &ptr, None, None), None);
        // A pointer root cannot parse still refuses (it is not read for the home).
        let broken = fx.file("relative\n", 0).path;
        assert!(root_refusal(0, &broken, None, None).is_some());
    }

    fn not_initialized(
        home_flag: Option<&str>,
        env: Option<&OsStr>,
        home_env: &OsStr,
        pointer: Option<&HomePointer>,
    ) -> String {
        not_initialized_message(
            &resolve_from(home_flag, None, env, Some(home_env), pointer).unwrap(),
        )
    }

    /// Item 213: the error names the path and the rule, and offers `init`
    /// only where there is no pointer and no `TAPECTL_HOME`.
    #[test]
    fn not_initialized_names_the_path_and_rule_and_offers_init_only_for_a_new_archive() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        let absent = fx.absent(1000);

        // A new archive: the default ~/.tapectl, no pointer.
        let msg = not_initialized(None, None, &none, Some(&absent));
        assert!(msg.contains("not initialized"), "{msg}");
        assert!(
            msg.contains(&fx.fresh_default().display().to_string()),
            "{msg}"
        );
        assert!(msg.contains("nothing named a home"), "{msg}");
        assert!(msg.contains("`tapectl init`"), "{msg}");
        // Review 15 UX1-3: items 227-228 send a new operator to `setup`.
        assert!(msg.contains("`tapectl setup`"), "{msg}");

        // --home, no pointer: init offered with the same --home.
        let msg = not_initialized(Some("/mnt/new"), None, &none, Some(&absent));
        assert!(msg.contains("--home named it"), "{msg}");
        assert!(msg.contains("`tapectl --home /mnt/new init`"), "{msg}");
        assert!(msg.contains("`tapectl --home /mnt/new setup`"), "{msg}");

        // TAPECTL_HOME: the archive should exist; no init.
        let env = os("/mnt/env-home");
        let msg = not_initialized(None, Some(&env), &none, Some(&absent));
        assert!(msg.contains("/mnt/env-home"), "{msg}");
        assert!(msg.contains("TAPECTL_HOME named it"), "{msg}");
        assert!(!msg.contains("init`"), "{msg}");

        // A home pointer on the host (here it names an empty directory): no init.
        let empty_home = fx.dir.path().join("empty-home");
        std::fs::create_dir_all(&empty_home).unwrap();
        let ptr = fx.file(empty_home.to_str().unwrap(), 1000);
        let msg = not_initialized(None, None, &none, Some(&ptr));
        assert!(msg.contains(&empty_home.display().to_string()), "{msg}");
        assert!(
            msg.contains(&format!("the home pointer {} named it", ptr.path.display())),
            "{msg}"
        );
        assert!(msg.contains("tapectl-op"), "{msg}");
        assert!(!msg.contains("init`"), "{msg}");

        // --home on a host with a pointer: still no init.
        let msg = not_initialized(Some("/mnt/typo"), None, &none, Some(&ptr));
        assert!(msg.contains("--home named it"), "{msg}");
        assert!(!msg.contains("init`"), "{msg}");

        // An empty ~/.tapectl beside a pointer: it outranks the pointer, said so.
        let own = fx.home_with_own();
        let msg = not_initialized(None, None, &own, Some(&ptr));
        assert!(msg.contains("outranks the home pointer"), "{msg}");
        assert!(!msg.contains("init`"), "{msg}");
    }

    /// Review 17 P-3: a home with no catalog that still holds keys or a
    /// `config.toml` has lost it. The message names `db import` first, the
    /// rebuild from the tapes after it, and `init`/`setup` last, as a new
    /// archive's, whatever rule chose the home; an empty `keys/` is no
    /// archive's remains.
    #[test]
    fn a_home_whose_catalog_is_missing_names_the_way_back_before_init() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        let absent = fx.absent(1000);
        let home = fx.dir.path().join("lost home");
        std::fs::create_dir_all(home.join("keys")).unwrap();
        let flag = home.to_str().unwrap();
        let word = format!("tapectl --home '{flag}'");

        // Nothing in it: a new archive's.
        let msg = not_initialized(Some(flag), None, &none, Some(&absent));
        assert!(msg.contains("To start a new archive there"), "{msg}");

        for (left, holds) in [
            ("config.toml", "holds a config.toml,"),
            (
                "keys/op-primary.age.key",
                "holds keys (keys/) and a config.toml,",
            ),
        ] {
            std::fs::write(home.join(left), "x").unwrap();
            let msg = not_initialized(Some(flag), None, &none, Some(&absent));
            assert!(msg.contains("is not initialized at"), "{msg}");
            assert!(msg.contains(holds), "{msg}");
            assert!(!msg.contains("To start a new archive there"), "{msg}");
            assert_eq!(
                msg.contains("move keys/ out of the home"),
                left.starts_with("keys"),
                "{msg}"
            );
            let order = [
                format!("`{word} db import BACKUP`"),
                format!("`{word} status`"),
                format!("`{word} init --operator NAME --escrow-public-key KEY`"),
                format!(
                    "`{word} catalog rebuild --from-volume --key OPERATOR-KEY --device DEVICE`"
                ),
                "`init` without that KEY, and `setup`, are for a NEW archive".to_string(),
            ]
            .map(|named| {
                msg.find(&named)
                    .unwrap_or_else(|| panic!("{named}\nin: {msg}"))
            });
            assert!(order.is_sorted(), "{order:?}: {msg}");
        }

        // The home the pointer names, and TAPECTL_HOME's: the same.
        let ptr = fx.file(flag, 1000);
        let msg = not_initialized(None, None, &none, Some(&ptr));
        assert!(msg.contains("`tapectl-op db import BACKUP`"), "{msg}");
        let env = os(flag);
        let msg = not_initialized(None, Some(&env), &none, Some(&absent));
        assert!(msg.contains("`tapectl db import BACKUP`"), "{msg}");

        // An own home beside a pointer is not called empty when it is not.
        let own = fx.home_with_own();
        std::fs::write(std::path::Path::new(&own).join(".tapectl/config.toml"), "x").unwrap();
        let msg = not_initialized(None, None, &own, Some(&ptr));
        assert!(msg.contains("outranks the home pointer"), "{msg}");
        assert!(!msg.contains("remove the empty"), "{msg}");
    }

    /// #524 criterion 2: where `init` is offered, the message says what a
    /// plain one mints and names the recovery form the Heir Kit's sheet
    /// prints, and offers it in the same two places `init` is offered.
    #[test]
    fn not_initialized_says_what_a_plain_init_mints_and_names_the_recovery_form() {
        let fx = Pointer::new();
        let none = fx.home_without_own();
        let absent = fx.absent(1000);
        let recovery = "`tapectl init --operator NAME --escrow-public-key KEY`";

        let msg = not_initialized(None, None, &none, Some(&absent));
        assert!(msg.contains("`tapectl init`"), "{msg}");
        assert!(msg.contains("NEW escrow identity"), "{msg}");
        assert!(msg.contains("secret"), "{msg}");
        assert!(msg.contains("no tape knows"), "{msg}");
        assert!(msg.contains(recovery), "{msg}");

        let msg = not_initialized(Some("/mnt/new"), None, &none, Some(&absent));
        assert!(msg.contains("`tapectl --home /mnt/new init`"), "{msg}");
        assert!(msg.contains("NEW escrow identity"), "{msg}");
        assert!(
            msg.contains("`tapectl --home /mnt/new init --operator NAME --escrow-public-key KEY`"),
            "{msg}"
        );

        // Item 213 stands: where init is not offered, neither is the recovery form.
        let env = os("/mnt/env-home");
        let msg = not_initialized(None, Some(&env), &none, Some(&absent));
        assert!(!msg.contains("escrow"), "{msg}");
    }

    // ---- peek_logging_config ----

    /// No config file at all (a fresh machine, pre-`init`) must not be an
    /// error — it is the bootstrap case.
    #[test]
    fn peeking_a_missing_config_yields_the_defaults() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("nonexistent"));
        let logging = peek_logging_config(&paths);
        assert_eq!(logging.level, LoggingConfig::default().level);
        assert_eq!(logging.format, LoggingConfig::default().format);
    }

    /// The peek's actual job: a `[logging]` table governs the subscriber.
    #[test]
    fn peeking_reads_the_logging_table() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().to_path_buf());
        std::fs::write(
            &paths.config_file,
            "[logging]\nlevel = \"error\"\nformat = \"json\"\n",
        )
        .unwrap();
        let logging = peek_logging_config(&paths);
        assert_eq!(logging.level, "error");
        assert_eq!(logging.format, "json");
    }

    /// Unparseable TOML defaults rather than failing: the authoritative
    /// error still comes from `Config::load`, which must be allowed to be
    /// the one that reports it.
    #[test]
    fn peeking_unparseable_toml_yields_the_defaults() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().to_path_buf());
        std::fs::write(&paths.config_file, "this is not [ valid toml").unwrap();
        assert_eq!(
            peek_logging_config(&paths).level,
            LoggingConfig::default().level
        );
    }

    /// Issue #357: colour only on a terminal, and never under a non-empty
    /// `NO_COLOR`. The whole table, since each input is a parameter.
    #[test]
    fn log_colour_follows_the_terminal_and_no_color() {
        let set = OsStr::new("1");
        let empty = OsStr::new("");
        let rows: [(bool, Option<&OsStr>, bool); 6] = [
            (true, None, true),
            (true, Some(empty), true),
            (true, Some(set), false),
            (false, None, false),
            (false, Some(empty), false),
            (false, Some(set), false),
        ];
        for (tty, no_color, want) in rows {
            assert_eq!(
                log_ansi(tty, no_color),
                want,
                "stderr_is_terminal={tty}, NO_COLOR={no_color:?}"
            );
        }
    }

    // ---- `[paths]` and the system config (2.6.0, ADR-0012 item 372) ----
    //
    // As for the pointer: every file is in a temp dir and the euid is a
    // parameter. Nothing here reads /etc, sets a variable, or needs root.

    /// A host as the package leaves it: `etc/config.toml` (the system
    /// config), a state folder elsewhere, a logs folder that is named and
    /// not made, an account with no `~/.tapectl` (`op`) and one with its own
    /// (`dev`).
    struct System {
        dir: tempfile::TempDir,
    }

    impl System {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for d in ["etc", "state", "op", "dev/.tapectl"] {
                std::fs::create_dir_all(dir.path().join(d)).unwrap();
            }
            System { dir }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn config(&self) -> PathBuf {
            self.path("etc/config.toml")
        }

        fn state(&self) -> PathBuf {
            self.path("state")
        }

        /// Named by [`Self::split`] and never created: resolution makes
        /// no directory.
        fn logs(&self) -> PathBuf {
            self.path("log")
        }

        /// `HOME` of an account with no `~/.tapectl`.
        fn op(&self) -> OsString {
            self.path("op").into_os_string()
        }

        /// `HOME` of an account with a `~/.tapectl` already.
        fn dev(&self) -> OsString {
            self.path("dev").into_os_string()
        }

        fn own_home(&self) -> PathBuf {
            self.path("dev/.tapectl")
        }

        /// A `[paths]` table naming this host's state and logs folders.
        fn split(&self) -> String {
            paths_table(Some(&self.state()), Some(&self.logs()))
        }

        /// Write `body` as the system config; the rung's input for `euid`.
        fn system(&self, body: &str, euid: u32) -> SystemConfigFile {
            std::fs::write(self.config(), body).unwrap();
            SystemConfigFile {
                path: self.config(),
                euid,
            }
        }

        /// The uid that owns `folder`: the account the two-archives rule
        /// is about. As root the folder is first given to an ordinary uid,
        /// since uid 0 switches the rung off.
        fn owner_of(&self, folder: &Path) -> u32 {
            use std::os::unix::fs::MetadataExt;
            let uid = std::fs::metadata(folder).unwrap().uid();
            if uid != 0 {
                return uid;
            }
            std::os::unix::fs::chown(folder, Some(4242), None).unwrap();
            4242
        }

        /// The state folder's owner: the service user.
        fn service(&self) -> u32 {
            self.owner_of(&self.state())
        }

        /// An account that is neither root nor the state folder's owner.
        fn operator(&self) -> u32 {
            self.service() + 1
        }
    }

    /// A `[paths]` table with the keys given.
    fn paths_table(state: Option<&Path>, logs: Option<&Path>) -> String {
        let mut text = "[logging]\nlevel = \"info\"\n\n[paths]\n".to_string();
        if let Some(state) = state {
            text.push_str(&format!("state = \"{}\"\n", state.display()));
        }
        if let Some(logs) = logs {
            text.push_str(&format!("logs = \"{}\"\n", logs.display()));
        }
        text
    }

    /// The whole ranking with a system config on the host, one row per
    /// source that can compete with it. The system config and the pointer
    /// are both valid in every row, so each row shows what outranks the
    /// system config and the last shows it winning, over the pointer.
    #[test]
    fn the_system_config_ranks_below_an_own_home_and_above_the_pointer() {
        let fx = System::new();
        let pointer_fx = Pointer::new();
        let ptr = pointer_fx.good();
        let sys = fx.system(&fx.split(), fx.operator());
        let env = os("/mnt/from-env");
        let (op, dev) = (fx.op(), fx.dev());
        type Row<'a> = (
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a OsStr>,
            &'a OsStr,
            PathBuf,
            HomeSource,
            &'a str,
        );
        let rows: Vec<Row<'_>> = vec![
            (
                Some("/mnt/flag"),
                None,
                None,
                op.as_os_str(),
                PathBuf::from("/mnt/flag"),
                HomeSource::HomeFlag,
                "--home",
            ),
            (
                Some("/mnt/flag"),
                None,
                Some(env.as_os_str()),
                op.as_os_str(),
                PathBuf::from("/mnt/flag"),
                HomeSource::HomeFlag,
                "--home over TAPECTL_HOME",
            ),
            (
                None,
                None,
                Some(env.as_os_str()),
                op.as_os_str(),
                PathBuf::from("/mnt/from-env"),
                HomeSource::TapectlHomeEnv,
                "TAPECTL_HOME",
            ),
            (
                None,
                Some("/mnt/cfg/config.toml"),
                None,
                op.as_os_str(),
                PathBuf::from("/mnt/cfg"),
                HomeSource::ConfigFlag,
                "--config alone",
            ),
            (
                None,
                None,
                None,
                dev.as_os_str(),
                fx.own_home(),
                HomeSource::OwnHome,
                "an existing ~/.tapectl, for an account that does not own the state folder",
            ),
            (
                None,
                None,
                None,
                op.as_os_str(),
                fx.state(),
                HomeSource::SystemConfig(fx.config()),
                "nothing else: the system config, before the pointer",
            ),
        ];
        for (home_flag, config_flag, env_home, home_env, expected, source, what) in rows {
            let r = resolve_from_host(
                home_flag,
                config_flag,
                env_home,
                Some(home_env),
                Some(&ptr),
                Some(&sys),
            )
            .unwrap_or_else(|e| panic!("{what}: should resolve: {e}"));
            assert_eq!(r.paths.home, expected, "{what}");
            assert_eq!(r.source, source, "{what}");
            assert_eq!(r.layout_fault, None, "{what}");
            // Recorded whatever chose the home, as the pointer's file is.
            assert_eq!(r.system_config_file, Some(fx.config()), "{what}");
        }

        // The pointer is still read after it: with no system config file
        // the same account gets the home the pointer names.
        let absent = SystemConfigFile {
            path: fx.path("etc/no-such-config.toml"),
            euid: fx.operator(),
        };
        let r = resolve_from_host(None, None, None, Some(&op), Some(&ptr), Some(&absent)).unwrap();
        assert_eq!(r.source, HomeSource::Pointer(ptr.path.clone()));
        assert_eq!(r.paths.home, pointer_fx.svc());
        assert_eq!(r.system_config_file, None);
        // With neither, `~/.tapectl` is where a new home would be made.
        let r = resolve_from_host(
            None,
            None,
            None,
            Some(&op),
            Some(&pointer_fx.absent(1000)),
            Some(&absent),
        )
        .unwrap();
        assert_eq!(r.source, HomeSource::Default);
        assert_eq!(r.paths.home, fx.path("op/.tapectl"));
        // An unset HOME is no obstacle to the rung, as for the pointer.
        let r = resolve_from_host(None, None, None, None, None, Some(&sys)).unwrap();
        assert_eq!(r.source, HomeSource::SystemConfig(fx.config()));
        // Switched off (`None`), a host's system config is never looked at:
        // the five-input resolution every other test in this module uses.
        let r = resolve_from(None, None, None, Some(&op), None).unwrap();
        assert_eq!(r.source, HomeSource::Default);
        assert_eq!(r.system_config_file, None);
        assert!(!fx.logs().exists(), "resolution creates no directory");
        assert!(!fx.path("op/.tapectl").exists());
    }

    /// One rung of the precedence, set up under `dir`: the inputs that reach
    /// it, the config file it chooses, and the home it chooses for a config
    /// without `[paths]`.
    struct Rung {
        name: &'static str,
        home_flag: Option<String>,
        config_flag: Option<String>,
        tapectl_home: Option<OsString>,
        home_env: OsString,
        pointer: Option<HomePointer>,
        system: Option<SystemConfigFile>,
        config_file: PathBuf,
        home: PathBuf,
        source: HomeSource,
        ambiguous: bool,
    }

    impl Rung {
        fn resolve(&self) -> Result<Startup> {
            resolve_from_host(
                self.home_flag.as_deref(),
                self.config_flag.as_deref(),
                self.tapectl_home.as_deref(),
                Some(&self.home_env),
                self.pointer.as_ref(),
                self.system.as_ref(),
            )
        }
    }

    /// Every rung that chooses a config file, each in folders of its own
    /// under `dir`. (`~/.tapectl` as the place a new home is made has no
    /// config to carry a table: a config there makes it an existing home.)
    fn rungs(dir: &Path) -> Vec<Rung> {
        let text = |p: PathBuf| p.to_str().unwrap().to_string();
        let op = dir.join("op");
        std::fs::create_dir_all(&op).unwrap();
        std::fs::create_dir_all(dir.join("dev/.tapectl")).unwrap();
        std::fs::create_dir_all(dir.join("svc")).unwrap();
        let pointer = dir.join("pointer");
        std::fs::write(&pointer, format!("{}\n", dir.join("svc").display())).unwrap();
        let rung = |name, home: &str, config_file: &str, source: HomeSource| Rung {
            name,
            home_flag: None,
            config_flag: None,
            tapectl_home: None,
            home_env: op.clone().into_os_string(),
            pointer: None,
            system: None,
            config_file: dir.join(config_file),
            home: dir.join(home),
            source,
            ambiguous: false,
        };
        vec![
            Rung {
                home_flag: Some(text(dir.join("a"))),
                ..rung("--home", "a", "a/config.toml", HomeSource::HomeFlag)
            },
            Rung {
                tapectl_home: Some(dir.join("b").into_os_string()),
                ..rung(
                    "TAPECTL_HOME",
                    "b",
                    "b/config.toml",
                    HomeSource::TapectlHomeEnv,
                )
            },
            Rung {
                config_flag: Some(text(dir.join("c/config.toml"))),
                ambiguous: true,
                ..rung(
                    "--config alone",
                    "c",
                    "c/config.toml",
                    HomeSource::ConfigFlag,
                )
            },
            Rung {
                home_flag: Some(text(dir.join("d"))),
                config_flag: Some(text(dir.join("elsewhere/alt.toml"))),
                ..rung(
                    "--home with --config",
                    "d",
                    "elsewhere/alt.toml",
                    HomeSource::HomeFlag,
                )
            },
            Rung {
                home_env: dir.join("dev").into_os_string(),
                ..rung(
                    "an existing ~/.tapectl",
                    "dev/.tapectl",
                    "dev/.tapectl/config.toml",
                    HomeSource::OwnHome,
                )
            },
            Rung {
                system: Some(SystemConfigFile {
                    path: dir.join("etc/tapectl.toml"),
                    euid: 1000,
                }),
                ..rung(
                    "the system config",
                    "etc",
                    "etc/tapectl.toml",
                    HomeSource::SystemConfig(dir.join("etc/tapectl.toml")),
                )
            },
            Rung {
                pointer: Some(HomePointer {
                    path: pointer.clone(),
                    euid: 1000,
                }),
                ..rung(
                    "the pointer",
                    "svc",
                    "svc/config.toml",
                    HomeSource::Pointer(pointer.clone()),
                )
            },
        ]
    }

    /// Plan 3.3, rule 1: after ANY rung has chosen the config file, its
    /// `[paths]` places the state and the logs. Every rung, with no config,
    /// a config without the table, and a table with only `state`, only
    /// `logs`, and both.
    ///
    /// A table without `state` leaves the home where the rung put it; the
    /// `--home with --config` row is the one where that is not the config's
    /// own folder, and it shows a `logs` key moving the logs and not the
    /// archive. With a `state` that row names two archives, `--home`'s and
    /// the file's, and is refused naming both (the plan's section 15; until
    /// that ruling this test pinned `state` as the winner).
    #[test]
    fn paths_place_the_state_and_the_logs_on_every_rung() {
        // What the config holds: `None` is no file; then whether it has the
        // table, a `state` and a `logs`.
        type Variant = (&'static str, Option<(bool, bool, bool)>);
        let variants: [Variant; 6] = [
            ("no config file", None),
            ("a config without [paths]", Some((false, false, false))),
            ("an empty [paths]", Some((true, false, false))),
            ("only state", Some((true, true, false))),
            ("only logs", Some((true, false, true))),
            ("state and logs", Some((true, true, true))),
        ];
        let (mut seen, mut refused) = (0, 0);
        for (variant, config) in variants {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let state = dir.join("state");
            let logs = dir.join("log");
            std::fs::create_dir(&state).unwrap();
            for rung in rungs(dir) {
                let what = format!("{}, {variant}", rung.name);
                let system = matches!(rung.source, HomeSource::SystemConfig(_));
                let (has_state, has_logs) = match config {
                    // The system config's rung exists only where its file does.
                    None if system => continue,
                    None => (false, false),
                    Some((table, has_state, has_logs)) => {
                        let body = if table {
                            paths_table(has_state.then_some(&*state), has_logs.then_some(&*logs))
                        } else {
                            "[logging]\nlevel = \"info\"\n".to_string()
                        };
                        std::fs::create_dir_all(rung.config_file.parent().unwrap()).unwrap();
                        std::fs::write(&rung.config_file, body).unwrap();
                        (has_state, has_logs)
                    }
                };
                if has_state && rung.home_flag.is_some() && rung.config_flag.is_some() {
                    match rung.resolve() {
                        Err(TapectlError::Layout(refusal)) => assert_eq!(
                            refusal,
                            LayoutRefusal::HomeAndConfigDisagree {
                                home: rung.home.clone(),
                                config_file: rung.config_file.clone(),
                                state: state.clone(),
                                by_env: false,
                            },
                            "{what}"
                        ),
                        other => panic!("{what}: two archives were named: {other:?}"),
                    }
                    refused += 1;
                    continue;
                }
                let r = rung
                    .resolve()
                    .unwrap_or_else(|e| panic!("{what}: should resolve: {e}"));
                let want_home = if has_state {
                    state.clone()
                } else {
                    rung.home.clone()
                };
                let want_logs = if has_logs {
                    logs.clone()
                } else {
                    want_home.join("logs")
                };
                assert_eq!(r.source, rung.source, "{what}");
                assert_eq!(r.paths.home, want_home, "{what}");
                assert_eq!(r.paths.config_file, rung.config_file, "{what}");
                assert_eq!(r.paths.logs_dir, want_logs, "{what}");
                assert_eq!(r.paths.db_file, want_home.join("tapectl.db"), "{what}");
                assert_eq!(r.paths.keys_dir, want_home.join("keys"), "{what}");
                assert_eq!(
                    r.paths.stage_reports_dir,
                    want_home.join("stage-reports"),
                    "{what}"
                );
                assert_eq!(r.paths.work_dir, want_home.join("tmp"), "{what}");
                // `--config` alone is announced for a config without the
                // table; one that has it names its own archive.
                let has_table = config.is_some_and(|(table, _, _)| table);
                assert_eq!(
                    r.ambiguous_config_home,
                    (rung.ambiguous && !has_table).then(|| want_home.clone()),
                    "{what}"
                );
                assert_eq!(
                    r.layout,
                    config.filter(|(table, _, _)| *table).map(|_| PathsConfig {
                        state: has_state.then(|| state.clone()),
                        logs: has_logs.then(|| logs.clone()),
                    }),
                    "{what}"
                );
                assert_eq!(r.layout_fault, None, "{what}");
                r.require_layout()
                    .unwrap_or_else(|e| panic!("{what}: nothing is wrong: {e}"));
                seen += 1;
            }
            assert!(!logs.exists(), "{variant}: resolution creates no directory");
        }
        assert_eq!(refused, 2, "`state` and `state and logs`");
        assert_eq!(seen + refused, 6 * 7 - 1, "every rung met every variant");
    }

    /// `--home DIR --config FILE` where the file's `state` is DIR: one
    /// archive, named twice, by another spelling too, and before the folder
    /// is there. It is the line [`Startup::command_word`] prints. Any other
    /// folder is refused, one that is not there included.
    #[test]
    fn home_and_a_config_that_agrees_are_one_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let config = tmp.path().join("etc.toml");
        std::fs::write(&config, paths_table(Some(&state), None)).unwrap();
        let config = config.to_str().unwrap();
        let resolve = |home: &str| resolve_from(Some(home), Some(config), None, None, None);
        let plain = state.to_str().unwrap().to_string();

        // Not there yet: the state folder that is missing is what is said.
        for home in [plain.clone(), format!("{plain}/")] {
            let r = resolve(&home).unwrap();
            assert!(
                matches!(r.layout_fault, Some(LayoutRefusal::StateMissing { .. })),
                "{home}: {:?}",
                r.layout_fault
            );
        }
        std::fs::create_dir(&state).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&state, &link).unwrap();
        for home in [plain.clone(), link.to_str().unwrap().to_string()] {
            let r = resolve(&home).unwrap();
            assert_eq!(r.paths.home, state, "{home}");
            assert_eq!(r.layout_fault, None, "{home}");
        }
        assert_eq!(
            resolve(&plain).unwrap().command_word(),
            format!("tapectl --home {plain} --config {config}")
        );
        for other in [tmp.path().join("gone"), tmp.path().to_path_buf()] {
            let refused = resolve(other.to_str().unwrap()).unwrap_err();
            let said = refused.to_string();
            assert!(
                matches!(
                    refused,
                    TapectlError::Layout(LayoutRefusal::HomeAndConfigDisagree { .. })
                ),
                "{said}"
            );
            for named in [other.to_str().unwrap(), config, &plain] {
                assert!(said.contains(named), "{named}: {said}");
            }
        }
    }

    /// What names an archive, by the same order as the resolution, without
    /// resolving it.
    #[test]
    fn the_source_the_command_names_is_known_without_resolving() {
        let env = OsStr::new("/e");
        for (home, config, tapectl_home, want) in [
            (Some("/h"), Some("/c"), Some(env), HomeSource::HomeFlag),
            (None, Some("/c"), Some(env), HomeSource::TapectlHomeEnv),
            (None, Some("/c"), None, HomeSource::ConfigFlag),
            (
                None,
                Some("/c"),
                Some(OsStr::new("")),
                HomeSource::ConfigFlag,
            ),
            (None, None, Some(OsStr::new("")), HomeSource::Default),
            (None, None, None, HomeSource::Default),
        ] {
            assert_eq!(named_source(home, config, tapectl_home), want);
        }
    }

    /// A row of [`a_config_that_cannot_say_where_the_archive_is_is_a_fault`]:
    /// what the config holds, and whether the fault is the one expected.
    type FaultRow<'a> = (&'a str, &'a str, fn(&LayoutRefusal) -> bool);

    /// Plan 3.3: a config that does not parse is never read as "no
    /// `[paths]`, so beside the file". The resolution succeeds, because
    /// `config check` and `setup` must still run, and carries the typed
    /// refusal every other command is refused with. On every rung: the
    /// wrapper's `--config /etc/tapectl/config.toml` must not look for a
    /// catalog in `/etc/tapectl` either.
    #[test]
    fn a_config_that_cannot_say_where_the_archive_is_is_a_fault() {
        let rows: [FaultRow<'_>; 4] = [
            ("not TOML", "[paths\nstate = ", |f| {
                matches!(f, LayoutRefusal::ConfigNotToml { .. })
            }),
            ("a [paths] with a typo", "[paths]\nstat = \"/s\"\n", |f| {
                matches!(f, LayoutRefusal::PathsMalformed { .. })
            }),
            ("a state that is not a path", "[paths]\nstate = 3\n", |f| {
                matches!(f, LayoutRefusal::PathsMalformed { .. })
            }),
            (
                "a relative state",
                "[paths]\nstate = \"var/lib/tapectl\"\n",
                |f| matches!(f, LayoutRefusal::RelativePath { key: "state", .. }),
            ),
        ];
        let mut seen = 0;
        for (case, body, is_expected) in rows {
            let tmp = tempfile::tempdir().unwrap();
            for rung in rungs(tmp.path()) {
                let what = format!("{}, {case}", rung.name);
                std::fs::create_dir_all(rung.config_file.parent().unwrap()).unwrap();
                std::fs::write(&rung.config_file, body).unwrap();
                let r = rung
                    .resolve()
                    .unwrap_or_else(|e| panic!("{what}: config check and setup must run: {e}"));
                let fault = r
                    .layout_fault
                    .clone()
                    .unwrap_or_else(|| panic!("{what}: no fault"));
                assert!(is_expected(&fault), "{what}: {fault:?}");
                match r.require_layout() {
                    Err(TapectlError::Layout(refused)) => assert_eq!(refused, fault, "{what}"),
                    other => panic!("{what}: expected the typed refusal, got {other:?}"),
                }
                // What the two commands that run are given: the rung, the
                // file to check, and no layout read from it.
                assert_eq!(r.source, rung.source, "{what}");
                assert_eq!(r.paths.config_file, rung.config_file, "{what}");
                assert_eq!(r.layout, None, "{what}");
                assert!(
                    fault
                        .to_string()
                        .contains(&rung.config_file.display().to_string()),
                    "{what}: {fault}"
                );

                // Positive control: the same rung with the file mended.
                std::fs::write(&rung.config_file, "[paths]\n").unwrap();
                let r = rung.resolve().unwrap();
                assert_eq!(r.layout_fault, None, "{what}, mended");
                r.require_layout().unwrap();
                seen += 1;
            }
        }
        assert_eq!(seen, 4 * 7);
    }

    /// A config this account may not read. The system config's is a fault
    /// naming it: a fresh `~/.tapectl` for an account the host's archive is
    /// closed to would be a second archive. Under every other rung it is the
    /// single folder, as before 2.6.0: an `[ops] group` member's view of a
    /// service home whose `config.toml` is closed to the group, who reads
    /// `<home>/logs` there today.
    #[test]
    fn a_config_that_cannot_be_read_is_a_fault_only_for_the_system_config() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            eprintln!("skipped: root reads a file of any mode");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut seen = (0, 0);
        for rung in rungs(tmp.path()) {
            std::fs::create_dir_all(rung.config_file.parent().unwrap()).unwrap();
            std::fs::write(&rung.config_file, "[paths]\nstate = \"/elsewhere\"\n").unwrap();
            std::fs::set_permissions(&rung.config_file, std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let r = rung.resolve().unwrap();
            assert_eq!(r.paths.config_file, rung.config_file, "{}", rung.name);
            assert_eq!(r.paths.home, rung.home, "{}", rung.name);
            if matches!(rung.source, HomeSource::SystemConfig(_)) {
                assert!(
                    matches!(
                        &r.layout_fault,
                        Some(LayoutRefusal::ConfigUnreadable { config_file, .. })
                            if config_file == &rung.config_file
                    ),
                    "{}: {:?}",
                    rung.name,
                    r.layout_fault
                );
                assert!(r.require_layout().is_err());
                seen.0 += 1;
            } else {
                assert_eq!(r.layout_fault, None, "{}", rung.name);
                assert_eq!(r.paths.logs_dir, rung.home.join("logs"), "{}", rung.name);
                seen.1 += 1;
            }
        }
        assert_eq!(seen, (1, 6));
    }

    /// A system config that is a link to nothing is there, and cannot say
    /// where the archive is: a fault, never the single folder beside the
    /// link. Positive control: the same link once its target is there.
    #[test]
    fn a_system_config_that_links_to_nothing_is_a_fault() {
        let fx = System::new();
        let op = fx.op();
        let target = fx.path("not-mounted.toml");
        std::os::unix::fs::symlink(&target, fx.config()).unwrap();
        let sys = SystemConfigFile {
            path: fx.config(),
            euid: fx.operator(),
        };
        let resolve = || resolve_from_host(None, None, None, Some(&op), None, Some(&sys)).unwrap();
        let r = resolve();
        assert_eq!(r.source, HomeSource::SystemConfig(fx.config()));
        assert!(
            matches!(
                &r.layout_fault,
                Some(LayoutRefusal::ConfigUnreadable { config_file, .. })
                    if config_file == &fx.config()
            ),
            "{:?}",
            r.layout_fault
        );
        assert!(r.require_layout().is_err());

        std::fs::write(&target, fx.split()).unwrap();
        let r = resolve();
        assert_eq!(r.layout_fault, None);
        assert_eq!(r.paths.home, fx.state());
    }

    /// Plan 3.3: a `[paths] state` folder that is missing is "is its
    /// filesystem mounted?", on every rung, and is never created. The paths
    /// are the layout as written, which is what `setup` needs to make it.
    ///
    /// `--home` with `--config` names the state folder too here: another
    /// folder would be a second archive, refused before this is asked
    /// (`home_and_a_config_that_agrees_are_one_archive`).
    #[test]
    fn a_state_folder_that_is_not_there_is_a_fault_and_is_never_created() {
        let agreeing = |dir: &Path, state: &Path| {
            let mut rungs = rungs(dir);
            for rung in &mut rungs {
                if rung.home_flag.is_some() && rung.config_flag.is_some() {
                    rung.home_flag = Some(state.to_str().unwrap().to_string());
                }
            }
            rungs
        };
        let mut seen = 0;
        for not_a_folder in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let state = dir.join("not-mounted/state");
            if not_a_folder {
                std::fs::create_dir_all(state.parent().unwrap()).unwrap();
                std::fs::write(&state, "a file").unwrap();
            }
            let logs = dir.join("log");
            for rung in agreeing(dir, &state) {
                let what = format!("{}, not a folder: {not_a_folder}", rung.name);
                std::fs::create_dir_all(rung.config_file.parent().unwrap()).unwrap();
                std::fs::write(&rung.config_file, paths_table(Some(&state), Some(&logs))).unwrap();
                let r = rung.resolve().unwrap_or_else(|e| panic!("{what}: {e}"));
                let want = if not_a_folder {
                    LayoutRefusal::StateNotAFolder {
                        config_file: rung.config_file.clone(),
                        state: state.clone(),
                    }
                } else {
                    LayoutRefusal::StateMissing {
                        config_file: rung.config_file.clone(),
                        state: state.clone(),
                    }
                };
                assert_eq!(r.layout_fault, Some(want.clone()), "{what}");
                match r.require_layout() {
                    Err(TapectlError::Layout(refused)) => assert_eq!(refused, want, "{what}"),
                    other => panic!("{what}: expected the typed refusal, got {other:?}"),
                }
                assert_eq!(r.paths.home, state, "{what}: the layout as written");
                assert_eq!(r.paths.logs_dir, logs, "{what}");
                assert_eq!(r.source, rung.source, "{what}");
                if !not_a_folder {
                    assert!(
                        want.to_string().contains("is its filesystem mounted?"),
                        "{want}"
                    );
                    assert!(!state.exists(), "{what}: the state folder was created");
                    assert!(!state.parent().unwrap().exists(), "{what}");
                }
                seen += 1;
            }
            if !not_a_folder {
                // Positive control: the same configs once the folder is
                // there. A logs folder that is missing is no fault: it is
                // the program's to make.
                std::fs::create_dir_all(&state).unwrap();
                for rung in agreeing(dir, &state) {
                    let r = rung.resolve().unwrap();
                    assert_eq!(r.layout_fault, None, "{}, mounted", rung.name);
                    assert_eq!(r.paths.home, state, "{}, mounted", rung.name);
                }
                assert!(!logs.exists());
            }
        }
        assert_eq!(seen, 2 * 7);
    }

    /// Plan 3.3: an account that has a `~/.tapectl` and also owns the state
    /// folder the system config places has two archives, and is refused by
    /// name; which one a plain command reached would otherwise turn on a
    /// stray folder's existence.
    #[test]
    fn two_archives_for_the_account_that_owns_the_state_folder_are_refused() {
        let fx = System::new();
        let service = fx.service();
        let dev = fx.dev();
        let resolve = |sys: &SystemConfigFile| {
            resolve_from_host(None, None, None, Some(&dev), None, Some(sys))
        };

        let sys = fx.system(&fx.split(), service);
        let want = LayoutRefusal::TwoArchives {
            own_home: fx.own_home(),
            system_config: fx.config(),
            state: fx.state(),
        };
        match resolve(&sys) {
            Err(TapectlError::Layout(refused)) => assert_eq!(refused, want),
            other => panic!("expected the typed refusal, got {other:?}"),
        }
        let said = want.to_string();
        for named in [fx.own_home(), fx.config(), fx.state()] {
            assert!(said.contains(&named.display().to_string()), "{said}");
        }
        // No `[paths] state`: the archive is beside the system config, and
        // the account that owns that folder is refused the same way.
        let beside = fx.system("", fx.owner_of(&fx.path("etc")));
        assert!(matches!(
            resolve(&beside),
            Err(TapectlError::Layout(LayoutRefusal::TwoArchives { state, .. }))
                if state == fx.path("etc")
        ));

        // Every exception resolves to the account's own home, as before.
        let own = |sys: &SystemConfigFile, what: &str| {
            let r = resolve(sys).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(r.source, HomeSource::OwnHome, "{what}");
            assert_eq!(r.paths.home, fx.own_home(), "{what}");
            assert_eq!(r.layout_fault, None, "{what}");
        };
        own(
            &fx.system(&fx.split(), fx.operator()),
            "an account that does not own the state folder",
        );
        // The two are the same folder: one archive, however it is spelled.
        let own_owner = fx.owner_of(&fx.own_home());
        own(
            &fx.system(&paths_table(Some(&fx.own_home()), None), own_owner),
            "the state folder is this account's ~/.tapectl",
        );
        let link = fx.path("link-to-own");
        std::os::unix::fs::symlink(fx.own_home(), &link).unwrap();
        own(
            &fx.system(&paths_table(Some(&link), None), own_owner),
            "the state folder is a link to this account's ~/.tapectl",
        );
        // What outranks the system config is not broken by it, for an
        // account it does not belong to (whose it does is refused:
        // `a_system_config_at_fault_does_not_send_its_owner_to_a_stray_home`).
        own(
            &fx.system("[paths\n", fx.operator()),
            "a system config that does not parse",
        );
        own(
            &fx.system(
                &paths_table(Some(&fx.path("not-mounted")), None),
                fx.operator(),
            ),
            "a state folder that is not there to be owned",
        );
        own(
            &SystemConfigFile {
                path: fx.path("etc/no-such-config.toml"),
                euid: service,
            },
            "no system config",
        );
        // And a home that is named is not this rule's business.
        let sys = fx.system(&fx.split(), service);
        let named = resolve_from_host(Some("/mnt/flag"), None, None, Some(&dev), None, Some(&sys))
            .expect("--home names one archive");
        assert_eq!(named.paths.home, PathBuf::from("/mnt/flag"));
    }

    /// Plan 3.3: each rule is a refusal that names the file, never a
    /// fall-through. A system config that cannot say where its archive is,
    /// or whose state folder is not there to be owned, still belongs to the
    /// account that owns the config or its folder (the service user), and
    /// that account's plain command is not sent to a stray `~/.tapectl`.
    /// Another account keeps its own home, as before.
    #[test]
    fn a_system_config_at_fault_does_not_send_its_owner_to_a_stray_home() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut cases = vec![
            ("not TOML", "[paths\n".to_string()),
            ("a typo", "[paths]\nstat = \"/s\"\n".to_string()),
            (
                "not mounted",
                paths_table(Some(Path::new("/nonexistent/state")), None),
            ),
            ("a link to nothing", String::new()),
        ];
        // An empty mount point is root's, and there: not the service user's.
        if std::fs::metadata("/usr").is_ok_and(|m| m.uid() == 0) {
            cases.push((
                "an empty mount point",
                paths_table(Some(Path::new("/usr")), None),
            ));
        }
        if !nix::unistd::geteuid().is_root() {
            cases.push(("closed", String::new()));
        }
        for (case, body) in cases {
            let fx = System::new();
            let dev = fx.dev();
            let owner = fx.owner_of(&fx.path("etc"));
            let as_uid = |euid| SystemConfigFile {
                path: fx.config(),
                euid,
            };
            if case == "a link to nothing" {
                std::os::unix::fs::symlink(fx.path("gone.toml"), fx.config()).unwrap();
            } else {
                std::fs::write(fx.config(), &body).unwrap();
            }
            if case == "closed" {
                std::fs::set_permissions(fx.config(), std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            let resolve =
                |euid| resolve_from_host(None, None, None, Some(&dev), None, Some(&as_uid(euid)));
            let refused = resolve(owner).and_then(|r| r.require_layout());
            match refused {
                Err(TapectlError::Layout(fault)) => assert!(
                    fault
                        .to_string()
                        .contains(&fx.config().display().to_string()),
                    "{case}: {fault}"
                ),
                other => panic!("{case}: expected a typed refusal, got {other:?}"),
            }
            let r = resolve(owner + 1).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(r.source, HomeSource::OwnHome, "{case}: another account");
            assert_eq!(r.paths.home, fx.own_home(), "{case}");
            assert_eq!(r.layout_fault, None, "{case}");
        }
    }

    /// ADR-0012 items 62 and 213, for the file that takes the pointer's
    /// place: as root the system config is not read, not even a broken one,
    /// and root is refused on a host that has one unless `--home` or
    /// `TAPECTL_HOME` names the home.
    #[test]
    fn root_is_refused_beside_a_system_config_unless_the_home_is_named() {
        let fx = System::new();
        let op = fx.op();
        let file = fx.config();

        for body in [fx.split(), "[paths\n".to_string()] {
            let root = fx.system(&body, 0);
            let r = resolve_from_host(None, None, None, Some(&op), None, Some(&root))
                .unwrap_or_else(|e| panic!("root must resolve past {body:?}: {e}"));
            assert_eq!(r.source, HomeSource::Default, "{body:?}");
            assert_eq!(r.paths.home, fx.path("op/.tapectl"), "{body:?}");
            assert_eq!(r.layout_fault, None, "{body:?}");
        }
        // The same file for another euid is what root skipped.
        let operator = fx.system(&fx.split(), fx.operator());
        let r = resolve_from_host(None, None, None, Some(&op), None, Some(&operator)).unwrap();
        assert_eq!(r.paths.home, fx.state(), "positive control");

        let refused =
            root_refusal_beside_system_config(0, &file, None, None).expect("root is refused");
        assert_eq!(
            refused,
            LayoutRefusal::RootBesideSystemConfig {
                system_config: file.clone(),
                state: Some(fx.state()),
            }
        );
        let said = refused.to_string();
        assert!(said.contains("refusing to run as root"), "{said}");
        assert!(said.contains("tapectl-op"), "{said}");
        assert!(said.contains(&file.display().to_string()), "{said}");
        assert!(said.contains(&fx.state().display().to_string()), "{said}");
        assert!(said.contains("--home"), "{said}");

        // The pointer's exceptions, and only those.
        let empty = os("");
        let env = os("/srv/h");
        assert!(root_refusal_beside_system_config(0, &file, None, Some(&empty)).is_some());
        assert_eq!(
            root_refusal_beside_system_config(0, &file, Some("/srv/h"), None),
            None
        );
        assert_eq!(
            root_refusal_beside_system_config(0, &file, None, Some(&env)),
            None
        );
        assert_eq!(
            root_refusal_beside_system_config(1000, &file, None, None),
            None
        );
        let absent = fx.path("etc/no-such-config.toml");
        assert_eq!(
            root_refusal_beside_system_config(0, &absent, None, None),
            None
        );
        // An archive beside its config is named as that folder, and a file
        // that cannot say names none: the refusal stands either way.
        fx.system("", 0);
        assert_eq!(
            root_refusal_beside_system_config(0, &file, None, None),
            Some(LayoutRefusal::RootBesideSystemConfig {
                system_config: file.clone(),
                state: Some(fx.path("etc")),
            })
        );
        fx.system("[paths\n", 0);
        assert_eq!(
            root_refusal_beside_system_config(0, &file, None, None),
            Some(LayoutRefusal::RootBesideSystemConfig {
                system_config: file.clone(),
                state: None,
            })
        );
    }

    /// Items 62 and 213: `--home` and `TAPECTL_HOME` pass root because they
    /// name the home acted on. Where the config's `[paths] state` places the
    /// archive somewhere else, they do not, and root is refused. Naming the
    /// state folder itself, a link to it included, is the deliberate form.
    #[test]
    fn root_is_refused_a_home_that_paths_place_elsewhere_than_named() {
        let fx = System::new();
        let op = fx.op();
        let sys = |euid| fx.system(&fx.split(), euid);
        let other = fx.path("x");
        let link = fx.path("link-to-state");
        std::os::unix::fs::symlink(fx.state(), &link).unwrap();
        let config = fx.config();
        let resolve = |by_env: bool, home: &Path, config: Option<&Path>, sys: Option<&_>| {
            let flag = home.to_str().filter(|_| !by_env);
            let env = by_env.then_some(home.as_os_str());
            resolve_from_host(
                flag,
                config.and_then(Path::to_str),
                env,
                Some(&op),
                None,
                sys,
            )
            .unwrap()
            .require_layout()
        };
        for by_env in [false, true] {
            for (home, file) in [(&fx.path("etc"), None)] {
                let what = format!("env {by_env}, {}", home.display());
                let said = resolve(by_env, home, file, Some(&sys(0)))
                    .expect_err(&what)
                    .to_string();
                for needed in [
                    "refusing to run as root",
                    "tapectl-op",
                    &fx.state().display().to_string(),
                    &home.display().to_string(),
                ] {
                    assert!(said.contains(needed), "{what}: {needed:?} in {said}");
                }
                // Another account is not root's business, nor is a host with
                // no system config.
                resolve(by_env, home, file, Some(&sys(fx.operator()))).expect(&what);
                resolve(by_env, home, file, None).expect(&what);
            }
            // With a config of another archive named beside it, two were named:
            // refused before it is asked who asks, root or not.
            for euid in [0, fx.operator()] {
                let flag = other.to_str().filter(|_| !by_env);
                let env = by_env.then_some(other.as_os_str());
                let refused = resolve_from_host(
                    flag,
                    config.to_str(),
                    env,
                    Some(&op),
                    None,
                    Some(&sys(euid)),
                )
                .unwrap_err();
                assert!(
                    matches!(
                        refused,
                        TapectlError::Layout(LayoutRefusal::HomeAndConfigDisagree {
                            by_env: named, ..
                        }) if named == by_env
                    ),
                    "{refused}"
                );
                assert_eq!(refused.to_string().contains("env -u TAPECTL_HOME"), by_env);
            }
            for home in [&fx.state(), &link] {
                resolve(by_env, home, Some(&config), Some(&sys(0))).expect("named on purpose");
            }
        }
    }

    /// The system config names itself as the source: in `status`'s first
    /// line, its `--json` word, and the "not initialized" error, which sends
    /// the operator to `tapectl-op` and offers no `init`, as beside a
    /// pointer.
    #[test]
    fn the_system_config_names_itself_as_the_source() {
        let fx = System::new();
        let op = fx.op();
        let sys = fx.system(&fx.split(), fx.operator());
        let r = resolve_from_host(None, None, None, Some(&op), None, Some(&sys)).unwrap();
        let file = fx.config().display().to_string();
        assert_eq!(r.source.key(), "system_config");
        assert_eq!(
            r.source.describe(),
            format!("named by the system config {file}")
        );
        assert_eq!(
            r.home_line(),
            format!(
                "home: {} (named by the system config {file})",
                fx.state().display()
            )
        );
        // An operator reaches it by the wrapper, and so is told, however the
        // command that prints named it: the wrapper itself gives `--config`.
        let named = resolve_from_host(None, Some(&file), None, Some(&op), None, Some(&sys));
        for by in [&r, &named.unwrap()] {
            assert_eq!(by.command_word(), "tapectl-op");
            assert_eq!(
                by.commands_for_this_home(
                    "tapectl audit\n  tapectl setup --system \n  tapectl rehearse --device D\n"
                ),
                "tapectl-op audit\n  tapectl setup --system \n  tapectl rehearse --device D\n"
            );
        }

        let m = not_initialized_message(&r);
        assert!(
            m.contains(&format!("the system config {file} named it")),
            "{m}"
        );
        assert!(m.contains(&fx.state().display().to_string()), "{m}");
        // The way back is spelled through the wrapper, as for a pointer's
        // home, and nothing offers a new archive.
        assert!(m.contains("`tapectl-op db import BACKUP`"), "{m}");
        assert!(!m.contains("To start a new archive there"), "{m}");

        // A system config that is no file leaves nothing of an archive to
        // see. Even then a host that has one is not offered `init`.
        let odd = SystemConfigFile {
            path: fx.path("etc"),
            euid: fx.operator(),
        };
        let r = resolve_from_host(None, None, None, Some(&op), None, Some(&odd)).unwrap();
        assert!(matches!(
            r.layout_fault,
            Some(LayoutRefusal::ConfigUnreadable { .. })
        ));
        let m = not_initialized_message(&r);
        assert!(m.contains("This host has a system config"), "{m}");
        assert!(m.contains("`tapectl-op <command>`"), "{m}");
        assert!(!m.contains("To start a new archive there"), "{m}");
        assert!(
            !m.contains("tapectl init") && !m.contains("tapectl setup"),
            "{m}"
        );
    }

    /// T1.3, a split layout with no catalog. An empty state folder may be a
    /// new archive's or an unmounted one's, and the message says both; the
    /// config alone is no sign of a lost archive, since it is what named the
    /// folder. Keys there are, and the refusal of `init` and the way back
    /// name them by their whole path. Each command it prints carries the
    /// config. The single folder's words are held by the tests above.
    #[test]
    fn a_split_layout_with_no_catalog_says_what_its_state_folder_holds() {
        let fx = System::new();
        let op = fx.op();
        std::fs::write(fx.config(), fx.split()).unwrap();
        let config = fx.config().display().to_string();
        let at = |system: Option<&SystemConfigFile>| {
            resolve_from_host(None, Some(&config), None, Some(&op), None, system).unwrap()
        };
        let r = at(None);
        let word = r.command_word();
        assert!(word.contains("--config"), "{word}");
        let placed = format!("`[paths]` in {config} placed it");

        let m = not_initialized_message(&r);
        assert!(m.contains(&placed), "{m}");
        assert!(m.contains("filesystem is mounted"), "{m}");
        assert!(m.contains(&format!("`{word} init`")), "{m}");
        assert!(
            m.contains(&format!(
                "`{word} init --operator NAME --escrow-public-key KEY`"
            )),
            "{m}"
        );
        assert!(!m.contains("catalog is missing"), "{m}");
        assert!(!m.contains("the directory of --config"), "{m}");
        refuse_a_lost_catalog(&r).unwrap();

        // The host's own archive, reached by the `--config` the wrapper
        // passes: no `init` offered, as by the rung.
        let sys = fx.system(&fx.split(), fx.operator());
        let m = not_initialized_message(&at(Some(&sys)));
        assert!(m.contains("This host has a system config"), "{m}");
        assert!(!m.contains(" init`"), "{m}");

        let keys = fx.state().join("keys");
        std::fs::create_dir(&keys).unwrap();
        std::fs::write(keys.join("op-primary.age.key"), "x").unwrap();
        let m = not_initialized_message(&at(Some(&sys)));
        assert!(m.contains("`tapectl-op db import BACKUP`"), "{m}");
        let Err(TapectlError::Other(m)) = refuse_a_lost_catalog(&r) else {
            panic!("keys and no catalog must be refused");
        };
        for needed in [
            "refused, nothing was made",
            &format!("the state folder holds keys ({}/),", keys.display()),
            &format!("move {}/ out of the state folder", keys.display()),
            &format!("`{word} db import BACKUP`"),
            &placed,
        ] {
            assert!(m.contains(needed), "{needed:?} in {m}");
        }
        assert!(!m.contains("config.toml,"), "{m}");
    }

    /// A config that is not TOML and shows no sign of a `[paths]` is a
    /// single folder's, whatever is beside it: commands go on to say of the
    /// file what they always did. One that shows the table is refused with an
    /// archive beside it too, since that may be the one left behind when the
    /// state was moved. The system config is refused in every case.
    #[test]
    fn a_config_that_is_not_toml_beside_an_archive_is_a_single_folder() {
        for left in ["", "tapectl.db", "keys/op-primary.age.key"] {
            let fx = System::new();
            let op = fx.op();
            let etc = fx.path("etc");
            let named =
                || resolve_from_host(etc.to_str(), None, None, Some(&op), None, None).unwrap();
            std::fs::create_dir(etc.join("keys")).unwrap();
            if !left.is_empty() {
                std::fs::write(etc.join(left), "x").unwrap();
            }
            for split in [
                "[paths\n",
                "[paths]\nx = [\n",
                " [ \"paths\" ]\nx = [\n",
                "x = [\n[[paths]]\n",
                "paths.state = /q\n",
                "'paths' = {\n",
                "x = [\r[paths]\r",
                "[\0p\0a\0t\0h\0s\0]\0",
            ] {
                std::fs::write(fx.config(), split).unwrap();
                assert!(named().require_layout().is_err(), "{left}: {split:?}");
            }
            let sys = fx.system(
                "# [paths]\n[pathsets]\npaths_x = \"a paths\"\nx = [\n",
                fx.operator(),
            );
            assert!(named().layout_fault.is_some(), "{left}: still told");
            named().require_layout().unwrap();
            let by_rung = resolve_from_host(None, None, None, Some(&op), None, Some(&sys)).unwrap();
            assert!(by_rung.require_layout().is_err(), "{left}");
            // As the wrapper names it: --config on the same file.
            let file = fx.config().display().to_string();
            let by_flag =
                resolve_from_host(None, Some(&file), None, Some(&op), None, Some(&sys)).unwrap();
            assert_eq!(by_flag.source, HomeSource::ConfigFlag);
            assert!(by_flag.require_layout().is_err(), "{left}");
        }
    }

    /// A printed next command must reach the same archive. With the home
    /// placed by `[paths] state`, `--home <state>` alone would find the
    /// catalog and none of this config; the word names both, and resolving
    /// it gives the same paths.
    #[test]
    fn a_home_placed_by_paths_is_reached_again_through_its_config() {
        let fx = System::new();
        let op = fx.op();
        std::fs::write(fx.config(), fx.split()).unwrap();
        let config = fx.config();
        let etc = fx.path("etc");
        let quoted = |p: &Path| crate::unit::shell_word(&p.display().to_string());
        let word = format!(
            "tapectl --home {} --config {}",
            quoted(&fx.state()),
            quoted(&config)
        );
        for (home_flag, config_flag, what) in [
            (None, Some(config.to_str().unwrap()), "--config alone"),
            (Some(etc.to_str().unwrap()), None, "--home"),
        ] {
            let r = resolve_from(home_flag, config_flag, None, Some(&op), None).unwrap();
            assert_eq!(r.paths.home, fx.state(), "{what}");
            assert_eq!(r.command_word(), word, "{what}");
            // And the line `status` begins with names the file that placed
            // the home, not a rule that no longer describes it.
            assert_eq!(
                r.home_line(),
                format!(
                    "home: {} (placed by [paths] in {})",
                    fx.state().display(),
                    config.display()
                ),
                "{what}"
            );
            // The file names its own archive: no notice, on any command of
            // a host whose wrapper passes --config.
            assert_eq!(r.ambiguous_config_home, None, "{what}");

            let again = resolve_from(
                Some(fx.state().to_str().unwrap()),
                Some(config.to_str().unwrap()),
                None,
                Some(&op),
                None,
            )
            .unwrap();
            assert_eq!(
                format!("{:?}", again.paths),
                format!("{:?}", r.paths),
                "{what}"
            );
            assert_eq!(again.command_word(), word, "{what}");
        }

        // Without `state` the home is still the config's folder, and the
        // word is what it was. The table alone is what silences the notice.
        std::fs::write(&config, paths_table(None, Some(&fx.logs()))).unwrap();
        let r = resolve_from(None, config.to_str(), None, Some(&op), None).unwrap();
        assert_eq!(r.command_word(), format!("tapectl --home {}", quoted(&etc)));
        assert_eq!(r.ambiguous_config_home, None);
        assert_eq!(r.paths.logs_dir, fx.logs());
        assert_eq!(
            r.home_line(),
            format!("home: {} (the directory of --config)", etc.display())
        );
    }

    /// Everything above the system config wins even when the system config
    /// is broken: it must not turn a working invocation into a fault.
    #[test]
    fn a_broken_system_config_cannot_break_what_outranks_it() {
        let fx = System::new();
        let broken = fx.system("[paths\n", fx.operator());
        let env = os("/mnt/from-env");
        let (op, dev) = (fx.op(), fx.dev());
        let ok = |home_flag, config_flag, env_home, home_env: &OsString| {
            let r = resolve_from_host(
                home_flag,
                config_flag,
                env_home,
                Some(home_env),
                None,
                Some(&broken),
            )
            .expect("outranks the system config, so it is never read");
            assert_eq!(r.layout_fault, None);
            r.paths.home
        };
        assert_eq!(
            ok(Some("/mnt/flag"), None, None, &op),
            PathBuf::from("/mnt/flag")
        );
        assert_eq!(
            ok(None, None, Some(env.as_os_str()), &op),
            PathBuf::from("/mnt/from-env")
        );
        assert_eq!(
            ok(None, Some("/mnt/cfg/config.toml"), None, &op),
            PathBuf::from("/mnt/cfg")
        );
        assert_eq!(ok(None, None, None, &dev), fx.own_home());
        // Positive control: for the account it does decide for, it is the
        // fault it is.
        let r = resolve_from_host(None, None, None, Some(&op), None, Some(&broken)).unwrap();
        assert!(matches!(
            r.layout_fault,
            Some(LayoutRefusal::ConfigNotToml { .. })
        ));
    }

    /// `TAPECTL_SYSTEM_CONFIG` is the test seam, read as the pointer's is:
    /// unset means the standard location.
    #[test]
    fn the_system_config_location_defaults_and_is_overridable() {
        assert_eq!(DEFAULT_SYSTEM_CONFIG, "/etc/tapectl/config.toml");
        assert_eq!(
            system_config_path_from_env(None),
            PathBuf::from("/etc/tapectl/config.toml")
        );
        assert_eq!(
            system_config_path_from_env(Some(OsStr::new(""))),
            PathBuf::from("/etc/tapectl/config.toml"),
            "an empty variable is an unexpanded one: the default"
        );
        assert_eq!(
            system_config_path_from_env(Some(OsStr::new("/tmp/x/config.toml"))),
            PathBuf::from("/tmp/x/config.toml")
        );
    }
}
