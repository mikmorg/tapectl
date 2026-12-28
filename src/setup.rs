//! `tapectl setup`: the guided first run for someone with one tape drive and
//! a Linux box (ADR-0012 items 227, 229, 231).
//!
//! It runs as the person's own account, never needs root and never runs
//! `sudo`: whatever needs root is printed as one block at the end. Each step
//! composes the command that does that job (`init`'s home and keys, `config
//! set`, `drive add`, `location add`, `tenant add`, `collection add`,
//! `collection sync`, `config check`), says what it is about to do and what
//! it did, and is skipped when its work is already done, so a second run
//! finishes a first one that stopped and a run on a finished home changes
//! nothing. `scripts/first-run.sh` stays the path of a host with a service
//! user (item 228).
//!
//! The steps, in order: the home; the staging directory; the drive (its
//! identity only, from the kernel's records: the tape is never opened); the
//! operator's keys and the escrow identity; two locations; the first
//! collection; the backup and audit user timers (files only); `config
//! check`; the lines that need root; the commands for the first copies.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::cli::collection::CollectionCommands;
use crate::cli::location::LocationCommands;
use crate::cli::setup::SetupArgs;
use crate::cli::ConfigCommands;
use crate::config::{Config, TapectlPaths};
use crate::error::{Result, TapectlError};
use crate::startup::{HomeSource, Startup};

pub mod system;

/// The unit files setup writes, in the user unit directory.
pub const UNIT_FILES: [&str; 4] = [
    "tapectl-backup.service",
    "tapectl-backup.timer",
    "tapectl-audit.service",
    "tapectl-audit.timer",
];

/// The tools tapectl and the tapes' RESTORE.sh run, each with its
/// Debian/Ubuntu package. `tar` is not here: the writer's floor ([`tar_floor`])
/// checks it, before anything is made. Nor is `age`: no package of the
/// distributions setup names is new enough ([`age_line`]).
const TOOLS: &[(&str, &str)] = &[("sg_logs", "sg3-utils"), ("mt", "mt-st")];

/// The age programs setup checks, both at [`AGE_FLOOR`] or later: RESTORE.sh
/// runs `age`, and the Heir Kit's cover sheet checks the escrow secret with
/// `age-keygen -y` (as `scripts/first-run.sh` step 2 checks them).
const AGE_PROGRAMS: [&str; 2] = ["age", "age-keygen"];

/// The oldest age that reads a post-quantum (`mlkem768x25519`) key, which
/// every key tapectl 2.2.0 makes is (ADR-0012 item 336): 1.3.
const AGE_FLOOR: (u64, u64) = (1, 3);

/// Where the Quick start page is read.
pub const QUICK_START_URL: &str =
    "https://github.com/mikmorg/tapectl/blob/master/docs/quick-start.md";

/// How setup takes its answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Ask each question on stdin, Enter taking the default.
    Ask,
    /// `--yes`: every default, refused where a question has none.
    Yes,
    /// `--dry-run`: say what each step would do, ask nothing, change nothing.
    DryRun,
}

impl Mode {
    /// The mode the global `--dry-run` and `--yes` choose.
    pub fn choose(dry_run: bool, assume_yes: bool) -> Mode {
        match (dry_run, assume_yes) {
            (true, _) => Mode::DryRun,
            (false, true) => Mode::Yes,
            (false, false) => Mode::Ask,
        }
    }
}

/// What setup reads of the machine and the account, gathered once, so a test
/// can give its own.
#[derive(Debug, Clone)]
pub struct Facts {
    /// The account's login name.
    pub user: String,
    /// The effective uid.
    pub euid: u32,
    /// The account's home directory (`$HOME`).
    pub user_home: PathBuf,
    /// The names of the groups the account is in. `TAPECTL_TEST_SETUP_GROUPS`
    /// (comma-separated) replaces them, for tests.
    pub groups: Vec<String>,
    /// `$PATH`, where the tools are looked for.
    pub path_var: std::ffi::OsString,
    /// Where the user units are written: `TAPECTL_SETUP_UNIT_DIR`, else
    /// `${XDG_CONFIG_HOME:-~/.config}/systemd/user`.
    pub unit_dir: PathBuf,
    /// Where the drives are listed: `/dev/tape/by-id`
    /// (`TAPECTL_TEST_SETUP_BY_ID_DIR` replaces it, for tests).
    pub by_id_dir: PathBuf,
    /// The tapectl binary the timers run.
    pub tapectl_exe: PathBuf,
    /// Whether stdin is a terminal.
    pub stdin_is_terminal: bool,
    /// Whether systemd keeps the account's user manager running while it is
    /// logged out (`loginctl enable-linger`).
    pub linger: bool,
}

impl Facts {
    /// This process's facts.
    pub fn from_env() -> Facts {
        use std::io::IsTerminal;
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        let euid = nix::unistd::geteuid();
        let user = std::env::var("USER")
            .ok()
            .filter(|u| !u.is_empty())
            .or_else(|| {
                nix::unistd::User::from_uid(euid)
                    .ok()
                    .flatten()
                    .map(|u| u.name)
            })
            .unwrap_or_else(|| euid.as_raw().to_string());
        let user_home = var("HOME").map(PathBuf::from).unwrap_or_default();
        let groups = match crate::test_hook::read("TAPECTL_TEST_SETUP_GROUPS")
            .map(|v| v.to_string_lossy().into_owned())
        {
            Some(list) => list
                .split(',')
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .map(str::to_string)
                .collect(),
            None => account_groups(),
        };
        let unit_dir = var("TAPECTL_SETUP_UNIT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                var("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| user_home.join(".config"))
                    .join("systemd/user")
            });
        let by_id_dir = crate::test_hook::read("TAPECTL_TEST_SETUP_BY_ID_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/dev/tape/by-id"));
        let tapectl_exe = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
            .unwrap_or_else(|| PathBuf::from("tapectl"));
        Facts {
            linger: Path::new("/var/lib/systemd/linger").join(&user).exists(),
            user,
            euid: euid.as_raw(),
            user_home,
            groups,
            path_var: std::env::var_os("PATH").unwrap_or_default(),
            unit_dir,
            by_id_dir,
            tapectl_exe,
            stdin_is_terminal: std::io::stdin().is_terminal(),
        }
    }
}

/// The names of the groups this process is in: its supplementary groups and
/// its effective group.
fn account_groups() -> Vec<String> {
    let mut gids = nix::unistd::getgroups().unwrap_or_default();
    gids.push(nix::unistd::getegid());
    let mut names: Vec<String> = gids
        .into_iter()
        .filter_map(|g| nix::unistd::Group::from_gid(g).ok().flatten())
        .map(|g| g.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The `config.toml` already in a home that has no catalog yet, loaded,
/// or `None` when there is none (issue #538). `init` and `setup` keep it
/// rather than write the defaults over it: it is what an operator restores
/// first in a recovery, with its drives, collections, archive sets and
/// defaults, or what an earlier `init` stopped after writing. A file that
/// does not load is refused by name, before anything is made, since keeping
/// it would leave a home no command can use and replacing it would lose it.
/// Loaded as `Config::load` does but for the backend-collision check, which
/// guards only the write path's choice of drive (#261).
pub fn existing_config(paths: &TapectlPaths) -> Result<Option<Config>> {
    if paths.config_file.symlink_metadata().is_err() {
        return Ok(None);
    }
    Config::load_tolerating_backend_ambiguity(&paths.config_file)
        .map(|config| Some(config.settle_on(paths)))
        .map_err(|e| {
            let file = paths.config_file.display();
            // Review 15 #22 (G5-3): a new default config.toml is written only
            // where there is no catalog yet (`make_home`). On a home that has
            // one, moving the file aside leaves setup's step 2 with no file
            // at all; and a file this account cannot read is not one to move.
            let fix = if matches!(e, TapectlError::Io(_)) {
                "fix it so this account can read it and it loads".to_string()
            } else if paths.is_initialized() {
                "fix it so it loads (`tapectl config check` names each problem)".to_string()
            } else {
                format!("fix it so it loads, or move it aside (`mv {file} {file}.bad`) for a new default one")
            };
            TapectlError::Other(format!(
                "{file} is there already and does not load: {e}. It is kept, never replaced \
                 (it may be the only copy of this host's drives, collections and archive \
                 sets): {fix}, and run this again"
            ))
        })
}

/// What [`make_home`] made.
pub struct MadeHome {
    /// The home's configuration: the one it found, or the one it wrote.
    pub config: Config,
    /// The catalog, with its schema.
    pub conn: Connection,
    /// `true` when `config.toml` was there already and was kept as it was
    /// ([`existing_config`], issue #538); `false` when it was written.
    pub config_kept: bool,
}

/// `tapectl init`'s skeleton, shared by `init` and `setup`: the home's
/// directories, `config.toml` (the defaults, the staging directory at
/// `<home>/staging`, then the commented drive and quiet-host examples) and
/// the catalog with its schema. `create_staging` makes the staging
/// directory too (`init`); setup asks about it in a step of its own first.
///
/// In a split layout (a config with `[paths]`, 2.6.0) the catalog and the
/// keys folder go in the state folder, which must be there already: a
/// missing one is `LayoutRefusal::StateMissing`, never made here.
///
/// A `config.toml` already in the home is kept as it is, never written over
/// (issue #538): its staging directory is its own, and is not made here.
pub fn make_home(paths: &TapectlPaths, create_staging: bool) -> Result<MadeHome> {
    let other = |what: &str, e: std::io::Error| TapectlError::Other(format!("{what}: {e}"));
    let existing = existing_config(paths)?;
    // A split layout's logs folder may be the ops group's already (the
    // package makes it so); its group is kept. A single folder gets it on
    // the next command, as before 2.6.0.
    let ops_group = existing
        .as_ref()
        .and_then(|c| c.ops.as_ref())
        .map(|ops| ops.group.as_str())
        .filter(|_| paths.is_split());
    paths.ensure_dirs_shared(ops_group)?;

    if let Some(config) = existing {
        let conn = crate::db::open(&paths.db_file)?;
        return Ok(MadeHome {
            config,
            conn,
            config_kept: true,
        });
    }

    // Issue #140: the staging default is `<tapectl home>/staging`, and the
    // home a fresh init is actually using may be `--home`/`TAPECTL_HOME`
    // rather than the default one the serde default can see. Record the real
    // one, and create it with the same 0700 discipline as the rest of the
    // home — a default path that does not exist is what made `config
    // check`'s staging warning fire on every stock machine.
    let mut cfg = Config::default();
    let staging_dir = paths.default_staging_dir();
    if create_staging {
        std::fs::create_dir_all(&staging_dir)
            .map_err(|e| other("failed to create the staging directory", e))?;
        crate::config::secure_path(&staging_dir, 0o700);
    }
    cfg.staging.directory = staging_dir.to_string_lossy().into_owned();
    cfg.save(&paths.config_file)?;
    // The commented [[backends.lto]] example goes on after serialization: an
    // empty Vec serializes to nothing, and toml round-trips drop comments, so
    // the section cannot be carried in the struct — leaving a fresh config
    // with no hint that a tape drive must be declared at all (#124). Then the
    // quiet-host keys (ADR-0012, 2026-09-24 amendment, item 7), commented out
    // so the defaults stay the defaults.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&paths.config_file)
            .map_err(|e| other("failed to reopen config to append the drive example", e))?;
        f.write_all(crate::config::LTO_BACKEND_EXAMPLE.as_bytes())
            .map_err(|e| other("failed to append the drive example", e))?;
        f.write_all(crate::config::HOST_CHECK_EXAMPLE.as_bytes())
            .map_err(|e| other("failed to append the host-check example", e))?;
    }
    let conn = crate::db::open(&paths.db_file)?;
    Ok(MadeHome {
        config: cfg,
        conn,
        config_kept: false,
    })
}

/// Run every step for `startup`'s home, reading answers from `input`.
///
/// What a stop says to run next (`tapectl setup` again, `tapectl collection
/// sync`) is spelled for this home, as step 10's commands are
/// ([`Startup::quoted_commands_for_this_home`], review 16 CSD-4): a home named by
/// `--home` is not the one a bare `tapectl setup` finishes.
pub fn run(
    startup: &Startup,
    args: &SetupArgs,
    json_output: bool,
    mode: Mode,
    facts: &Facts,
    input: &mut dyn BufRead,
) -> Result<()> {
    let respelled = |e| match e {
        TapectlError::Other(msg) => {
            TapectlError::Other(startup.quoted_commands_for_this_home(&msg))
        }
        TapectlError::Interrupted(msg) => {
            TapectlError::Interrupted(startup.quoted_commands_for_this_home(&msg))
        }
        other => other,
    };
    refuse_who_and_where(startup, json_output, facts).map_err(respelled)?;
    // 2.6.0: `[paths] state` names a folder that is not there. Its dry run
    // is refused too. A config that does not load is step 1's to refuse.
    startup.paths.require_state_folder()?;
    // Its commands already name this home.
    crate::startup::refuse_a_lost_catalog(startup)?;
    run_steps(startup, args, mode, facts, input).map_err(respelled)
}

/// What no answer changes: the form asked for, the account and whose home.
fn refuse_who_and_where(startup: &Startup, json_output: bool, facts: &Facts) -> Result<()> {
    if json_output {
        return Err(TapectlError::Other(
            "`tapectl setup` asks questions and talks to a person; it has no --json form. \
             Drop --json (each command it runs has its own)."
                .to_string(),
        ));
    }
    if facts.euid == 0 {
        return Err(TapectlError::Other(
            "`tapectl setup` runs as the account that will use the drive, never as root: \
             run it again as that account, without sudo. What needs root it prints for you \
             to run."
                .to_string(),
        ));
    }
    // Review 15 #22 (G5-6): a home the system pointer chose is the service
    // user's, which scripts/first-run.sh sets up and upgrades (ADR-0012
    // items 228, 229); setup is for an account's own home.
    if let HomeSource::Pointer(pointer) = &startup.source {
        return Err(TapectlError::Other(format!(
            "`tapectl setup` refuses this home, {}: it was named by the home pointer {}, so it \
             is this host's service home, set up and upgraded by scripts/first-run.sh and \
             used through `tapectl-op <command>`. For a home of your own, name it: `tapectl \
             --home DIR setup`",
            startup.paths.home.display(),
            pointer.display()
        )));
    }
    // 2.6.0 G18: the same for the archive of this host's system config,
    // whose setup is `setup --system`: chosen by the rung, or named with
    // `--config` as `tapectl-op setup` names it, there or not.
    if startup.is_system_config() {
        return Err(TapectlError::Layout(
            crate::config::LayoutRefusal::SetupOfSystemArchive {
                system_config: startup.paths.config_file.clone(),
                state: startup.paths.home.clone(),
            },
        ));
    }
    Ok(())
}

fn run_steps(
    startup: &Startup,
    args: &SetupArgs,
    mode: Mode,
    facts: &Facts,
    input: &mut dyn BufRead,
) -> Result<()> {
    if mode == Mode::Ask && !facts.stdin_is_terminal {
        return Err(TapectlError::Other(
            "`tapectl setup` asks questions, and stdin is not a terminal: run it in a \
             terminal, or pass --yes to take every default (with the flags for the answers \
             that have none, e.g. --collection-root DIR), or --dry-run to see what it would \
             do."
            .to_string(),
        ));
    }
    // The writer's floor comes before anything is made (ADR-0012 items 229,
    // 274): a host whose tar is below it learns that now, not after a home,
    // a key and a config exist.
    tar_floor(&startup.paths)?;
    // PQ-3 (ADR-0012 item 339): the escrow key to adopt is parsed before
    // step 1, in the dry run too, as `init` parses it (#139): an X25519 or
    // malformed key is refused before a home, a drive or a key exists.
    let escrow_key = args
        .escrow_public_key
        .as_deref()
        .map(|v| {
            crate::crypto::keys::read_or_parse_public_key(v).map_err(|e| {
                TapectlError::Other(format!(
                    "invalid --escrow-public-key: {e}. Nothing was made; run setup again \
                     with the escrow's post-quantum public key (age1pq1…, or the file \
                     `age-keygen -y escrow.key` writes)"
                ))
            })
        })
        .transpose()?;
    let mut setup = Setup {
        escrow_key,
        startup,
        paths: &startup.paths,
        args,
        mode,
        facts,
        ask: Ask { mode, input },
        stderr_is_terminal: std::io::IsTerminal::is_terminal(&std::io::stderr()),
        conn: None,
        changed: false,
        check_failed: false,
        sync_failed: false,
        timers_written: false,
        not_done: Vec::new(),
    };
    if mode == Mode::DryRun {
        println!("tapectl setup (DRY RUN — no changes made)");
    } else {
        println!("tapectl setup: each step says what it is about to do, then what it did.");
        if mode == Mode::Ask {
            println!("Enter takes the answer in [brackets]. Ctrl-C between steps is safe: run setup again to finish.");
        }
    }
    setup.refuse_another_escrow_key()?;
    setup.escrow_shown_earlier()?;
    for n in 1..=10 {
        crate::signal::check(|| {
            "setup stopped between steps; run `tapectl setup` again to finish".to_string()
        })?;
        match n {
            1 => setup.home(),
            2 => setup.staging(),
            3 => setup.drive(),
            4 => setup.keys(),
            5 => setup.locations(),
            6 => setup.collection(),
            7 => setup.timers(),
            8 => setup.check(),
            9 => setup.root_block(),
            _ => setup.next(),
        }?;
    }
    if setup.sync_failed {
        return Err(TapectlError::Other(format!(
            "setup finished its steps, but `tapectl collection sync` failed (step 6, above): \
             the units it refused are not registered. A unit whose {dotfile} names a tenant \
             that does not exist (a home started again, under another operator) is fixed by \
             deleting that {dotfile}, or by creating the tenant (`tapectl tenant add NAME`); \
             then run `tapectl collection sync`, and `tapectl collection status` to see them \
             registered",
            dotfile = ".tapectl-unit.toml"
        )));
    }
    if setup.check_failed {
        return Err(TapectlError::Other(
            "setup finished its steps, but `tapectl config check` found the configuration \
             invalid (above): fix what it names, then run `tapectl setup` again"
                .to_string(),
        ));
    }
    Ok(())
}

/// The anchor on the Quick start page that says how to get a tar at the floor.
const TAR_SECTION: &str = "#get-a-tar-that-meets-the-floor";

/// Check the tar setup would stage with against the writer's floor (GNU tar
/// 1.35 built with ACL support, ADR-0012 item 274), through the probe
/// `config check` and `stage create` use: the config's `[tar] binary` where
/// the home has a config, else `tar` on `PATH`. Below it, or missing, it
/// is an error that names the floor and what was found and where the way
/// to a tar is written; it runs nothing that needs root and has made
/// nothing yet.
fn tar_floor(paths: &TapectlPaths) -> Result<()> {
    use crate::policy::depth_check::{check_tar, TarToolCheck};
    let binary = existing_config(paths)?
        .map(|c| c.tar.binary)
        .unwrap_or_else(|| "tar".to_string());
    let (major, minor) = crate::tar::FLOOR;
    let found = match check_tar(&binary, &std::env::temp_dir()) {
        TarToolCheck::Ok { .. } => return Ok(()),
        TarToolCheck::Refused { refusal, .. } => refusal,
        TarToolCheck::Missing { path } => format!(
            "no tar was found at '{path}'; the writer's floor is GNU tar {major}.{minor} or \
             later, built with ACL support"
        ),
        TarToolCheck::Unreadable { path, detail } => format!(
            "the tar at '{path}' could not be probed ({detail}); the writer's floor is GNU \
             tar {major}.{minor} or later, built with ACL support"
        ),
    };
    Err(TapectlError::Other(format!(
        "setup stopped before it made anything: {found}. tapectl writes with GNU tar \
         {major}.{minor} or later built with ACL support (Debian 12 and Ubuntu 22.04 ship \
         1.34). Build one into /usr/local and name it in `[tar] binary`, or put it first on \
         PATH, as {QUICK_START_URL}{TAR_SECTION} says (setup never runs commands that need \
         root); then run `tapectl setup` again"
    )))
}

/// The questions, answered from stdin, by default, or (dry run) not at all.
pub(crate) struct Ask<'a> {
    pub(crate) mode: Mode,
    pub(crate) input: &'a mut dyn BufRead,
}

impl Ask<'_> {
    /// One line of text. `None` only in a dry run with no default.
    pub(crate) fn text(
        &mut self,
        question: &str,
        default: Option<&str>,
        flag: &str,
    ) -> Result<Option<String>> {
        match self.mode {
            Mode::DryRun => Ok(default.map(str::to_string)),
            Mode::Yes => match default {
                Some(d) => Ok(Some(d.to_string())),
                None => Err(TapectlError::Other(format!(
                    "setup --yes: \"{question}\" has no default; pass {flag}"
                ))),
            },
            Mode::Ask => loop {
                match default {
                    Some(d) => print!("  {question} [{d}]: "),
                    None => print!("  {question}: "),
                }
                let line = self.read_line(question, flag)?;
                match (line.as_str(), default) {
                    ("", Some(d)) => return Ok(Some(d.to_string())),
                    ("", None) => println!("  (an answer is needed here, or pass {flag})"),
                    (answer, _) => return Ok(Some(answer.to_string())),
                }
            },
        }
    }

    /// Yes or no; Enter (and `--yes`, and a dry run) takes `default`.
    pub(crate) fn confirm(&mut self, question: &str, default: bool) -> Result<bool> {
        if self.mode != Mode::Ask {
            return Ok(default);
        }
        loop {
            print!("  {question} [{}]: ", if default { "Y/n" } else { "y/N" });
            let line = self.read_line(question, "--yes")?;
            match line.to_ascii_lowercase().as_str() {
                "" => return Ok(default),
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => println!("  (y or n)"),
            }
        }
    }

    /// Ask for `word`, typed whole, up to [`WORD_TRIES`] times, Enter being a
    /// try. `false`: it was not typed. `again` is the command that goes on
    /// after a stop here.
    ///
    /// **What is typed is compared and dropped**, never shown, kept or put in
    /// an error: at the question about the escrow secret it can be the secret
    /// itself, pasted.
    pub(crate) fn typed_word(&mut self, question: &str, word: &str, again: &str) -> Result<bool> {
        for _ in 0..WORD_TRIES {
            print!("  {question} (type: {word}): ");
            let typed = self.line(&format!("setup stopped at a question; run `{again}` again"))?;
            match typed {
                None => {
                    return Err(TapectlError::Other(format!(
                        "stdin closed before \"{word}\" was typed; run `{again}` again in a \
                         terminal"
                    )))
                }
                Some(typed) if typed.eq_ignore_ascii_case(word) => return Ok(true),
                Some(_) => println!("  Nothing goes on until you type: {word}"),
            }
        }
        Ok(false)
    }

    fn read_line(&mut self, question: &str, flag: &str) -> Result<String> {
        self.line("setup stopped at a question; run `tapectl setup` again to finish")?
            .ok_or_else(|| {
                TapectlError::Other(format!(
                    "setup: stdin closed at \"{question}\"; run `tapectl setup` again, or pass \
                     {flag}"
                ))
            })
    }

    /// One line of stdin, trimmed; `None` when it is closed. `stopped` is
    /// said when Ctrl-C ended the wait.
    fn line(&mut self, stopped: &str) -> Result<Option<String>> {
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let n = self.input.read_line(&mut line)?;
        crate::signal::check(|| stopped.to_string())?;
        Ok((n > 0).then(|| line.trim().to_string()))
    }
}

/// How often [`Ask::typed_word`] asks before it gives up.
const WORD_TRIES: usize = 5;

// ── The escrow secret on paper ───────────────────────────────────────────
//
// Both modes: a minted escrow secret is shown once, so the mark
// `escrow-not-confirmed` ([`system::state::ESCROW_MARK`]) is in the state
// folder before it can be, and goes when the person has typed `written`
// (ADR-0012 items 370 and 371 Q8).

/// The word that says the escrow secret is on paper.
pub(crate) const WRITTEN: &str = "written";

/// The question [`WRITTEN`] answers, with the secret still on the screen.
pub(crate) const ON_PAPER: &str =
    "Is the escrow secret on paper, and the paper read back against the screen?";

/// The same on a later run, when the screen is gone.
pub(crate) const ON_PAPER_EARLIER: &str =
    "Is that secret on paper, and was the paper read back against the screen?";

/// What is said before [`ON_PAPER_EARLIER`].
pub(crate) const SHOWN_EARLIER: &str =
    "An earlier run made this archive's escrow identity, showed its secret once, and ended before \
     anyone said that it is on paper. It is stored nowhere, and no command shows it again.";

/// What is said once the secret is on paper.
pub(crate) const CLEAR_THE_SCREEN: &str =
    "Now clear the secret from this terminal and its scrollback (in tmux: tmux clear-history).";

/// What is said when `--yes --mint-escrow`, which nothing stops, printed the
/// secret into a file or a pipe.
pub(crate) const SECRET_IN_A_FILE: &str =
    "The escrow secret went where this run's error output goes, a file or a pipe and not a \
     terminal. Copy it onto paper from there, then delete every file that holds it.";

/// What is said before the escrow question.
pub(crate) const ABOUT_THE_ESCROW: &str =
    "the escrow identity is the one key that reads every tape if everything else is \
     lost. Minting one shows its secret once, to copy onto paper by hand: have paper \
     and a pen ready before you say yes. Or adopt the public key of one you already hold";

/// The escrow question; Enter is no (ADR-0012 item 365 Q22).
pub(crate) const MINT_QUESTION: &str =
    "Paper ready? Mint a new escrow identity now (its secret is shown once)";

/// The question after a no to [`MINT_QUESTION`]; Enter is no.
pub(crate) const ADOPT_QUESTION: &str =
    "Adopt the public key of an escrow identity you already hold?";

/// The question after a yes to [`ADOPT_QUESTION`].
pub(crate) const WHICH_KEY: &str = "The escrow public key to adopt (age1pq1…, or a .pub file)";

/// Why setup does not go on with an archive whose escrow secret no one has
/// said is on paper.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EscrowRefusal {
    /// It was asked for, [`WORD_TRIES`] times, and `written` was not typed.
    #[error("{}", .0.way_on())]
    NotOnPaper(Unconfirmed),

    /// It has to be asked, and `--yes` asks nothing.
    #[error(
        "the escrow secret of the archive in {} was shown once by an earlier run, and no one has \
         said that it is on paper. --yes cannot ask: run `{}` without --yes and answer the \
         question",
        .0.state.display(), .0.setup()
    )]
    CannotAsk(Unconfirmed),

    /// It would be printed into a file or a pipe, with someone there to read
    /// it off a screen. Nothing was minted.
    #[error(
        "the escrow secret is shown once, on the error output, and this run's error output goes \
         to a file or a pipe, where the secret would stay: no escrow identity was made. Run \
         `{setup}` again with the error output on the terminal (no `2>`, no `2>&1 | tee`)"
    )]
    NotOnATerminal {
        /// The command that sets this archive up.
        setup: &'static str,
    },

    /// `--escrow-public-key`, on an archive that has another escrow key.
    /// Tapes would go on being sealed to the first.
    #[error(
        "this archive's escrow key is not the one given: the archive has the key with the \
         FINGERPRINT {registered}, and the one given has {given}. No command replaces an escrow \
         identity. To go on with the archive's own, leave --escrow-public-key out. {}",
        other_key_way_out(state, *volumes, false)
    )]
    OtherKey {
        /// The FINGERPRINT of the archive's.
        registered: String,
        /// The FINGERPRINT of the one given.
        given: String,
        /// The archive's folder.
        state: PathBuf,
        /// How many volumes its catalog records.
        volumes: u64,
    },
}

/// How an archive comes to have the escrow key that was given, where it has
/// another.
pub(crate) fn other_key_way_out(state: &Path, volumes: u64, system: bool) -> String {
    let setup = if system {
        "tapectl setup --system"
    } else {
        "tapectl setup"
    };
    let anew = format!(
        "Only a new archive can have the one given: set this one aside with `{}`, delete the \
         .tapectl-unit.toml of each unit it has registered, then run `{setup}` again",
        set_aside_line(state, system, false)
    );
    match volumes {
        0 => anew,
        n => format!(
            "The catalog records {n} volume{}, sealed to the archive's own key: keep that key's \
             paper, and the folder this archive is set aside in, as long as those tapes. {anew}",
            if n == 1 { "" } else { "s" }
        ),
    }
}

/// An archive whose escrow secret may be on no paper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unconfirmed {
    /// Its state folder.
    pub state: PathBuf,
    /// How many volumes its catalog records; `None` when that is not known.
    pub volumes: Option<u64>,
    /// Whether it is a system install's, the service user's.
    pub system: bool,
}

impl Unconfirmed {
    /// The command that sets this archive up.
    pub fn setup(&self) -> &'static str {
        if self.system {
            "tapectl setup --system"
        } else {
            "tapectl setup"
        }
    }

    /// What to do when `written` was not typed: go on when it is on paper
    /// after all, and else the honest way out. Nothing here deletes a key.
    fn way_on(&self) -> String {
        let setup = self.setup();
        let begin = format!(
            "the escrow secret is not confirmed as on paper. If it is there after all, run \
             `{setup}` again and type {WRITTEN}. If it is not, nothing can show it again and no \
             command replaces an escrow identity"
        );
        let anew = format!(
            "`{}`, delete the {} of each unit it has registered, then run `{setup}` again",
            set_aside_line(&self.state, self.system, true),
            ".tapectl-unit.toml"
        );
        let recorded = match self.volumes {
            Some(0) => {
                return format!(
                    "{begin}: make a new archive. This one records no volume, so no tape is lost \
                     with it. Set it aside with {anew}"
                )
            }
            Some(1) => "Its catalog records 1 volume".to_string(),
            Some(n) => format!("Its catalog records {n} volumes"),
            None => "Its catalog may record volumes".to_string(),
        };
        let tapectl = if self.system { "tapectl-op" } else { "tapectl" };
        format!(
            "{begin}. {recorded}: those tapes open with the key files in {keys} and with nothing \
             else, and a Heir Kit made from this archive opens none of them. Keep the key files, \
             with a copy off this machine (`{tapectl} db backup DIR --include-keys`), and write no \
             more tapes from it. Tapes an heir can open need a new archive, its secret on paper, \
             and the same units written again: set this one aside with {anew}. Keep the folder it \
             was set aside in as long as its tapes",
            keys = self.state.join("keys").display()
        )
    }
}

/// The command that sets the archive in `state` aside, whole, in a folder of
/// its own there: the catalog, the keys and, when it is there (`marked`), the
/// mark. The state folder and the config stay, so setup then makes a new
/// archive in the same place. For a system install it runs as the service
/// user, whose folder no one else can look into (so the shell that expands
/// the `*` is that user's too).
pub(crate) fn set_aside_line(state: &Path, system: bool, marked: bool) -> String {
    let word = |text: &str| crate::unit::shell_word(text);
    let mark = if marked {
        format!(" {}", system::state::ESCROW_MARK)
    } else {
        String::new()
    };
    let script = format!(r#"cd "$1" && mkdir -m 0700 "$2" && mv tapectl.db* keys{mark} "$2""#);
    format!(
        "{who}sh -c {} sh {} set-aside-{}",
        word(&script),
        word(&state.display().to_string()),
        chrono::Utc::now().format("%Y%m%d-%H%M%S"),
        who = if system {
            format!("sudo -u {} ", system::places::SERVICE_USER)
        } else {
            String::new()
        },
    )
}

/// What step 4's question settled (ADR-0012 item 365, Q22).
#[derive(Debug, PartialEq, Eq)]
enum EscrowChoice {
    /// Mint a new escrow identity.
    Mint,
    /// Adopt this public key (or `.pub` file).
    Adopt(String),
    /// Neither, this run.
    NotNow,
}

struct Setup<'a> {
    startup: &'a Startup,
    paths: &'a TapectlPaths,
    args: &'a SetupArgs,
    mode: Mode,
    facts: &'a Facts,
    ask: Ask<'a>,
    /// Whether stderr, where the escrow secret is printed, is a terminal.
    stderr_is_terminal: bool,
    conn: Option<Connection>,
    /// `--escrow-public-key`, parsed before step 1 (PQ-3).
    escrow_key: Option<String>,
    /// Whether any step changed anything.
    changed: bool,
    check_failed: bool,
    /// Step 6's `collection sync` exited 2 (SETUP-1, ADR-0012 item 341).
    sync_failed: bool,
    timers_written: bool,
    /// Steps that ended "not done" or "skipped" (review 15 #22, G5-2):
    /// step 10 names them rather than say every step was done.
    not_done: Vec<&'static str>,
}

/// A typed refusal as this mode's error, whose commands [`run`] spells for
/// the home.
fn refused(refusal: impl std::fmt::Display) -> TapectlError {
    TapectlError::Other(refusal.to_string())
}

fn header(n: usize, title: &str) {
    println!("\n{n}. {title}");
}

/// `~/x` as the account's home, and a relative path refused.
fn absolute_dir(answer: &str, user_home: &Path, what: &str) -> Result<PathBuf> {
    let path = match answer.strip_prefix("~/") {
        Some(rest) => user_home.join(rest),
        None if answer == "~" => user_home.to_path_buf(),
        None => PathBuf::from(answer),
    };
    if !path.is_absolute() {
        return Err(TapectlError::Other(format!(
            "{what} \"{answer}\" is not an absolute path: give the whole path, from /"
        )));
    }
    Ok(path)
}

/// Free space at `dir`, binary units, or `None` when statvfs cannot say.
fn free_space(dir: &Path) -> Option<String> {
    let stat = nix::sys::statvfs::statvfs(dir).ok()?;
    let bytes = (stat.blocks_available() as u64).saturating_mul(stat.fragment_size() as u64);
    Some(crate::util::format_bytes_binary(
        i64::try_from(bytes).unwrap_or(i64::MAX),
    ))
}

/// A drive found under `/dev/tape/by-id`.
#[derive(Debug, Clone)]
pub struct FoundDrive {
    /// The by-id link.
    pub by_id: PathBuf,
    /// What it resolves to (`/dev/nstN`).
    pub node: Option<PathBuf>,
    /// Vendor and model, from sysfs.
    pub model: Option<String>,
    /// The generation the model names.
    pub generation: Option<crate::media::Generation>,
}

impl FoundDrive {
    fn describe(&self) -> String {
        let node = self
            .node
            .as_ref()
            .map(|n| format!(" → {}", n.display()))
            .unwrap_or_default();
        let model = self.model.as_deref().unwrap_or("model unknown");
        let generation = self
            .generation
            .map(|g| format!(", {g}"))
            .unwrap_or_default();
        format!("{}{node}: {model}{generation}", self.by_id.display())
    }
}

/// The non-rewinding drives listed in `dir` (`*-nst`), each with the identity
/// the kernel recorded for it. Nothing is opened: a readlink and sysfs.
pub fn list_drives(dir: &Path) -> Vec<FoundDrive> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut drives: Vec<FoundDrive> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with("-nst"))
        .map(|e| {
            let by_id = e.path();
            let identity = crate::tape::drive_identity::attached_identity(&by_id.to_string_lossy());
            let model = identity.as_ref().and_then(|i| i.model.clone());
            let vendor = identity.as_ref().and_then(|i| i.vendor.clone());
            let serial = identity.as_ref().and_then(|i| i.serial.clone());
            let drive = FoundDrive {
                node: std::fs::canonicalize(&by_id).ok(),
                generation: model
                    .as_deref()
                    .and_then(crate::tape::drive_identity::generation_from_model),
                model: match (vendor, model) {
                    (Some(v), Some(m)) => Some(format!("{v} {m}")),
                    (None, m) => m,
                    (v, None) => v,
                },
                by_id,
            };
            (drive, serial)
        })
        .fold(
            Vec::<(FoundDrive, Option<String>)>::new(),
            |mut acc, (d, serial)| {
                // udev links one drive under several names (its serial's, its
                // WWN's): one entry per node, by the name that carries the
                // serial when one does.
                let names_serial = |d: &FoundDrive| {
                    serial.as_deref().is_some_and(|s| {
                        d.by_id
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().contains(s))
                    })
                };
                match acc
                    .iter_mut()
                    .find(|(seen, _)| seen.node.is_some() && seen.node == d.node)
                {
                    Some((seen, _)) => {
                        if names_serial(&d) && !names_serial(seen) {
                            *seen = d;
                        }
                    }
                    None => acc.push((d, serial)),
                }
                acc
            },
        )
        .into_iter()
        .map(|(d, _)| d)
        .collect();
    drives.sort_by(|a, b| a.by_id.cmp(&b.by_id));
    drives
}

/// The drive's config name: `LTO-6` → `lto6`.
fn drive_name(generation: &str) -> String {
    generation
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The label prefix of a generation's cartridges: `LTO-6` → `L6`.
fn label_prefix(generation: &str) -> String {
    let digits: String = generation
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    format!("L{}", if digits.is_empty() { "?" } else { &digits })
}

/// One line of the root block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootLine {
    /// The word the line's reason is given under (`usermod`, `apt`, `age`).
    pub topic: String,
    pub command: String,
    pub why: String,
}

/// The major and minor version in the first word of an `age --version` or
/// `age-keygen --version` line, read as `scripts/first-run.sh` and the
/// tapes' RESTORE.sh read it: `v1.3.2` and `1.3.2` are 1.3; `(devel)`, an
/// empty line or anything else without a number, a dot and a number at its
/// start is `None`.
fn age_version(line: &str) -> Option<(u64, u64)> {
    let word = line.split_whitespace().next()?;
    let word = word.strip_prefix('v').unwrap_or(word);
    let (major, rest) = word.split_once('.')?;
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// What is wrong with `program` as `path_var` finds it, against
/// [`AGE_FLOOR`]: `None` when it is there and new enough. It runs the
/// program found with `--version`, stdin closed, and reads the first line.
pub(crate) fn age_problem(program: &str, path_var: &std::ffi::OsStr) -> Option<String> {
    let (major, minor) = AGE_FLOOR;
    let Some(path) = crate::policy::depth_check::resolve_on_path(program, path_var) else {
        return Some(format!("{program} is not on PATH"));
    };
    let shown = path.display();
    // A program written a moment ago can still be open for writing in a
    // child another thread forked (ETXTBSY): a test's stand-in, mostly.
    let mut tries = 0;
    let output = loop {
        match std::process::Command::new(&path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
        {
            Err(e) if e.raw_os_error() == Some(nix::libc::ETXTBSY) && tries < 5 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => break other,
        }
    };
    let output = match output {
        Ok(output) => output,
        Err(e) => return Some(format!("{program} at {shown} could not be run ({e})")),
    };
    let text = if output.stdout.is_empty() {
        output.stderr
    } else {
        output.stdout
    };
    let line: String = String::from_utf8_lossy(&text)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    match age_version(&line) {
        Some(found) if found >= AGE_FLOOR => None,
        Some(_) => Some(format!(
            "{program} {line} at {shown}, older than {major}.{minor}"
        )),
        None => Some(format!(
            "{program} at {shown} gives a version setup cannot read ('{line}'), which \
             setup counts as older than {major}.{minor}"
        )),
    }
}

/// The root block's line for age: `None` when `age` and `age-keygen` are
/// both on `path_var` at [`AGE_FLOOR`] or later. Otherwise the commands that
/// fetch the release `key escrow-kit` carries ([`HEIR_AGE`]), check its
/// sha256 and install both programs into /usr/local/bin, as
/// `scripts/first-run.sh` step 2 does. Never `apt install age`: the age
/// Debian 13 and Ubuntu 26.04 install, 1.2.1, cannot read a post-quantum
/// key. A version setup cannot read counts as too old: setup is the
/// operator's tool, and the operator can install a known one; only the
/// heir's RESTORE.sh goes on past a version it cannot read.
///
/// [`HEIR_AGE`]: crate::crypto::heir_age::HEIR_AGE
fn age_line(path_var: &std::ffi::OsStr) -> Option<RootLine> {
    use crate::crypto::heir_age::{tarball_name, HEIR_AGE};
    let problems: Vec<String> = AGE_PROGRAMS
        .iter()
        .filter_map(|program| age_problem(program, path_var))
        .collect();
    if problems.is_empty() {
        return None;
    }
    let (major, minor) = AGE_FLOOR;
    let tarball = tarball_name(&HEIR_AGE);
    Some(RootLine {
        topic: "age".to_string(),
        command: format!(
            "curl -fsSLO {url} && echo '{sha}  {tarball}' | sha256sum -c - && tar -xzf \
             {tarball} && sudo install -m 0755 age/age age/age-keygen /usr/local/bin/",
            url = HEIR_AGE.tarball_url,
            sha = HEIR_AGE.tarball_sha256,
        ),
        why: format!(
            "found: {found}. Every key tapectl makes is post-quantum (mlkem768x25519), which \
             only age and age-keygen {major}.{minor} or later read (ADR-0012 item 336): the \
             tapes' RESTORE.sh runs age, and `tapectl key escrow-kit` carries age {tag} \
             and no other. Not `apt install age`: Debian 13 and Ubuntu 26.04 install 1.2.1, \
             which refuses the key file (\"unknown identity type\", which age 1.3 says too of \
             a key line not typed exactly as the paper shows it, capitals \
             included). The line fetches age \
             {tag}'s release ({url}, an {arch} build), checks the tarball's sha256 \
             ({sha}) and installs age and age-keygen into /usr/local/bin, as \
             scripts/first-run.sh step 2 does; an older copy earlier on PATH still answers \
             first. A version setup cannot read counts as too old: setup is the operator's \
             tool, and only the heir's RESTORE.sh goes on past one",
            found = problems.join("; "),
            tag = HEIR_AGE.tag,
            url = HEIR_AGE.tarball_url,
            arch = HEIR_AGE.arch,
            sha = HEIR_AGE.tarball_sha256,
        ),
    })
}

/// What needs root, only the lines that apply (ADR-0012 items 227, 229).
pub fn root_lines(
    user: &str,
    drive_group: &str,
    groups: &[String],
    path_var: &std::ffi::OsStr,
    timers: bool,
    linger: bool,
) -> Vec<RootLine> {
    let mut lines = Vec::new();
    // A node owned by group `root` (no udev tape rule) is no group to join:
    // first-run.sh step 6 excludes it the same way (#599 9-3).
    if drive_group != "root" && !groups.iter().any(|g| g == drive_group) {
        lines.push(RootLine {
            topic: "usermod".to_string(),
            command: format!("sudo usermod -aG {drive_group} {user}"),
            why: format!("the drive's group; then log out and back in (`id` lists {drive_group})"),
        });
    }
    let mut missing: Vec<&str> = TOOLS
        .iter()
        .filter(|(tool, _)| crate::policy::depth_check::resolve_on_path(tool, path_var).is_none())
        .map(|(_, package)| *package)
        .collect();
    missing.dedup();
    if !missing.is_empty() {
        lines.push(RootLine {
            topic: "apt".to_string(),
            command: format!("sudo apt install {}", missing.join(" ")),
            why: "the tools tapectl and the tapes' RESTORE.sh run (Debian/Ubuntu package \
                  names; or your distro's)"
                .to_string(),
        });
    }
    lines.extend(age_line(path_var));
    if timers && !linger {
        lines.push(RootLine {
            topic: "loginctl".to_string(),
            command: format!("sudo loginctl enable-linger {user}"),
            why: "so the timers run while you are logged out".to_string(),
        });
    }
    lines
}

/// The group that owns `device`'s node, `tape` when it cannot be read.
fn drive_group(device: Option<&str>) -> String {
    use std::os::unix::fs::MetadataExt;
    device
        .and_then(|d| std::fs::metadata(d).ok())
        .and_then(|m| {
            nix::unistd::Group::from_gid(nix::unistd::Gid::from_raw(m.gid()))
                .ok()
                .flatten()
        })
        .map(|g| g.name)
        .unwrap_or_else(|| "tape".to_string())
}

/// `ExecStart=`'s program, quoted when it holds a space.
fn exec_word(path: &Path) -> String {
    let s = path.display().to_string();
    if s.chars().any(char::is_whitespace) {
        format!("\"{s}\"")
    } else {
        s
    }
}

/// The `Environment=` line that points a unit at `home`. systemd splits an
/// unquoted `Environment=` at whitespace, so a home with a space is written
/// as one quoted assignment (#599 9-4).
fn environment_line(home: &Path) -> String {
    let h = home.display().to_string();
    if h.chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\')
    {
        let escaped = h.replace('\\', "\\\\").replace('"', "\\\"");
        format!("Environment=\"TAPECTL_HOME={escaped}\"\n")
    } else {
        format!("Environment=TAPECTL_HOME={h}\n")
    }
}

/// How a unit names the archive its tapectl works on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitArchive {
    /// `TAPECTL_HOME`; `None` for the default home.
    pub home: Option<PathBuf>,
    /// `--config`; `None` for the `config.toml` in the home. A `[paths]`
    /// config places the home, so the home alone would find no config.
    pub config: Option<PathBuf>,
}

impl UnitArchive {
    /// The archive at `paths`, for an account whose default home is
    /// `default_home`.
    fn of(paths: &TapectlPaths, default_home: &Path) -> UnitArchive {
        let absolute =
            |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let config = (paths.config_file != paths.home.join("config.toml"))
            .then(|| absolute(&paths.config_file));
        // Beside a config the home is always named: `--config` alone would
        // take its folder for one that has no `[paths]`.
        let home = (paths.home != default_home || config.is_some()).then(|| paths.home.clone());
        UnitArchive { home, config }
    }

    fn environment(&self) -> String {
        self.home
            .as_deref()
            .map(environment_line)
            .unwrap_or_default()
    }

    /// What `ExecStart=` has between the program and its command.
    fn argument(&self) -> String {
        match &self.config {
            Some(config) => format!(" --config {}", exec_word(config)),
            None => String::new(),
        }
    }

    /// Whether the service units already in `dir` run tapectl for it.
    fn is_served_by(&self, dir: &Path) -> bool {
        let env = self.environment();
        let argument = self.argument();
        [(UNIT_FILES[0], " db backup "), (UNIT_FILES[2], " audit")]
            .iter()
            .all(|(file, command)| {
                let Ok(text) = std::fs::read_to_string(dir.join(file)) else {
                    return false;
                };
                let home = match env.is_empty() {
                    false => text.lines().any(|l| l == env.trim_end()),
                    true => !text.contains("TAPECTL_HOME="),
                };
                let config = match argument.is_empty() {
                    false => text.contains(&format!("{argument}{command}")),
                    true => !text.contains(" --config "),
                };
                home && config
            })
    }
}

/// The catalog-backup timer setup writes ([`UNIT_FILES`]`[1]`): daily, as
/// contrib's timer for the service-user path (finding U10, ADR-0012 item 347
/// Q26).
const BACKUP_TIMER: &str = "# Written by `tapectl setup`.\n\
     [Unit]\n\
     Description=Daily tapectl catalog backup\n\
     \n\
     [Timer]\n\
     # Daily, in the small hours, as contrib's timer: a backup after\n\
     # every session (ADR-0012, 2026-09-24 item 5; item 347 Q26). For a\n\
     # copy the moment a write session ends:\n\
     # systemctl --user start tapectl-backup.service\n\
     OnCalendar=*-*-* 03:00:00\n\
     # A machine that was off then backs up at its next start.\n\
     Persistent=true\n\
     RandomizedDelaySec=15m\n\
     Unit=tapectl-backup.service\n\
     \n\
     [Install]\n\
     WantedBy=timers.target\n";

/// The weekly catalog-backup timer every setup before 2.5.0 wrote (v1.9.1 to
/// v2.4.0, byte for byte). A second run of setup replaces exactly this text
/// with [`BACKUP_TIMER`] (ADR-0012 item 349, Q41); a timer edited by hand is
/// left as it is.
const WEEKLY_BACKUP_TIMER: &str = "# Written by `tapectl setup`.\n\
     [Unit]\n\
     Description=Weekly tapectl catalog backup\n\
     \n\
     [Timer]\n\
     # Weekly, Sunday night. After a write session, a backup at once:\n\
     # systemctl --user start tapectl-backup.service\n\
     OnCalendar=Sun *-*-* 03:00:00\n\
     # A machine that was off then backs up at its next start.\n\
     Persistent=true\n\
     RandomizedDelaySec=15m\n\
     Unit=tapectl-backup.service\n\
     \n\
     [Install]\n\
     WantedBy=timers.target\n";

/// How many dated copies the backup service keeps (`db backup DIR --keep
/// 14`; ADR-0012 item 365, Q14): two weeks of the daily timer.
const BACKUP_KEEP: &str = " --keep 14";

/// The backup service's text, from its rendered words; `keep` is
/// [`BACKUP_KEEP`], or empty for the text setup wrote before item 365.
fn backup_service(env: &str, exe: &str, backup: &str, keep: &str) -> String {
    format!(
        "# Written by `tapectl setup`.\n\
         [Unit]\n\
         Description=tapectl catalog backup (db backup to {backup}, no tape)\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         {env}\
         ExecStart={exe} db backup {backup}{keep}\n\
         # 75: the catalog was busy; the next run backs it up.\n\
         SuccessExitStatus=75\n"
    )
}

/// The service text with `--keep 14`, when `old` is, byte for byte, the
/// backup service an earlier setup wrote without it (ADR-0012 item 365,
/// Q14), for the home `env` names; `None` for any other text, which is the
/// operator's and is left as it is.
fn backup_service_with_keep(old: &str, env: &str) -> Option<String> {
    let line = old.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
    let (exe, backup) = line.split_once(" db backup ")?;
    (backup_service(env, exe, backup, "") == old)
        .then(|| backup_service(env, exe, backup, BACKUP_KEEP))
}

/// The four user unit files: name and text.
pub fn unit_files(
    exe: &Path,
    archive: &UnitArchive,
    backup_dir: &Path,
) -> Vec<(&'static str, String)> {
    let env = archive.environment();
    let exe = exec_word(exe) + &archive.argument();
    let backup = exec_word(backup_dir);
    vec![
        (
            UNIT_FILES[0],
            backup_service(&env, &exe, &backup, BACKUP_KEEP),
        ),
        (UNIT_FILES[1], BACKUP_TIMER.to_string()),
        (
            UNIT_FILES[2],
            format!(
                "# Written by `tapectl setup`.\n\
                 [Unit]\n\
                 Description=tapectl advisory audit (read-only, no tape)\n\
                 \n\
                 [Service]\n\
                 Type=oneshot\n\
                 {env}\
                 ExecStart={exe} audit\n\
                 # 1: warnings only, advisory; 75: the catalog was busy. Only 2\n\
                 # (violations) fails the unit: `journalctl --user -u tapectl-audit`.\n\
                 SuccessExitStatus=1 75\n"
            ),
        ),
        (
            UNIT_FILES[3],
            "# Written by `tapectl setup`.\n\
             [Unit]\n\
             Description=Weekly tapectl advisory audit\n\
             \n\
             [Timer]\n\
             OnCalendar=Mon *-*-* 09:00:00\n\
             Persistent=true\n\
             RandomizedDelaySec=30m\n\
             Unit=tapectl-audit.service\n\
             \n\
             [Install]\n\
             WantedBy=timers.target\n"
                .to_string(),
        ),
    ]
}

impl Setup<'_> {
    fn dry(&self) -> bool {
        self.mode == Mode::DryRun
    }

    /// The catalog, opened once the home exists. `None` in a dry run on a
    /// home that does not exist yet.
    fn conn(&mut self) -> Result<Option<&Connection>> {
        if self.conn.is_none() && self.paths.is_initialized() {
            self.conn = Some(crate::db::open(&self.paths.db_file)?);
        }
        Ok(self.conn.as_ref())
    }

    fn config(&self) -> Result<Option<Config>> {
        if !self.paths.config_file.exists() {
            return Ok(None);
        }
        Ok(Some(
            Config::load(&self.paths.config_file)?.settle_on(self.paths),
        ))
    }

    fn operator(&mut self) -> Result<Option<String>> {
        Ok(match self.conn()? {
            Some(conn) => crate::db::queries::get_operator_tenant(conn)?.map(|t| t.name),
            None => None,
        })
    }

    fn location_names(&mut self) -> Result<Vec<String>> {
        let Some(conn) = self.conn()? else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare("SELECT name FROM locations ORDER BY id")?;
        let names = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(names)
    }

    // ── 1. Home ──────────────────────────────────────────────────────────

    fn home(&mut self) -> Result<()> {
        header(1, "Home: where the catalog, config and keys live");
        let home = self.paths.home.display().to_string();
        let why = self.startup.why();
        // What a split layout holds is named whole; a single folder's names
        // stand for the home just printed.
        let split = self.paths.is_split();
        let made_there = if split {
            format!(
                "the catalog {}, {}/",
                self.paths.db_file.display(),
                self.paths.keys_shown()
            )
        } else {
            "the catalog tapectl.db, keys/".to_string()
        };
        let the_config = if split {
            format!("the config {}", self.paths.config_file.display())
        } else {
            "the config.toml there".to_string()
        };
        if self.paths.is_initialized() {
            println!("  already done: the home is {home} ({why})");
            println!("  every step already done is skipped");
            return Ok(());
        }
        println!("  the home will be {home} ({why})");
        println!("  (to put it elsewhere, stop here and run `tapectl --home DIR setup`)");
        // Issue #538: a config.toml already there is kept, never written
        // over; one that does not load is refused, dry run included.
        let kept = existing_config(self.paths)?.is_some();
        if self.dry() {
            if kept {
                println!("  would keep {the_config} and make {made_there}");
            } else {
                println!("  would make it: config.toml, the catalog tapectl.db, keys/");
            }
            return Ok(());
        }
        if !self.ask.confirm("Make the home there?", true)? {
            return Err(TapectlError::Other(
                "nothing made: run `tapectl --home DIR setup` to put the home in DIR".to_string(),
            ));
        }
        let made = make_home(self.paths, false)?;
        self.conn = Some(made.conn);
        self.changed = true;
        if made.config_kept && split {
            println!("  made {made_there}; kept {the_config}, as it was");
        } else if made.config_kept {
            println!(
                "  made {home}: the catalog tapectl.db, keys/; kept the config.toml that was \
                 there, as it was"
            );
        } else {
            println!("  made {home}: config.toml, the catalog tapectl.db, keys/");
        }
        Ok(())
    }

    // ── 2. Staging ───────────────────────────────────────────────────────

    fn staging(&mut self) -> Result<()> {
        header(
            2,
            "Staging: where archives wait between staging and the tape",
        );
        let cfg = self.config()?;
        let current = cfg
            .as_ref()
            .map(|c| PathBuf::from(&c.staging.directory))
            .unwrap_or_else(|| self.paths.default_staging_dir());
        if self.args.staging.is_none() && cfg.is_some() && current.is_dir() {
            println!(
                "  already done: staged slices go in {} ({} free)",
                current.display(),
                free_space(&current).unwrap_or_else(|| "free space unknown".into())
            );
            return Ok(());
        }
        println!(
            "  staged slices are the encrypted archives waiting for the tape; give them a big \
             disk that is not the one your data is on"
        );
        let answer = match &self.args.staging {
            Some(given) => given.clone(),
            None => self
                .ask
                .text(
                    "Staging directory",
                    Some(&current.display().to_string()),
                    "--staging DIR",
                )?
                .expect("a default is given"),
        };
        let want = absolute_dir(&answer, &self.facts.user_home, "staging directory")?;
        if !want.exists() {
            if self.dry() {
                println!("  would create {}", want.display());
            } else if self.ask.confirm(
                &format!("{} does not exist. Create it?", want.display()),
                true,
            )? {
                std::fs::create_dir_all(&want).map_err(|e| {
                    TapectlError::Other(format!("could not create {}: {e}", want.display()))
                })?;
                crate::config::secure_path(&want, 0o700);
                self.changed = true;
                println!("  made {}", want.display());
            } else {
                return Err(TapectlError::Other(format!(
                    "staging: {} does not exist; create it, or give another with --staging DIR",
                    want.display()
                )));
            }
        } else if !want.is_dir() {
            return Err(TapectlError::Other(format!(
                "staging: {} is not a directory",
                want.display()
            )));
        }
        if want.exists() {
            if nix::unistd::access(&want, nix::unistd::AccessFlags::W_OK).is_err() {
                return Err(TapectlError::Other(format!(
                    "staging: {} is not writable by {}; give a directory you can write, with \
                     --staging DIR",
                    want.display(),
                    self.facts.user
                )));
            }
            println!(
                "  {} is writable, {} free",
                want.display(),
                free_space(&want).unwrap_or_else(|| "free space unknown".into())
            );
        }
        if want != current || cfg.is_none() {
            let value = want.display().to_string();
            if self.dry() {
                println!("  would set staging.directory = \"{value}\" in config.toml");
            } else {
                crate::cli::config::run_edit(
                    self.paths,
                    &ConfigCommands::Set {
                        key: "staging.directory".to_string(),
                        value: format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")),
                    },
                    crate::cli::Globals::default(),
                )?;
                self.changed = true;
            }
        }
        Ok(())
    }

    // ── 3. Drive ─────────────────────────────────────────────────────────

    fn drive(&mut self) -> Result<()> {
        header(3, "Drive: the tape drive tapectl writes with");
        if let Some(b) = self.config()?.and_then(|c| c.backends.lto.first().cloned()) {
            println!(
                "  already done: drive {} ({}) at {}",
                b.name, b.generation, b.device_tape
            );
            return Ok(());
        }
        let drives = list_drives(&self.facts.by_id_dir);
        let device = match &self.args.device {
            Some(d) => d.clone(),
            None => self.choose_drive(&drives)?,
        };
        // A /dev/nstN is written as the by-id link that names it: nstN
        // numbering is not stable across reboots.
        let device = match std::fs::canonicalize(&device) {
            Ok(node) if !device.starts_with(&*self.facts.by_id_dir.to_string_lossy()) => {
                match drives.iter().find(|d| d.node.as_ref() == Some(&node)) {
                    Some(d) => {
                        let by_id = d.by_id.display().to_string();
                        println!("  {device} is {by_id}: writing the by-id link, which survives a reboot");
                        by_id
                    }
                    None => device,
                }
            }
            _ => device,
        };
        // Identity only, from sysfs: no command goes to the drive.
        let attached = crate::tape::drive_identity::attached_identity(&device);
        let mut declared = self.args.generation.clone();
        let generation = loop {
            match crate::cli::drive::drive_generation(
                &device,
                declared.as_deref(),
                attached.as_ref(),
            ) {
                Ok(g) => break g,
                Err(e) if self.mode == Mode::Ask && declared.is_none() => {
                    println!("  {e}");
                    declared = self.ask.text(
                        "Generation the drive writes, e.g. LTO-6",
                        None,
                        "--generation GEN",
                    )?;
                }
                Err(e) if self.dry() && declared.is_none() => {
                    println!("  {e}");
                    println!(
                        "  would add the drive at {device} once --generation names its generation"
                    );
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        };
        if let Some(read) = &generation.read_from {
            println!("  {read}");
        }
        let canonical = crate::media::Generation::parse(&generation.generation)
            .map(|g| g.as_str().to_string())
            .unwrap_or_else(|| generation.generation.clone());
        let name = drive_name(&canonical);
        if self.dry() {
            println!("  would add drive \"{name}\" ({canonical}) at {device}, as `tapectl drive add` does");
            return Ok(());
        }
        println!("  adding drive \"{name}\" ({canonical}) at {device}");
        crate::cli::backend::add(
            self.paths,
            &name,
            &device,
            None,
            &generation.generation,
            None,
            None,
            crate::cli::Globals::default(),
        )?;
        self.changed = true;
        Ok(())
    }

    fn choose_drive(&mut self, drives: &[FoundDrive]) -> Result<String> {
        match drives {
            [] => {
                println!(
                    "  no tape drive is listed under {}. Either it is not attached (check the cable \
                     and power, then `lsscsi`), or this account cannot see it (it must be in the \
                     drive's group, `tape` on most systems: see the root block at the end).",
                    self.facts.by_id_dir.display()
                );
                println!(
                    "  A drive not attached now can be added by its path, with --generation for \
                     the generation it writes."
                );
                Ok(self
                    .drive_answer(
                        "The drive's path, e.g. /dev/tape/by-id/<DRIVE>-nst",
                        "--device PATH (and --generation GEN)",
                        &[],
                    )?
                    .unwrap_or_else(|| "<--device>".to_string()))
            }
            [one] => {
                println!("  found {}", one.describe());
                let path = one.by_id.display().to_string();
                if self.ask.confirm("Use this drive?", true)? {
                    Ok(path)
                } else {
                    Ok(self
                        .drive_answer("The drive's path", "--device PATH", &[])?
                        .unwrap_or(path))
                }
            }
            several => {
                println!("  found {} drives:", several.len());
                for (i, d) in several.iter().enumerate() {
                    println!("    {}) {}", i + 1, d.describe());
                }
                Ok(self
                    .drive_answer(
                        "Which drive (its number or its path)",
                        "--device PATH",
                        several,
                    )?
                    .unwrap_or_else(|| "<--device>".to_string()))
            }
        }
    }

    /// A drive typed at a prompt (review 15 #22, G5-5): a number picks one
    /// of `listed` (1 to N); anything else is a path, which must be
    /// absolute. A number out of range or a relative path is asked again,
    /// never written as the drive's path. An absolute path that does not
    /// exist is taken: a drive may be added before it is attached (the
    /// `[]` branch says so, and `drive add` only warns).
    fn drive_answer(
        &mut self,
        question: &str,
        flag: &str,
        listed: &[FoundDrive],
    ) -> Result<Option<String>> {
        loop {
            let Some(answer) = self.ask.text(question, None, flag)? else {
                return Ok(None);
            };
            if let Ok(n) = answer.parse::<usize>() {
                match listed.get(n.wrapping_sub(1)) {
                    Some(d) if n >= 1 => return Ok(Some(d.by_id.display().to_string())),
                    _ if !listed.is_empty() => {
                        println!(
                            "  (there is no drive {n}: give 1 to {}, or a path from /)",
                            listed.len()
                        );
                        continue;
                    }
                    _ => {}
                }
            }
            if Path::new(&answer).is_absolute() || self.mode != Mode::Ask {
                return Ok(Some(answer));
            }
            println!("  (\"{answer}\" is not an absolute path: give the whole path, from /)");
        }
    }

    /// `--escrow-public-key K` on an archive whose escrow key is another:
    /// before any step, since nothing the steps do would seal a tape to K.
    fn refuse_another_escrow_key(&mut self) -> Result<()> {
        let Some(given) = self.escrow_key.clone() else {
            return Ok(());
        };
        let state = self.paths.home.clone();
        let Some(conn) = self.conn()? else {
            return Ok(());
        };
        let Some(registered) = crate::db::queries::escrow_public_key(conn)? else {
            return Ok(());
        };
        if registered == given {
            return Ok(());
        }
        let volumes: i64 = conn.query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))?;
        use crate::crypto::escrow_kit::fingerprint;
        Err(refused(EscrowRefusal::OtherKey {
            registered: fingerprint(&registered),
            given: fingerprint(&given),
            state,
            volumes: volumes.unsigned_abs(),
        }))
    }

    // ── 4. Keys ──────────────────────────────────────────────────────────

    fn keys(&mut self) -> Result<()> {
        header(4, "Keys: the operator's keys and the escrow identity");
        let operator = match self.operator()? {
            Some(name) => {
                println!(
                    "  already done: the operator is \"{name}\", with its keys in {}/",
                    self.paths.keys_shown()
                );
                name
            }
            None => {
                let default = crate::tenant::operator_name_for_init(
                    None,
                    Some(&self.facts.user),
                    self.facts.euid,
                    crate::tenant::system_uid_min(),
                )
                .ok();
                let name = match &self.args.operator {
                    Some(n) => n.clone(),
                    None => self
                        .ask
                        .text("The operator's name", default.as_deref(), "--operator NAME")?
                        .unwrap_or_else(|| "<operator>".to_string()),
                };
                if self.dry() {
                    println!(
                        "  would make the operator \"{name}\", with a primary and a backup key pair \
                         in {}/",
                        self.paths.keys_shown()
                    );
                    name
                } else {
                    crate::tenant::refuse_stray_key_files(
                        self.paths,
                        &name,
                        crate::tenant::MINTED_ALIASES,
                    )?;
                    let paths = self.paths;
                    let conn = self.conn()?.expect("the home exists");
                    crate::tenant::add_tenant(conn, paths, &name, Some("System operator"), true)?;
                    self.changed = true;
                    println!(
                        "  made the operator \"{name}\", with a primary and a backup key pair in \
                         {}",
                        paths.keys_dir.display()
                    );
                    name
                }
            }
        };
        let escrow = match self.conn()? {
            Some(conn) => crate::db::queries::escrow_key_exists(conn)?,
            None => false,
        };
        if escrow {
            println!("  already done: the escrow identity is registered");
            return Ok(());
        }
        let adopt = match &self.escrow_key {
            Some(k) => Some(k.clone()),
            None if self.args.mint_escrow => None,
            // Item 320 (amending 188): unattended, the permanent identity is
            // minted only when asked for, as `first-run.sh --auto` refuses
            // without `--mint-escrow`. No command replaces it (ADR-0005).
            None if self.mode == Mode::Yes => {
                return Err(TapectlError::Other(
                    "setup --yes: the escrow identity is permanent and no command replaces it \
                     (ADR-0005), so --yes mints one only when asked: pass --mint-escrow to mint \
                     it (its secret is shown once, to copy onto paper), or --escrow-public-key \
                     KEY_OR_FILE to adopt the public key of one you already hold. No escrow \
                     identity was minted; run setup again with one of them to finish"
                        .to_string(),
                ));
            }
            None => match self.ask_escrow()? {
                EscrowChoice::Mint => None,
                EscrowChoice::Adopt(v) => Some(crate::crypto::keys::read_or_parse_public_key(&v)?),
                EscrowChoice::NotNow => {
                    println!(
                        "  not done: no escrow identity yet; run `{} setup` again when you \
                         have paper ready, or with --escrow-public-key KEY_OR_FILE",
                        self.startup.command_word()
                    );
                    self.not_done.push("escrow identity not made (step 4)");
                    return Ok(());
                }
            },
        };
        if self.dry() {
            match adopt {
                Some(k) => println!(
                    "  would adopt the escrow public key {}",
                    crate::crypto::escrow_kit::key_for_display(&k)
                ),
                None => {
                    println!(
                        "  would mint the escrow identity for \"{operator}\" and show its \
                         secret once, to copy onto paper; it is stored nowhere"
                    );
                    if !self.args.mint_escrow {
                        println!(
                            "  (under --yes, only with --mint-escrow; or adopt one with \
                             --escrow-public-key)"
                        );
                    }
                }
            }
            return Ok(());
        }
        let paths = self.paths;
        let waits = self.mode == Mode::Ask;
        let on_terminal = self.stderr_is_terminal;
        let conn = self.conn()?.expect("the home exists");
        match adopt {
            Some(value) => {
                let pk = crate::cli::key::adopt_escrow_recipient(conn, paths, &value)?;
                self.changed = true;
                println!(
                    "  adopted the escrow public key {pk}; its secret stays wherever you keep it"
                );
            }
            None => {
                // As `init` mints it (ADR-0005): the secret is shown once, on
                // stderr, and stored nowhere.
                //
                // The mark first: from here to the word `written` a run that
                // ends is asked again. Under --yes the flag is the consent,
                // and nothing waits (the guarantees ledger's G13 a).
                if waits {
                    if !on_terminal {
                        return Err(refused(EscrowRefusal::NotOnATerminal {
                            setup: "tapectl setup",
                        }));
                    }
                    system::service::escrow_mark_set(paths).map_err(refused)?;
                }
                let created = match crate::cli::key::create_escrow_recipient(conn, paths, None) {
                    Ok(created) => created,
                    // Nothing was minted, so there is no secret to ask about.
                    Err(e) => {
                        if waits {
                            self.forget_the_mark()?;
                        }
                        return Err(e);
                    }
                };
                self.changed = true;
                crate::cli::key::print_escrow_secret_warning(
                    &created.keypair.public_key,
                    &created.keypair.secret_key,
                );
                println!("  escrow:   {}", created.keypair.public_key);
                println!(
                    "            FINGERPRINT {}",
                    crate::crypto::escrow_kit::fingerprint(&created.keypair.public_key)
                );
                println!(
                    "            (the SECRET was printed above, once: copy it onto paper now, \
                     check it with `age-keygen -y | sha256sum`, typing the secret without the \
                     spaces, then Enter and Ctrl-D, and keep it in two places; ADR-0005)"
                );
                if waits {
                    self.escrow_on_paper(ON_PAPER)?;
                } else if !on_terminal {
                    println!("  {SECRET_IN_A_FILE}");
                }
            }
        }
        Ok(())
    }

    /// Step 4's question (ADR-0012 item 365, Q22, review 15 G5-4): the
    /// escrow identity is minted only on a typed yes once paper is ready;
    /// Enter is no, then the offer to adopt one already held, whose Enter is
    /// no too: nothing is made, and a later run asks again. A dry run takes
    /// the mint, to show it.
    fn ask_escrow(&mut self) -> Result<EscrowChoice> {
        println!("  {ABOUT_THE_ESCROW}");
        if self.ask.confirm(MINT_QUESTION, self.mode != Mode::Ask)? {
            return Ok(EscrowChoice::Mint);
        }
        if !self.ask.confirm(ADOPT_QUESTION, false)? {
            return Ok(EscrowChoice::NotNow);
        }
        Ok(self
            .ask
            .text(WHICH_KEY, None, "--escrow-public-key KEY_OR_FILE")?
            .map_or(EscrowChoice::NotNow, EscrowChoice::Adopt))
    }

    /// Before the first step: a mark an earlier run left. Its secret is asked
    /// about before anything else is done, and `--yes`, which cannot ask, is
    /// refused. A mark beside an archive with no escrow identity is a run
    /// that stopped before it minted one: no secret was shown, and it goes.
    fn escrow_shown_earlier(&mut self) -> Result<()> {
        if system::state::escrow_mark_file(&self.paths.home)
            .symlink_metadata()
            .is_err()
        {
            return Ok(());
        }
        let minted = match self.conn()? {
            Some(conn) => crate::db::queries::escrow_key_exists(conn)?,
            None => false,
        };
        match (minted, self.mode) {
            (false, Mode::DryRun) => Ok(()),
            (false, _) => self.forget_the_mark(),
            (true, Mode::DryRun) => {
                println!(
                    "\nBefore the first step: would ask whether the escrow secret an earlier run \
                     showed is on paper"
                );
                Ok(())
            }
            (true, Mode::Yes) => {
                let archive = self.unconfirmed()?;
                Err(refused(EscrowRefusal::CannotAsk(archive)))
            }
            (true, Mode::Ask) => {
                println!("\n  {SHOWN_EARLIER}");
                self.escrow_on_paper(ON_PAPER_EARLIER)
            }
        }
    }

    /// Wait for the word [`WRITTEN`], then take the mark away.
    fn escrow_on_paper(&mut self, question: &str) -> Result<()> {
        if !self.ask.typed_word(question, WRITTEN, "tapectl setup")? {
            let archive = self.unconfirmed()?;
            return Err(refused(EscrowRefusal::NotOnPaper(archive)));
        }
        self.forget_the_mark()?;
        println!("  {CLEAR_THE_SCREEN}");
        Ok(())
    }

    fn unconfirmed(&mut self) -> Result<Unconfirmed> {
        let volumes: i64 = match self.conn()? {
            Some(conn) => conn.query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))?,
            None => 0,
        };
        Ok(Unconfirmed {
            state: self.paths.home.clone(),
            volumes: Some(volumes.unsigned_abs()),
            system: false,
        })
    }

    fn forget_the_mark(&self) -> Result<()> {
        system::service::escrow_mark_clear(self.paths)
            .map(|_| ())
            .map_err(refused)
    }

    // ── 5. Locations ─────────────────────────────────────────────────────

    fn locations(&mut self) -> Result<()> {
        header(5, "Locations: the places cartridges are kept");
        let existing = self.location_names()?;
        if self.args.locations.is_empty() && existing.len() >= 2 {
            println!("  already done: {}", existing.join(", "));
            return Ok(());
        }
        let wanted: Vec<String> = if self.args.locations.is_empty() {
            println!(
                "  two places, so one copy survives what happens to the other (a fire, a \
                 flood, a burglary)"
            );
            let first = self
                .ask
                .text("The first place", Some("home"), "--location NAME")?
                .expect("a default is given");
            let second = self
                .ask
                .text(
                    "The second place, away from the first",
                    Some("offsite"),
                    "--location NAME",
                )?
                .expect("a default is given");
            vec![first, second]
        } else {
            self.args.locations.clone()
        };
        let mut places = existing.clone();
        for name in &wanted {
            let name = name.trim().to_string();
            if !places.contains(&name) {
                places.push(name);
            }
        }
        if places.len() < 2 {
            println!(
                "  warning: one place is not two: a fire or a flood takes both copies. Give \
                 --location twice, or add a second with `tapectl location add NAME`"
            );
        }
        for name in wanted {
            let name = name.trim().to_string();
            if existing.contains(&name) {
                println!("  already done: location \"{name}\"");
                continue;
            }
            if self.dry() {
                println!("  would add location \"{name}\", as `tapectl location add` does");
                continue;
            }
            let conn = self.conn()?.expect("the home exists");
            crate::cli::location::run(
                conn,
                &LocationCommands::Add {
                    name: name.clone(),
                    description: None,
                    kind: "shelf".to_string(),
                },
                crate::cli::Globals::default(),
            )?;
            self.changed = true;
        }
        self.arm_two_places(&places)
    }

    /// Review 15 Q5 (UX3-5, ADR-0012 item 365): the two places are asked for
    /// "so one copy survives", so setup writes them to `[defaults] copies_at`,
    /// one copy at each, and `audit`'s `location_presence` holds every unit to
    /// them. Not when the file already names a `copies_at` (the operator's own
    /// is kept), nor with fewer than two places. The two copies at one each
    /// are the default `min_copies` of 2, so the copy floor does not move.
    fn arm_two_places(&mut self, places: &[String]) -> Result<()> {
        let [first, second, ..] = places else {
            return Ok(());
        };
        if self
            .config()?
            .is_some_and(|c| !c.defaults.copies_at.is_empty())
        {
            return Ok(());
        }
        let bare = |n: &str| {
            !n.is_empty()
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        if !bare(first) || !bare(second) {
            println!(
                "  to have audit hold every unit to both places, set [defaults] copies_at = \
                 {{ \"{first}\" = 1, \"{second}\" = 1 }} in config.toml by hand"
            );
            return Ok(());
        }
        for name in [first, second] {
            if self.dry() {
                println!("  would set defaults.copies_at.{name} = 1 in config.toml");
                continue;
            }
            crate::cli::config::run_edit(
                self.paths,
                &ConfigCommands::Set {
                    key: format!("defaults.copies_at.{name}"),
                    value: "1".to_string(),
                },
                crate::cli::Globals::default(),
            )?;
            self.changed = true;
        }
        if !self.dry() {
            println!(
                "  set [defaults] copies_at = {{ {first} = 1, {second} = 1 }}: audit now names \
                 a unit with no copy at either place"
            );
        }
        Ok(())
    }

    // ── 6. Collection ────────────────────────────────────────────────────

    fn collection(&mut self) -> Result<()> {
        header(
            6,
            "First collection: a folder whose subfolders are the units",
        );
        let cfg = self.config()?;
        if let Some(cfg) = cfg.as_ref().filter(|c| !c.collections.is_empty()) {
            let names: Vec<&str> = cfg.collections.iter().map(|c| c.name.as_str()).collect();
            let Some(conn) = self.conn()? else {
                // A kept config.toml and no catalog yet (#538), previewed by a
                // dry run: nothing to sync against until the home is made.
                println!("  already done: collection {}", names.join(", "));
                println!("  would register its unit folders once the catalog is made");
                return Ok(());
            };
            let mut unregistered = 0;
            // Review 15 #22 (G5-1): a folder the sync refuses is never
            // counted in `created`, and a collection whose root or tenant is
            // refused counts nothing at all: a preview with an error, or one
            // that failed, is synced again, so its refusals are printed and
            // the run fails as the first one did (SETUP-1), never "already
            // done" with the units unregistered.
            let mut refused = false;
            for lib in &cfg.collections {
                match crate::collection::sync::sync_collection_with_config(conn, cfg, lib, true) {
                    Ok(preview) => {
                        unregistered += preview.created;
                        refused |= preview
                            .severities()
                            .contains(&crate::collection::Severity::Error);
                    }
                    Err(_) => refused = true,
                }
            }
            println!("  already done: collection {}", names.join(", "));
            if unregistered > 0 {
                println!(
                    "  {} not registered yet",
                    crate::render::plural(
                        unregistered as i64,
                        "unit folder is",
                        "unit folders are"
                    )
                );
            }
            if refused {
                println!(
                    "  the last sync refused some of its folders: `{} collection sync` says \
                     which, and why",
                    self.startup.command_word()
                );
            }
            if unregistered > 0 || refused {
                self.register_units()?;
            }
            return Ok(());
        }
        println!(
            "  a collection is a folder whose subfolders are the units, one folder, one unit: \
             /media/photos with 2019-italy/ and 2020-garden/ in it makes two units"
        );
        let Some(root) = (match &self.args.collection_root {
            Some(r) => Some(r.clone()),
            None => self.ask.text(
                "The collection's folder, e.g. /media/photos",
                None,
                "--collection-root DIR",
            )?,
        }) else {
            println!("  would ask for the collection's folder (--collection-root DIR)");
            return Ok(());
        };
        let root_path = absolute_dir(&root, &self.facts.user_home, "the collection's folder")?;
        let root = root_path.display().to_string();
        let default_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "collection".to_string());
        let name = match &self.args.collection {
            Some(n) => n.clone(),
            None => self
                .ask
                .text(
                    "The collection's name",
                    Some(&default_name),
                    "--collection NAME",
                )?
                .expect("a default is given"),
        };
        let operator = self.operator()?.or_else(|| self.args.operator.clone());
        let tenant = match (&self.args.tenant, &operator) {
            (Some(t), _) => t.clone(),
            (None, Some(op)) => self
                .ask
                .text("The tenant its units belong to", Some(op), "--tenant NAME")?
                .expect("a default is given"),
            (None, None) => self
                .ask
                .text("The tenant its units belong to", None, "--tenant NAME")?
                .unwrap_or_else(|| "<the operator>".to_string()),
        };
        let Some(cfg) = cfg else {
            println!(
                "  would add collection \"{name}\" (root {root}, tenant {tenant}), as `tapectl \
                 collection add` does, and show the units its sync would register"
            );
            return Ok(());
        };
        let tenant_exists = match self.conn()? {
            Some(conn) => match crate::db::queries::get_tenant_by_name(conn, &tenant)? {
                // Item 356 Q73: a deleted tenant is not a target.
                Some(t) => {
                    crate::tenant::refuse_deleted(&t)?;
                    true
                }
                None => false,
            },
            None => false,
        };
        if !tenant_exists {
            if self.dry() {
                println!("  would add tenant \"{tenant}\", as `tapectl tenant add` does");
            } else if self.ask.confirm(
                &format!("Tenant \"{tenant}\" does not exist. Add it?"),
                true,
            )? {
                let paths = self.paths;
                let conn = self.conn()?.expect("the home exists");
                crate::tenant::add_tenant(conn, paths, &tenant, None, false)?;
                self.changed = true;
                println!("  added tenant \"{tenant}\", with a primary and a backup key pair");
            } else {
                return Err(TapectlError::Other(format!(
                    "tenant \"{tenant}\" does not exist: name another with --tenant NAME"
                )));
            }
        }
        if self.dry() && !tenant_exists {
            println!(
                "  would add collection \"{name}\" (root {root}, tenant {tenant}), as `tapectl \
                 collection add` does"
            );
            return Ok(());
        }
        let (paths, dry) = (self.paths, self.dry());
        let conn = self.conn()?.expect("a config means a home");
        crate::cli::collection::run(
            conn,
            paths,
            &cfg,
            &CollectionCommands::Add {
                name: name.clone(),
                root,
                tenant,
                unit_depth: 1,
                exclude: Vec::new(),
                archive_set: None,
                no_dotfiles: false,
            },
            crate::cli::Globals {
                dry_run: dry,
                ..crate::cli::Globals::default()
            },
        )?;
        if !dry {
            self.changed = true;
            self.register_units()?;
        } else {
            println!(
                "  would ask whether to register them (`{} collection sync`)",
                self.startup.command_word()
            );
        }
        Ok(())
    }

    /// `collection sync`, on yes.
    fn register_units(&mut self) -> Result<()> {
        if self.dry() {
            println!(
                "  would ask whether to register them (`{} collection sync`)",
                self.startup.command_word()
            );
            return Ok(());
        }
        if !self.ask.confirm("Register these units now?", true)? {
            println!(
                "  not registered: `{} collection sync` registers them",
                self.startup.command_word()
            );
            self.not_done.push("units not registered (step 6)");
            return Ok(());
        }
        let cfg = self.config()?.expect("the home exists");
        let paths = self.paths;
        let conn = self.conn()?.expect("the home exists");
        let code = crate::cli::collection::run(
            conn,
            paths,
            &cfg,
            &CollectionCommands::Sync { dry_run: false },
            crate::cli::Globals::default(),
        )?;
        self.changed = true;
        // SETUP-1 (ADR-0012 item 341): the sync's exit status is
        // `collection::Severity`'s. 1 is warnings only: the units it could
        // register are registered. 2 is an error (a unit refused for a
        // tenant or archive set the catalog does not know, a root that does
        // not read): setup fails at its end, as a failed `config check` does.
        match code {
            crate::error::EXIT_SUCCESS => {}
            crate::error::EXIT_WARNING => println!(
                "  the sync had warnings (above); `tapectl collection status` shows them again"
            ),
            _ => {
                println!(
                    "  {}: the sync failed (above), and the units it names are not registered",
                    crate::render::verdict("FAIL")
                );
                self.sync_failed = true;
            }
        }
        Ok(())
    }

    // ── 7. Backups and audit ─────────────────────────────────────────────

    fn timers(&mut self) -> Result<()> {
        header(7, "Backups and audit: user timers");
        let dir = self.facts.unit_dir.clone();
        if self.args.no_timers {
            println!(
                "  skipped (--no-timers): back the catalog up yourself after each write \
                 session, `tapectl db backup DIR`, and run `tapectl audit` now and then"
            );
            self.not_done.push("timers skipped by --no-timers (step 7)");
            return Ok(());
        }
        let default_home = self.facts.user_home.join(".tapectl");
        let archive = UnitArchive::of(self.paths, &default_home);
        if UNIT_FILES.iter().all(|f| dir.join(f).exists()) && !archive.is_served_by(&dir) {
            // One account has one pair of user timers; these run tapectl for
            // another home, so this home is neither backed up nor audited
            // (#599 9-5). Overwriting them would unmake that home's.
            println!(
                "  not done: {} and {} in {} run tapectl for another home, not {}",
                UNIT_FILES[1],
                UNIT_FILES[3],
                dir.display(),
                self.paths.home.display()
            );
            let config = match &archive.config {
                Some(config) => {
                    let config = crate::unit::shell_word(&config.display().to_string());
                    format!(" --config {config}")
                }
                None => String::new(),
            };
            println!(
                "  one account has one pair of user timers: back this home up with `tapectl \
                 --home {}{config} db backup DIR`, or move those four files away and run setup \
                 again",
                self.paths.home.display()
            );
            self.not_done
                .push("timers, which serve another home (step 7)");
            return Ok(());
        }
        if UNIT_FILES.iter().all(|f| dir.join(f).exists()) {
            self.timers_written = true;
            // ADR-0012 item 365 (Q14): the backup service an earlier setup
            // wrote, which kept every copy, keeps the newest 14; and (item
            // 349, Q41) the weekly backup timer becomes the daily one. Each
            // is replaced only when it is that setup's text byte for byte;
            // the audit units are left.
            let service = dir.join(UNIT_FILES[0]);
            let env = archive.environment();
            let new_service = std::fs::read_to_string(&service)
                .ok()
                .and_then(|old| backup_service_with_keep(&old, &env));
            let timer = dir.join(UNIT_FILES[1]);
            let weekly = std::fs::read_to_string(&timer).is_ok_and(|t| t == WEEKLY_BACKUP_TIMER);
            let mut replaced = Vec::new();
            if let Some(text) = &new_service {
                replaced.push((
                    service,
                    text.as_str(),
                    "the catalog backup kept every copy and now keeps the newest 14",
                    "the catalog backup keeps every copy and would keep the newest 14",
                ));
            }
            if weekly {
                replaced.push((
                    timer,
                    BACKUP_TIMER,
                    "the catalog backup ran weekly and now runs daily",
                    "the catalog backup runs weekly and would run daily",
                ));
            }
            if replaced.is_empty() {
                println!(
                    "  already done: {} and {} in {}",
                    UNIT_FILES[1],
                    UNIT_FILES[3],
                    dir.display()
                );
                self.timers_not_turned_on(&dir);
                return Ok(());
            }
            for (path, text, done, would) in &replaced {
                if self.dry() {
                    println!("  would replace {}: {would}", path.display());
                    continue;
                }
                std::fs::write(path, text).map_err(|e| {
                    TapectlError::Other(format!("could not write {}: {e}", path.display()))
                })?;
                self.changed = true;
                println!("  replaced {}: {done}", path.display());
            }
            if !self.dry() {
                println!("  load it:");
                if weekly {
                    println!(
                        "    systemctl --user daemon-reload && systemctl --user restart \
                         tapectl-backup.timer"
                    );
                } else {
                    println!("    systemctl --user daemon-reload");
                }
            }
            self.timers_not_turned_on(&dir);
            return Ok(());
        }
        println!(
            "  a daily copy of the catalog to another disk, and a weekly `tapectl audit`, as \
             systemd user timers that run as {}",
            self.facts.user
        );
        let default = self.facts.user_home.join("tapectl-backups");
        let answer = match &self.args.backup_dir {
            Some(d) => d.clone(),
            None => self
                .ask
                .text(
                    "Directory for the catalog backups, best on another disk",
                    Some(&default.display().to_string()),
                    "--backup-dir DIR",
                )?
                .expect("a default is given"),
        };
        let backup_dir = absolute_dir(&answer, &self.facts.user_home, "backup directory")?;
        if !backup_dir.exists() {
            if self.dry() {
                println!("  would create {}", backup_dir.display());
            } else if self.ask.confirm(
                &format!("{} does not exist. Create it?", backup_dir.display()),
                true,
            )? {
                std::fs::create_dir_all(&backup_dir).map_err(|e| {
                    TapectlError::Other(format!("could not create {}: {e}", backup_dir.display()))
                })?;
                crate::config::secure_path(&backup_dir, 0o700);
                self.changed = true;
                println!("  made {}", backup_dir.display());
            } else {
                return Err(TapectlError::Other(format!(
                    "backups: {} does not exist; create it, or give another with --backup-dir \
                     DIR (or --no-timers)",
                    backup_dir.display()
                )));
            }
        }
        if same_disk(&backup_dir, &self.paths.home) {
            println!(
                "  warning: {} is on the same disk as the home, {}: a backup on the disk that \
                 holds the original is lost with it. Point it at another disk when you can \
                 (run setup again with --backup-dir after deleting the two backup unit files).",
                backup_dir.display(),
                self.paths.home.display()
            );
        }
        let files = unit_files(&self.facts.tapectl_exe, &archive, &backup_dir);
        if self.dry() {
            for (name, _) in &files {
                println!("  would write {}", dir.join(name).display());
            }
            return Ok(());
        }
        std::fs::create_dir_all(&dir)
            .map_err(|e| TapectlError::Other(format!("could not create {}: {e}", dir.display())))?;
        for (name, text) in &files {
            let path = dir.join(name);
            std::fs::write(&path, text).map_err(|e| {
                TapectlError::Other(format!("could not write {}: {e}", path.display()))
            })?;
            println!("  wrote {}", path.display());
        }
        self.changed = true;
        self.timers_written = true;
        println!("  turn them on (setup writes the files only):");
        println!(
            "    systemctl --user daemon-reload && systemctl --user enable --now \
             tapectl-backup.timer tapectl-audit.timer"
        );
        Ok(())
    }

    /// The timers' files are there; say so when they were never turned on
    /// (P-4): `systemctl --user enable` links each into
    /// `timers.target.wants` beside them, and a timer with no link never
    /// runs.
    fn timers_not_turned_on(&mut self, dir: &Path) {
        let off: Vec<&str> = [UNIT_FILES[1], UNIT_FILES[3]]
            .into_iter()
            .filter(|t| std::fs::symlink_metadata(dir.join("timers.target.wants").join(t)).is_err())
            .collect();
        if off.is_empty() {
            return;
        }
        let names = off.join(" ");
        println!(
            "  not turned on: {}, so nothing runs {} yet. Turn on:",
            off.join(" and "),
            if off.len() == 1 { "it" } else { "them" }
        );
        println!("    systemctl --user daemon-reload && systemctl --user enable --now {names}");
        self.not_done
            .push("timers written and not turned on (step 7)");
    }

    // ── 8. Check ─────────────────────────────────────────────────────────

    fn check(&mut self) -> Result<()> {
        header(8, "Check: `tapectl config check`");
        if !self.paths.is_initialized() {
            println!("  would run `tapectl config check` on the new home");
            return Ok(());
        }
        let startup = self.startup;
        let conn = self.conn()?.expect("the home exists");
        let code = crate::cli::config::check(conn, startup, false)?;
        if code == crate::error::EXIT_SUCCESS {
            println!("  config check: {}", crate::render::verdict("ok"));
        } else {
            println!("  config check: {}", crate::render::verdict("FAIL"));
            self.check_failed = true;
        }
        Ok(())
    }

    // ── 9. Root ──────────────────────────────────────────────────────────

    fn root_block(&mut self) -> Result<()> {
        header(9, "What needs root");
        let device = self
            .config()?
            .and_then(|c| c.backends.lto.first().map(|b| b.device_tape.clone()))
            .or_else(|| self.args.device.clone());
        let group = drive_group(device.as_deref());
        let timers = !self.args.no_timers && (self.timers_written || self.dry());
        let lines = root_lines(
            &self.facts.user,
            &group,
            &self.facts.groups,
            &self.facts.path_var,
            timers,
            self.facts.linger,
        );
        if lines.is_empty() {
            println!("  nothing: this account is in the drive's group, the tools are installed");
            return Ok(());
        }
        println!("  setup never runs sudo; copy these and run them yourself:");
        println!();
        for line in &lines {
            println!("    {}", line.command);
        }
        println!();
        for line in &lines {
            println!("  {}: {}", line.topic, line.why);
        }
        Ok(())
    }

    // ── 10. Next ─────────────────────────────────────────────────────────

    fn next(&mut self) -> Result<()> {
        header(10, "Next: the first two copies");
        if !self.changed && !self.dry() {
            if self.not_done.is_empty() {
                println!("  setup: every step was already done; nothing changed");
            } else {
                println!(
                    "  setup: nothing changed; not done: {} (each is said above)",
                    self.not_done.join("; ")
                );
            }
        } else if !self.not_done.is_empty() && !self.dry() {
            println!(
                "  setup: not done: {} (each is said above)",
                self.not_done.join("; ")
            );
        }
        let cfg = self.config()?;
        let generation = cfg
            .as_ref()
            .and_then(|c| c.backends.lto.first().map(|b| b.generation.clone()))
            .or_else(|| self.args.generation.clone())
            .unwrap_or_else(|| "LTO-6".to_string());
        let prefix = label_prefix(&generation);
        let collection = cfg
            .as_ref()
            .and_then(|c| c.collections.first().map(|l| l.name.clone()))
            .or_else(|| self.args.collection.clone())
            .unwrap_or_else(|| "<COLLECTION>".to_string());
        let mut places = self.location_names()?;
        if places.is_empty() {
            places = if self.args.locations.is_empty() {
                vec!["home".to_string(), "offsite".to_string()]
            } else {
                self.args.locations.clone()
            };
        }
        let first = places.first().cloned().unwrap_or_else(|| "home".into());
        // One place is not two: copy 2 is not shelved beside copy 1 (#599 9-2).
        let second = places.get(1).cloned();
        // Review 16 CSD-4: a home named by `--home` is not the one a bare
        // `tapectl` finds, so each next command carries the flag.
        let tapectl = self.startup.command_word();
        println!("  see how the units pack into tapes:");
        println!("    {tapectl} collection plan");
        println!("  copy 1: load a blank cartridge, then");
        println!(
            "    {tapectl} collection run {collection} --label {prefix}-0001 --init \
             --full-confirm --move-to {first}"
        );
        println!("  copy 2: load the next blank cartridge, then");
        match &second {
            Some(second) => println!(
                "    {tapectl} volume write {prefix}-0002 --init --full-confirm --move-to {second}"
            ),
            None => {
                println!(
                    "    {tapectl} volume write {prefix}-0002 --init --full-confirm --move-to \
                     <SECOND-PLACE>"
                );
                println!(
                    "  only one place is recorded, \"{first}\": copy 2 belongs in a second, \
                     away from the first. Add it first: `{tapectl} location add <SECOND-PLACE>`"
                );
            }
        }
        println!("  where things stand, and the next command, at any time:");
        println!("    {tapectl} status");
        println!(
            "  a collection that does not fit one cartridge continues on the next, so copy 2 \
             also carries what copy 1 could not: more cartridges are owed, and `{tapectl} \
             status` names each"
        );
        println!();
        println!(
            "  Optional, with a spare cartridge: scripts/lto-profile.sh in the tapectl \
             repository measures this drive and gives its profile. It ERASES that cartridge \
             and takes about 4.5 hours on LTO-6. Without it, each copy's full readback \
             (--full-confirm) is the proof, and planning stays at the fill ceiling."
        );
        println!("  The Quick start: {QUICK_START_URL}");
        Ok(())
    }
}

/// Whether `a` and `b` are on one filesystem.
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| {
        p.ancestors()
            .find_map(|q| std::fs::metadata(q).ok())
            .map(|m| m.dev())
    };
    matches!((dev(a), dev(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #599 9-3: a tape node owned by group `root` is no group to join.
    #[test]
    fn the_root_block_never_says_to_join_root() {
        let empty = tempfile::TempDir::new().unwrap();
        let lines = root_lines(
            "alice",
            "root",
            &["alice".into()],
            empty.path().as_os_str(),
            false,
            true,
        );
        assert!(
            lines.iter().all(|l| !l.command.contains("usermod")),
            "{lines:?}"
        );
    }

    fn at_home(home: &str) -> UnitArchive {
        UnitArchive {
            home: Some(home.into()),
            config: None,
        }
    }

    /// The units reach the config this command used: a `[paths]` config is
    /// not in the home it places.
    #[test]
    fn units_of_an_archive_whose_config_is_elsewhere_name_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let etc = tmp.path().join("etc dir");
        std::fs::create_dir(&etc).unwrap();
        let (config, state) = (etc.join("config.toml"), tmp.path().join("state"));
        std::fs::create_dir(&state).unwrap();
        let logs = tmp.path().join("logs");
        let text = format!(
            "[paths]\nstate = \"{}\"\nlogs = \"{}\"\n",
            state.display(),
            logs.display()
        );
        std::fs::write(&config, text).unwrap();
        let given = Some(config.to_str().unwrap());
        let startup = crate::startup::resolve_from(None, given, None, None, None).unwrap();
        assert_eq!(startup.paths.home, state);
        let archive = UnitArchive::of(&startup.paths, Path::new("/home/me/.tapectl"));
        let files = unit_files(Path::new("/bin/tapectl"), &archive, Path::new("/mnt/b"));
        let line = format!("ExecStart=/bin/tapectl --config \"{}\" ", config.display());
        for (i, command) in [(0, "db backup /mnt/b --keep 14\n"), (2, "audit\n")] {
            let text = &files[i].1;
            assert!(text.contains(&format!("{line}{command}")), "{text}");
            assert!(
                text.contains(&format!("Environment=TAPECTL_HOME={}\n", state.display())),
                "{text}"
            );
        }
        // And that is the same archive.
        let home = Some(state.as_os_str());
        let again = crate::startup::resolve_from(None, given, home, None, None).unwrap();
        assert_eq!(again.paths.home, startup.paths.home);
        assert_eq!(again.paths.config_file, startup.paths.config_file);
        assert_eq!(
            (&again.paths.logs_dir, again.paths.is_split()),
            (&logs, true)
        );
        // One that places the logs alone is found by its home.
        std::fs::write(&config, format!("[paths]\nlogs = \"{}\"\n", logs.display())).unwrap();
        let beside = crate::startup::resolve_from(None, given, None, None, None).unwrap();
        let named = UnitArchive::of(&beside.paths, Path::new("/home/me/.tapectl"));
        assert_eq!(named, at_home(etc.to_str().unwrap()));
        let by_home =
            crate::startup::resolve_from(None, None, Some(etc.as_os_str()), None, None).unwrap();
        for paths in [&beside.paths, &by_home.paths] {
            assert_eq!((&paths.home, &paths.logs_dir), (&etc, &logs));
            assert_eq!(paths.is_split(), beside.paths.is_split());
        }

        // They are known as its own on the next run, and no other's.
        let dir = tmp.path().join("units");
        std::fs::create_dir(&dir).unwrap();
        for (name, text) in &files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        assert!(archive.is_served_by(&dir));
        let state = state.to_str().unwrap();
        for other in [at_home(state), UnitArchive::default()] {
            assert!(!other.is_served_by(&dir), "{other:?}");
            for (name, text) in unit_files(Path::new("/b"), &other, Path::new("/mnt/b")) {
                std::fs::write(dir.join(name), text).unwrap();
            }
            assert!(other.is_served_by(&dir), "{other:?}");
            assert!(!archive.is_served_by(&dir), "{other:?}");
            for (name, text) in &files {
                std::fs::write(dir.join(name), text).unwrap();
            }
        }
        // The one folder of old needs nothing but its home.
        let home = tmp.path().join("one");
        let given = Some(home.to_str().unwrap());
        let one = crate::startup::resolve_from(given, None, None, None, None).unwrap();
        let archive = UnitArchive::of(&one.paths, Path::new("/home/me/.tapectl"));
        assert_eq!(archive, at_home(home.to_str().unwrap()));
        assert_eq!(UnitArchive::of(&one.paths, &home), UnitArchive::default());
    }

    /// #599 9-4: a home with a space is one quoted `Environment=` assignment.
    #[test]
    fn a_home_with_a_space_is_one_quoted_environment_assignment() {
        let files = unit_files(
            Path::new("/usr/local/bin/tapectl"),
            &at_home("/home/a/My Archive"),
            Path::new("/mnt/b"),
        );
        for i in [0, 2] {
            assert!(
                files[i]
                    .1
                    .contains("Environment=\"TAPECTL_HOME=/home/a/My Archive\"\n"),
                "{}",
                files[i].1
            );
        }
    }

    #[test]
    fn names_and_prefixes_follow_the_generation() {
        assert_eq!(drive_name("LTO-6"), "lto6");
        assert_eq!(drive_name("LTO-8"), "lto8");
        assert_eq!(label_prefix("LTO-6"), "L6");
        assert_eq!(label_prefix("LTO-10"), "L10");
    }

    /// The root block names only what applies: the group when the account
    /// is not in it, the packages whose tools are missing, linger only with
    /// timers.
    #[test]
    fn the_root_block_names_only_what_applies() {
        let empty = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        for (tool, _) in TOOLS {
            stand_in(bin.path(), tool, "");
        }
        for program in AGE_PROGRAMS {
            stand_in(bin.path(), program, "echo v1.3.2");
        }
        let groups = vec!["alice".to_string(), "tape".to_string()];
        let all = root_lines("alice", "tape", &groups, bin.path().as_os_str(), true, true);
        assert!(all.is_empty(), "{all:?}");

        let lines = root_lines(
            "alice",
            "tape",
            &["alice".into()],
            empty.path().as_os_str(),
            true,
            false,
        );
        let commands: Vec<&str> = lines.iter().map(|l| l.command.as_str()).collect();
        assert_eq!(
            commands,
            [
                "sudo usermod -aG tape alice",
                "sudo apt install sg3-utils mt-st",
                age_command().as_str(),
                "sudo loginctl enable-linger alice",
            ]
        );
        let no_timers = root_lines(
            "alice",
            "tape",
            &groups,
            empty.path().as_os_str(),
            false,
            false,
        );
        assert!(no_timers.iter().all(|l| !l.command.contains("linger")));
    }

    /// An executable `name` in `dir` that runs `body` (a shell script).
    fn stand_in(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The age line's command, built here from the pins by hand.
    fn age_command() -> String {
        let pins = crate::crypto::heir_age::HEIR_AGE;
        let tarball = "age-v1.3.2-linux-amd64.tar.gz";
        assert!(pins.tarball_url.ends_with(tarball), "{}", pins.tarball_url);
        format!(
            "curl -fsSLO {} && echo '{}  {tarball}' | sha256sum -c - && tar -xzf {tarball} && \
             sudo install -m 0755 age/age age/age-keygen /usr/local/bin/",
            pins.tarball_url, pins.tarball_sha256
        )
    }

    /// A PATH holding the other tools, and `age` and `age-keygen` as given:
    /// `None` leaves the program out, `Some(body)` is its script.
    fn age_path(age: Option<&str>, keygen: Option<&str>) -> tempfile::TempDir {
        let bin = tempfile::TempDir::new().unwrap();
        for (tool, _) in TOOLS {
            stand_in(bin.path(), tool, "");
        }
        for (program, body) in [("age", age), ("age-keygen", keygen)] {
            if let Some(body) = body {
                stand_in(bin.path(), program, body);
            }
        }
        bin
    }

    /// Item 336, plan step 10: the root block's age line for that PATH.
    fn age_root_line(bin: &tempfile::TempDir) -> Option<RootLine> {
        let groups = vec!["alice".to_string(), "tape".to_string()];
        let lines = root_lines(
            "alice",
            "tape",
            &groups,
            bin.path().as_os_str(),
            false,
            true,
        );
        assert!(
            lines.iter().all(|l| l.topic == "age"),
            "only the age line can apply: {lines:?}"
        );
        lines.into_iter().next()
    }

    #[test]
    fn age_versions_are_read_as_first_run_and_restore_read_them() {
        assert_eq!(age_version("v1.3.2"), Some((1, 3)));
        assert_eq!(age_version("1.3.2"), Some((1, 3)));
        assert_eq!(age_version("v1.2.1"), Some((1, 2)));
        assert_eq!(age_version("v1.3.0-rc.1 extra"), Some((1, 3)));
        assert_eq!(age_version("v10.0.0"), Some((10, 0)));
        assert_eq!(age_version("(devel)"), None);
        assert_eq!(age_version(""), None);
        assert_eq!(age_version("age"), None);
        assert_eq!(age_version("v1"), None);
        assert_eq!(age_version("v.3"), None);
    }

    /// Both programs at 1.3 or later, `v`-prefixed or not: no age line.
    #[test]
    fn age_and_age_keygen_at_1_3_or_later_need_nothing() {
        let bin = age_path(Some("echo v1.3.2"), Some("echo 1.4.0"));
        assert_eq!(age_root_line(&bin), None);
    }

    /// Debian 13's and Ubuntu 26.04's age, 1.2.1: refused, naming the
    /// version and the path found, with the pinned release's URL and sha256
    /// and never `apt install age`.
    #[test]
    fn age_1_2_1_is_refused_naming_its_version_and_path() {
        let bin = age_path(Some("echo v1.2.1"), Some("echo v1.3.2"));
        let line = age_root_line(&bin).expect("an age line");
        assert_eq!(line.command, age_command());
        let age = bin.path().join("age");
        assert!(
            line.why.starts_with(&format!(
                "found: age v1.2.1 at {}, older than 1.3.",
                age.display()
            )),
            "{}",
            line.why
        );
        let pins = crate::crypto::heir_age::HEIR_AGE;
        for needle in [
            pins.tarball_url,
            pins.tarball_sha256,
            "scripts/first-run.sh step 2",
            "/usr/local/bin",
            "Not `apt install age`",
        ] {
            assert!(line.why.contains(needle), "{needle}: {}", line.why);
        }
        assert!(!line.command.contains("apt"), "{}", line.command);
        assert!(!line.why.contains("age-keygen v1.3.2"), "{}", line.why);
    }

    /// No `age` at all: refused.
    #[test]
    fn an_absent_age_is_refused() {
        let bin = age_path(None, Some("echo v1.3.2"));
        let line = age_root_line(&bin).expect("an age line");
        assert!(
            line.why.starts_with("found: age is not on PATH."),
            "{}",
            line.why
        );
    }

    /// `age` new enough but no `age-keygen`: refused, naming age-keygen.
    #[test]
    fn an_absent_age_keygen_is_refused() {
        let bin = age_path(Some("echo v1.3.2"), None);
        let line = age_root_line(&bin).expect("an age line");
        assert!(
            line.why.starts_with("found: age-keygen is not on PATH."),
            "{}",
            line.why
        );
    }

    /// A version setup cannot read (a build from source says `(devel)`):
    /// refused, and the text says it counts as too old.
    #[test]
    fn an_unreadable_age_version_is_refused() {
        let bin = age_path(Some("echo '(devel)'"), Some("echo v1.3.2"));
        let line = age_root_line(&bin).expect("an age line");
        let age = bin.path().join("age");
        assert!(
            line.why.starts_with(&format!(
                "found: age at {} gives a version setup cannot read ('(devel)'), which setup \
                 counts as older than 1.3.",
                age.display()
            )),
            "{}",
            line.why
        );
        assert!(
            line.why
                .contains("A version setup cannot read counts as too old"),
            "{}",
            line.why
        );
        // Silent too: an age that prints nothing.
        let bin = age_path(Some("exit 0"), Some("echo v1.3.2"));
        let line = age_root_line(&bin).expect("an age line");
        assert!(line.why.contains("cannot read ('')"), "{}", line.why);
    }

    /// Both wrong: both named, age first.
    #[test]
    fn both_programs_wrong_are_both_named() {
        let bin = age_path(Some("echo v1.2.1"), Some("echo v1.2.1"));
        let line = age_root_line(&bin).expect("an age line");
        let found = line.why.split(". ").next().unwrap();
        assert_eq!(
            found,
            format!(
                "found: age v1.2.1 at {}, older than 1.3; age-keygen v1.2.1 at {}, older than 1.3",
                bin.path().join("age").display(),
                bin.path().join("age-keygen").display()
            )
        );
    }

    /// The unit files run this tapectl, the backup into the directory given,
    /// with TAPECTL_HOME only for a home that is not the default.
    #[test]
    fn the_unit_files_run_tapectl_as_the_user() {
        let files = unit_files(
            Path::new("/usr/local/bin/tapectl"),
            &UnitArchive::default(),
            Path::new("/mnt/b"),
        );
        let names: Vec<&str> = files.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, UNIT_FILES);
        // ADR-0012 item 365 (Q14): the daily copy keeps the newest 14.
        assert!(files[0]
            .1
            .contains("ExecStart=/usr/local/bin/tapectl db backup /mnt/b --keep 14\n"));
        assert!(files[2]
            .1
            .contains("ExecStart=/usr/local/bin/tapectl audit\n"));
        assert!(files[2].1.contains("SuccessExitStatus=1 75\n"));
        for (_, text) in &files {
            assert!(!text.contains("User="), "{text}");
            assert!(!text.contains("TAPECTL_HOME"), "{text}");
        }
        let elsewhere = unit_files(
            Path::new("/opt/my tools/tapectl"),
            &at_home("/srv/archive"),
            Path::new("/mnt/b"),
        );
        assert!(elsewhere[0]
            .1
            .contains("Environment=TAPECTL_HOME=/srv/archive\n"));
        assert!(elsewhere[0]
            .1
            .contains("ExecStart=\"/opt/my tools/tapectl\" db backup"));
    }

    /// Review 15 #22 (G5-5): at the drive prompt a number out of range, a
    /// zero and a relative path are asked again, never written as the
    /// drive's path; a number in range picks that drive, and an absolute
    /// path that does not exist is taken (a drive may be added before it
    /// is attached).
    #[test]
    fn a_drive_answer_out_of_range_or_relative_is_asked_again() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let startup =
            crate::startup::resolve_from(Some(home.to_str().unwrap()), None, None, None, None)
                .unwrap();
        let args = SetupArgs::default();
        let facts = Facts {
            user: "friend".into(),
            euid: 1000,
            user_home: tmp.path().to_path_buf(),
            groups: vec!["friend".into()],
            path_var: std::ffi::OsString::new(),
            unit_dir: tmp.path().join("units"),
            by_id_dir: tmp.path().join("by-id"),
            tapectl_exe: PathBuf::from("/usr/local/bin/tapectl"),
            stdin_is_terminal: true,
            linger: false,
        };
        let drive = |name: &str| FoundDrive {
            by_id: PathBuf::from(format!("/dev/tape/by-id/{name}-nst")),
            node: None,
            model: None,
            generation: None,
        };
        let two = [drive("a"), drive("b")];
        let choose = |answers: &str, drives: &[FoundDrive]| -> String {
            let mut input = std::io::Cursor::new(answers.as_bytes().to_vec());
            let mut setup = Setup {
                escrow_key: None,
                startup: &startup,
                paths: &startup.paths,
                args: &args,
                mode: Mode::Ask,
                facts: &facts,
                ask: Ask {
                    mode: Mode::Ask,
                    input: &mut input,
                },
                stderr_is_terminal: true,
                conn: None,
                changed: false,
                check_failed: false,
                sync_failed: false,
                timers_written: false,
                not_done: Vec::new(),
            };
            setup.choose_drive(drives).unwrap()
        };
        assert_eq!(
            choose("3\n0\nnst0\n2\n", &two),
            "/dev/tape/by-id/b-nst",
            "3 of two, 0 and a relative path are asked again"
        );
        assert_eq!(choose("1\n", &two), "/dev/tape/by-id/a-nst");
        assert_eq!(
            choose("/dev/tape/by-id/not-yet-nst\n", &two),
            "/dev/tape/by-id/not-yet-nst",
            "an absolute path is taken, attached or not"
        );
        assert_eq!(
            choose("nst0\n/dev/tape/by-id/c-nst\n", &[]),
            "/dev/tape/by-id/c-nst",
            "no drive listed: a relative path is asked again"
        );
        assert_eq!(
            choose("n\n3\n/dev/tape/by-id/d-nst\n", &two[..1]),
            "/dev/tape/by-id/d-nst",
            "one drive declined: a relative answer is asked again"
        );
    }

    /// Stdin a line at a time, noting before each whether the mark was
    /// there: what a crash at that question would leave.
    struct Typed<'a> {
        lines: std::slice::Iter<'a, &'static str>,
        mark: PathBuf,
        seen: &'a std::cell::RefCell<Vec<bool>>,
    }

    impl std::io::Read for Typed<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.seen.borrow_mut().push(self.mark.exists());
            let Some(line) = self.lines.next() else {
                return Ok(0);
            };
            buf[..line.len()].copy_from_slice(line.as_bytes());
            Ok(line.len())
        }
    }

    /// A home of an account's own, as step 1 leaves it.
    struct EscrowHome {
        tmp: tempfile::TempDir,
        startup: Startup,
        stderr_is_terminal: bool,
        seen: std::cell::RefCell<Vec<bool>>,
    }

    impl EscrowHome {
        fn new() -> EscrowHome {
            let tmp = tempfile::TempDir::new().unwrap();
            let home = tmp.path().join("home");
            let startup =
                crate::startup::resolve_from(Some(home.to_str().unwrap()), None, None, None, None)
                    .unwrap();
            make_home(&startup.paths, true).unwrap();
            EscrowHome {
                tmp,
                startup,
                stderr_is_terminal: true,
                seen: Default::default(),
            }
        }

        fn mark(&self) -> PathBuf {
            system::state::escrow_mark_file(&self.startup.paths.home)
        }

        /// What `setup` does about the escrow: the question an earlier run
        /// left, then step 4; and before both, another key than it has.
        fn setup(&self, mode: Mode, args: SetupArgs, lines: &[&'static str]) -> Result<()> {
            let args = SetupArgs {
                operator: Some("friend".into()),
                ..args
            };
            let facts = Facts {
                user: "friend".into(),
                euid: 1000,
                user_home: self.tmp.path().to_path_buf(),
                groups: vec!["friend".into()],
                path_var: std::ffi::OsString::new(),
                unit_dir: self.tmp.path().join("units"),
                by_id_dir: self.tmp.path().join("by-id"),
                tapectl_exe: PathBuf::from("/usr/local/bin/tapectl"),
                stdin_is_terminal: true,
                linger: false,
            };
            self.seen.borrow_mut().clear();
            let mut input = std::io::BufReader::new(Typed {
                lines: lines.iter(),
                mark: self.mark(),
                seen: &self.seen,
            });
            let mut setup = Setup {
                escrow_key: args.escrow_public_key.clone(),
                startup: &self.startup,
                paths: &self.startup.paths,
                args: &args,
                mode,
                facts: &facts,
                ask: Ask {
                    mode,
                    input: &mut input,
                },
                stderr_is_terminal: self.stderr_is_terminal,
                conn: None,
                changed: false,
                check_failed: false,
                sync_failed: false,
                timers_written: false,
                not_done: Vec::new(),
            };
            setup.refuse_another_escrow_key()?;
            setup.escrow_shown_earlier()?;
            setup.keys()
        }

        fn has_escrow(&self) -> bool {
            let conn = crate::db::open(&self.startup.paths.db_file).unwrap();
            crate::db::queries::escrow_key_exists(&conn).unwrap()
        }
    }

    fn mint() -> SetupArgs {
        SetupArgs {
            mint_escrow: true,
            ..SetupArgs::default()
        }
    }

    /// 2.6.0 T3.4: the mark is there from before the secret is shown until
    /// `written` is typed, and a run that ends in between is asked again.
    #[test]
    fn a_minted_escrow_is_marked_until_the_word_is_typed() {
        let home = EscrowHome::new();
        home.setup(
            Mode::Ask,
            SetupArgs::default(),
            &["y\n", "yes\n", "Written\n"],
        )
        .unwrap();
        assert_eq!(
            *home.seen.borrow(),
            [false, true, true],
            "the mint question, then the word twice"
        );
        assert!(!home.mark().exists() && home.has_escrow());

        // The terminal goes away at the word. The flag answers the mint
        // question, not that one.
        let home = EscrowHome::new();
        let error = home.setup(Mode::Ask, mint(), &[]).unwrap_err();
        assert!(error.to_string().contains("run `tapectl setup` again"));
        assert!(home.mark().exists() && home.has_escrow());
        // --yes cannot answer, and a dry run changes nothing.
        let error = home.setup(Mode::Yes, mint(), &[]).unwrap_err();
        assert!(error.to_string().contains("without --yes"), "{error}");
        home.setup(Mode::DryRun, mint(), &[]).unwrap();
        assert!(home.mark().exists());
        home.setup(Mode::Ask, SetupArgs::default(), &["written\n"])
            .unwrap();
        assert!(!home.mark().exists());
    }

    /// `tapectl setup 2>&1 | tee setup.txt`: the questions work, and the
    /// secret would be in the file.
    #[test]
    fn nothing_is_minted_into_a_file_or_a_pipe() {
        let mut home = EscrowHome::new();
        home.stderr_is_terminal = false;
        for (args, typed) in [(mint(), &[][..]), (SetupArgs::default(), &["y\n"][..])] {
            let error = home.setup(Mode::Ask, args, typed).unwrap_err();
            assert!(error.to_string().contains("2>&1 | tee"), "{error}");
            assert!(!home.mark().exists() && !home.has_escrow());
        }
        // The way out, and a run that was told to go on.
        home.stderr_is_terminal = true;
        home.setup(Mode::Ask, mint(), &["written\n"]).unwrap();
        assert!(home.has_escrow());
        let mut home = EscrowHome::new();
        home.stderr_is_terminal = false;
        home.setup(Mode::Yes, mint(), &[]).unwrap();
        assert!(home.has_escrow());
    }

    #[test]
    fn yes_and_mint_escrow_leaves_no_mark() {
        let home = EscrowHome::new();
        home.setup(Mode::Yes, mint(), &[]).unwrap();
        assert!(home.seen.borrow().is_empty(), "nothing was asked");
        assert!(!home.mark().exists() && home.has_escrow());
    }

    /// Another escrow key than the archive's is refused in every mode, with
    /// both named; the archive's own is no change. The way out works.
    #[test]
    fn another_escrow_key_than_the_archives_is_refused() {
        use crate::crypto::escrow_kit::fingerprint;
        let key = || crate::crypto::keys::generate_keypair().public_key;
        let adopt = |key: &str| SetupArgs {
            escrow_public_key: Some(key.to_string()),
            ..SetupArgs::default()
        };
        let home = EscrowHome::new();
        let (first, other) = (key(), key());
        for _ in 0..2 {
            home.setup(Mode::Yes, adopt(&first), &[]).unwrap();
        }
        let registered = || {
            let conn = crate::db::open(&home.startup.paths.db_file).unwrap();
            crate::db::queries::escrow_public_key(&conn).unwrap()
        };
        let mut error = String::new();
        for mode in [Mode::Yes, Mode::Ask, Mode::DryRun] {
            error = home
                .setup(mode, adopt(&other), &[])
                .unwrap_err()
                .to_string();
            for named in [&fingerprint(&first), &fingerprint(&other)] {
                assert!(error.contains(named), "{error}");
            }
            assert!(error.contains("run `tapectl setup` again"), "{error}");
            assert_eq!(registered().as_ref(), Some(&first));
        }
        let command = error.split('`').find(|part| part.starts_with("sh -c "));
        let aside = std::process::Command::new("sh")
            .args(["-c", command.expect("the command")])
            .status();
        assert!(aside.unwrap().success());
        make_home(&home.startup.paths, true).unwrap();
        home.setup(Mode::Yes, adopt(&other), &[]).unwrap();
        assert_eq!(registered(), Some(other));
    }

    #[test]
    fn a_mark_with_no_escrow_identity_is_taken_away() {
        let home = EscrowHome::new();
        std::fs::write(home.mark(), "").unwrap();
        home.setup(Mode::Ask, SetupArgs::default(), &["n\n", "n\n"])
            .unwrap();
        assert!(!home.mark().exists() && !home.has_escrow());
    }

    /// The way out that is printed works: the archive is set aside whole,
    /// with nothing deleted, and setup then makes another in its place.
    #[test]
    fn an_archive_whose_secret_is_on_no_paper_can_be_set_aside() {
        let home = EscrowHome::new();
        let error = home
            .setup(Mode::Ask, mint(), &["no\n", "\n", "n\n", "n\n", "n\n"])
            .unwrap_err()
            .to_string();
        assert!(home.mark().exists());
        assert!(error.contains("no tape is lost"), "{error}");
        let command = error
            .split('`')
            .find(|part| part.starts_with("sh -c "))
            .expect("the command");
        let status = std::process::Command::new("sh")
            .args(["-c", command])
            .status()
            .unwrap();
        assert!(status.success(), "{command}");
        let paths = &home.startup.paths;
        assert!(!home.mark().exists() && !paths.db_file.exists() && !paths.keys_dir.exists());
        let aside = std::fs::read_dir(&paths.home)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.display().to_string().contains("set-aside-"))
            .expect("the folder");
        for kept in [
            "tapectl.db",
            "keys/friend-primary.age.key",
            "escrow-not-confirmed",
        ] {
            assert!(aside.join(kept).exists(), "{kept} in {}", aside.display());
        }
        make_home(paths, true).unwrap();
        home.setup(Mode::Ask, mint(), &["written\n"]).unwrap();
        assert!(home.has_escrow() && !home.mark().exists());
    }

    /// ADR-0012 item 365 (Q22, review 15 G5-4): asked, Enter at the
    /// escrow question means no, after "Paper ready?"; Enter again at the
    /// adopt question leaves the identity for a later run, minted by nothing.
    #[test]
    fn enter_at_the_escrow_question_mints_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let startup =
            crate::startup::resolve_from(Some(home.to_str().unwrap()), None, None, None, None)
                .unwrap();
        let args = SetupArgs::default();
        let facts = Facts {
            user: "friend".into(),
            euid: 1000,
            user_home: tmp.path().to_path_buf(),
            groups: vec!["friend".into()],
            path_var: std::ffi::OsString::new(),
            unit_dir: tmp.path().join("units"),
            by_id_dir: tmp.path().join("by-id"),
            tapectl_exe: PathBuf::from("/usr/local/bin/tapectl"),
            stdin_is_terminal: true,
            linger: false,
        };
        let choose = |answers: &str| -> EscrowChoice {
            let mut input = std::io::Cursor::new(answers.as_bytes().to_vec());
            let mut setup = Setup {
                escrow_key: None,
                startup: &startup,
                paths: &startup.paths,
                args: &args,
                mode: Mode::Ask,
                facts: &facts,
                ask: Ask {
                    mode: Mode::Ask,
                    input: &mut input,
                },
                stderr_is_terminal: true,
                conn: None,
                changed: false,
                check_failed: false,
                sync_failed: false,
                timers_written: false,
                not_done: Vec::new(),
            };
            setup.ask_escrow().unwrap()
        };
        assert_eq!(choose("\n\n"), EscrowChoice::NotNow, "Enter, Enter");
        assert_eq!(choose("n\nn\n"), EscrowChoice::NotNow);
        assert_eq!(choose("y\n"), EscrowChoice::Mint, "typed y");
        assert_eq!(
            choose("\ny\n/some/escrow.pub\n"),
            EscrowChoice::Adopt("/some/escrow.pub".into())
        );
    }

    #[test]
    fn a_relative_answer_is_refused_and_tilde_is_the_home() {
        let home = Path::new("/home/alice");
        assert_eq!(
            absolute_dir("~/staging", home, "x").unwrap(),
            Path::new("/home/alice/staging")
        );
        assert!(absolute_dir("staging", home, "x").is_err());
    }
}
