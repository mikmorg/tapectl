//! `tapectl setup`: the guided first run for one person, one drive, their own
//! account (ADR-0012 items 227, 229, 231), whose steps are `crate::setup`; and
//! `tapectl setup --system`, a host with a service user (2.6.0,
//! `docs/design/v2.6-install-plan.md` 5.3), whose steps are
//! `crate::setup::system`. This module is their command line, and that of the
//! hidden `setup-service`, the service user's half of the second.

use std::io::Read;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

use crate::cli::rehearse::ServiceCommand;
use crate::cli::Globals;
use crate::setup::system::answers::SystemFlags;
use crate::setup::system::host::SudoHost;
use crate::setup::system::places::SystemPlaces;
use crate::setup::system::service::{self, NewDrive};
use crate::setup::system::transcript::Transcript;
use crate::setup::system::{self, Invocation};
use crate::setup::{Facts, Mode};
use crate::startup::HomeSource;

/// The end of the long help of `setup`: examples and the exit codes.
pub const SETUP_AFTER_LONG_HELP: &str = "\
EXAMPLES:
  Answer the questions one at a time (Enter takes the default in brackets):
    tapectl setup

  Take every default, naming what has none:
    tapectl setup --yes --staging /srv/staging --device /dev/tape/by-id/<DRIVE>-nst \\
        --collection-root /media/photos --mint-escrow

  See what each step would do, and change nothing:
    tapectl setup --dry-run

  A host with a service user (the tapectl package is installed):
    tapectl setup --system

Exit status: 0 = setup ran to its end: each step is done, was already done, or
says why it was not (skipped, or not registered; a second run on a finished home
changes nothing); 2 = a step was refused or failed: what was done before it stays
done, and running setup again finishes the rest.";

/// `tapectl setup`'s answers: every question has its flag. The global
/// `--yes` takes every default, and the global `--dry-run` previews.
#[derive(Args, Debug, Clone, Default)]
pub struct SetupArgs {
    /// Set up this host's one system archive, with a service user
    ///
    /// For a host the tapectl package is installed on. The flags that say
    /// "with --system" need it.
    #[arg(long)]
    pub system: bool,

    /// Directory for staged slices: ideally a big disk that is not the source
    ///
    /// Created when it does not exist (setup asks first). Default: the
    /// staging directory config.toml already names, `<home>/staging` in a new
    /// home. With --system: `<state>/staging`.
    #[arg(long, value_name = "DIR")]
    pub staging: Option<String>,

    /// The tape drive's node, preferably its /dev/tape/by-id/…-nst link
    ///
    /// Default: the one drive under /dev/tape/by-id/; with several, setup asks
    /// which. A /dev/nstN is written as the by-id link that names it, when
    /// one does. Only the drive's identity is read (from the kernel's
    /// records); the tape is never opened.
    #[arg(long, value_name = "PATH")]
    pub device: Option<String>,

    /// The generation the drive writes, e.g. LTO-6 (default: its model's)
    ///
    /// As for `drive add`: needed when the drive is not attached now or its
    /// model is not one tapectl knows.
    #[arg(long, value_name = "GEN")]
    pub generation: Option<String>,

    /// The operator's name (default: this account's login name)
    #[arg(long, value_name = "NAME")]
    pub operator: Option<String>,

    /// Adopt this escrow public key instead of minting a new escrow identity
    ///
    /// An age1pq1… literal, or a path to a .pub file, as for `init
    /// --escrow-public-key`. Left out, setup asks whether to mint one; under
    /// --yes it mints one only with --mint-escrow, and refuses otherwise.
    #[arg(long, value_name = "KEY_OR_FILE")]
    pub escrow_public_key: Option<String>,

    /// Mint a new escrow identity; under --yes, setup mints one only with this
    ///
    /// The escrow identity is permanent: no command replaces it (ADR-0005),
    /// so an unattended run never mints one unasked (ADR-0012 item 320, as
    /// `first-run.sh --auto --mint-escrow`, item 188). Minted as `init` does:
    /// its secret is printed once on stderr (terminal or not), to copy onto
    /// paper, and stored nowhere. Interactively it answers the question.
    #[arg(long, conflicts_with = "escrow_public_key")]
    pub mint_escrow: bool,

    /// A place cartridges are kept; give it twice (default: home, offsite)
    #[arg(long = "location", value_name = "NAME")]
    pub locations: Vec<String>,

    /// The folder whose subfolders are the units, e.g. /media/photos
    ///
    /// The first collection's root. It has no default: under --yes, setup
    /// refuses without it.
    #[arg(long, value_name = "DIR")]
    pub collection_root: Option<String>,

    /// The first collection's name (default: its folder's name)
    #[arg(long, value_name = "NAME")]
    pub collection: Option<String>,

    /// The tenant the collection's units belong to (default: the operator)
    ///
    /// Added when it does not exist.
    #[arg(long, value_name = "NAME")]
    pub tenant: Option<String>,

    /// Directory for the daily catalog backup, best on another disk
    ///
    /// Default: ~/tapectl-backups (setup warns when it is on the home's disk).
    /// With --system: /var/backups/tapectl.
    #[arg(long, value_name = "DIR")]
    pub backup_dir: Option<String>,

    /// Set up no timers for the scheduled jobs (backup, audit)
    ///
    /// No systemd user timers are written; with --system, the package's three
    /// timers (backup, audit, drive poll) are not turned on.
    #[arg(long)]
    pub no_timers: bool,

    #[command(flatten)]
    pub system_only: SystemOnlyArgs,
}

/// The flags of `setup --system` alone. Each is refused by name without
/// `--system` ([`SetupFlagError::NeedsSystem`]).
///
/// All are text here, the numbers too: clap repeats a value it refuses, and a
/// secret key pasted at the wrong flag must be in no output (the guarantees
/// ledger's G5).
#[derive(Args, Debug, Clone, Default)]
#[command(next_help_heading = "With --system")]
pub struct SystemOnlyArgs {
    /// Read the answers from this TOML file, or `none` for no file
    ///
    /// Each key is a flag's long name; a flag given beside it wins. The
    /// host records the file, and a later run must name one again, or `none`.
    /// A file cannot answer --mint-escrow, --no-escrow or --rehearse-serial.
    #[arg(long, value_name = "FILE")]
    pub answers: Option<String>,

    /// The login to put in the group tapectl-ops (default: yours)
    #[arg(long, value_name = "NAME")]
    pub operator_login: Option<String>,

    /// Folder for the catalog and the keys (default: /var/lib/tapectl)
    ///
    /// The folder above it must be there: a missing one may be a filesystem
    /// that is not mounted.
    #[arg(long, value_name = "DIR")]
    pub state: Option<String>,

    /// Folder for the session logs (default: /var/log/tapectl)
    #[arg(long, value_name = "DIR")]
    pub logs: Option<String>,

    /// Let operators run tapectl as the service user without a password
    ///
    /// It installs /etc/sudoers.d/tapectl-ops: the members of tapectl-ops may
    /// run /usr/bin/tapectl as the service user, and nothing as root. So a
    /// verify after a days-long write does not wait at a password prompt.
    #[arg(long, conflicts_with = "no_operator_sudo")]
    pub operator_sudo: bool,

    /// Operators type their password for each tapectl-op command
    #[arg(long)]
    pub no_operator_sudo: bool,

    /// Adopt DIR/<name>.key for the operator and each tenant, minting none
    #[arg(long, value_name = "DIR")]
    pub adopt_keys_from: Option<String>,

    /// Nice value of tape commands (default: -10; "" never raises them)
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub tape_nice: Option<String>,

    /// ionice arguments of tape commands (default: "-c2 -n0")
    #[arg(long, value_name = "ARGS", allow_hyphen_values = true)]
    pub tape_ionice: Option<String>,

    /// The drive's measured room past its early warning, e.g. 99008M
    ///
    /// As `drive add --post-warning-bytes` takes it. A value the drive has
    /// already is never replaced.
    #[arg(long, value_name = "SIZE")]
    pub post_warning_bytes: Option<String>,

    /// How many units are staged at once ([staging] jobs)
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub staging_jobs: Option<String>,

    /// Days after which a tape is due a verify
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub verify_interval_days: Option<String>,

    /// A program that must not run beside a tape write; repeat for more
    #[arg(long, value_name = "NAME")]
    pub contender_process: Vec<String>,

    /// The GNU tar tapectl writes with (default: tar on the PATH)
    #[arg(long, value_name = "PATH")]
    pub tar: Option<String>,

    /// Folder for the Heir Kit's files (default: /var/cache/tapectl/heir-kit)
    #[arg(long, value_name = "DIR")]
    pub kit_out: Option<String>,

    /// Rehearse on the test cartridge with this serial, which is ERASED
    ///
    /// The medium serial of the cartridge in the drive. Under --yes the
    /// rehearsal runs only with this.
    #[arg(long, value_name = "SERIAL")]
    pub rehearse_serial: Option<String>,

    /// The rehearsal's folder (default: /var/cache/tapectl/rehearsal)
    #[arg(long, value_name = "DIR")]
    pub rehearse_work: Option<String>,

    /// How many daily catalog copies are kept (default: 14)
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub backup_keep: Option<String>,

    /// Make the archive with no escrow key
    ///
    /// Nothing is staged or written until one is registered (`key import
    /// --escrow`, `key generate --escrow`).
    #[arg(long, conflicts_with_all = ["escrow_public_key", "mint_escrow"])]
    pub no_escrow: bool,

    /// Stop after this step, by name, and say what is next
    ///
    /// For a host being recovered: stop before the tenants and locations are
    /// made, and bring them back with `db import` or `catalog rebuild`.
    #[arg(long, value_name = "STEP")]
    pub through: Option<String>,
}

/// A command line `setup` refuses before anything is read or made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetupFlagError {
    /// A flag of the system mode without `--system`.
    #[error(
        "{flag} is for `tapectl setup --system`, the setup of a host with a service user: add \
         --system, or leave {flag} out"
    )]
    NeedsSystem {
        /// The flag, as typed.
        flag: &'static str,
    },

    /// A flag that takes a number was given something else. What was given
    /// is not repeated: it may be a secret pasted at the wrong flag.
    #[error("{flag} takes a whole number, such as 14")]
    NotANumber {
        /// The flag, as typed.
        flag: &'static str,
    },

    /// `--json` with `--system`.
    #[error(
        "`tapectl setup --system` asks questions and talks to a person; it has no --json form: \
         drop --json"
    )]
    NoJson,
}

impl SystemOnlyArgs {
    /// The first of these flags that was given, by its name.
    fn first_given(&self) -> Option<&'static str> {
        // Named one by one: a new flag must be put here to compile.
        let SystemOnlyArgs {
            answers,
            operator_login,
            state,
            logs,
            operator_sudo,
            no_operator_sudo,
            adopt_keys_from,
            tape_nice,
            tape_ionice,
            post_warning_bytes,
            staging_jobs,
            verify_interval_days,
            contender_process,
            tar,
            kit_out,
            rehearse_serial,
            rehearse_work,
            backup_keep,
            no_escrow,
            through,
        } = self;
        [
            ("--answers", answers.is_some()),
            ("--operator-login", operator_login.is_some()),
            ("--state", state.is_some()),
            ("--logs", logs.is_some()),
            ("--operator-sudo", *operator_sudo),
            ("--no-operator-sudo", *no_operator_sudo),
            ("--adopt-keys-from", adopt_keys_from.is_some()),
            ("--tape-nice", tape_nice.is_some()),
            ("--tape-ionice", tape_ionice.is_some()),
            ("--post-warning-bytes", post_warning_bytes.is_some()),
            ("--staging-jobs", staging_jobs.is_some()),
            ("--verify-interval-days", verify_interval_days.is_some()),
            ("--contender-process", !contender_process.is_empty()),
            ("--tar", tar.is_some()),
            ("--kit-out", kit_out.is_some()),
            ("--rehearse-serial", rehearse_serial.is_some()),
            ("--rehearse-work", rehearse_work.is_some()),
            ("--backup-keep", backup_keep.is_some()),
            ("--no-escrow", *no_escrow),
            ("--through", through.is_some()),
        ]
        .into_iter()
        .find_map(|(flag, given)| given.then_some(flag))
    }
}

impl SetupArgs {
    /// The answers the command line gave `setup --system`. Every flag of the
    /// single-user setup has a meaning there and is carried over. Both
    /// structs are taken apart field by field, so a new flag of either has to
    /// be put here to compile.
    pub fn system_flags(&self) -> std::result::Result<SystemFlags, SetupFlagError> {
        let SetupArgs {
            system: _,
            staging,
            device,
            generation,
            operator,
            escrow_public_key,
            mint_escrow,
            locations,
            collection_root,
            collection,
            tenant,
            backup_dir,
            no_timers,
            system_only,
        } = self.clone();
        let SystemOnlyArgs {
            answers,
            operator_login,
            state,
            logs,
            operator_sudo,
            no_operator_sudo,
            adopt_keys_from,
            tape_nice,
            tape_ionice,
            post_warning_bytes,
            staging_jobs,
            verify_interval_days,
            contender_process,
            tar,
            kit_out,
            rehearse_serial,
            rehearse_work,
            backup_keep,
            no_escrow,
            through,
        } = system_only;
        let number = |flag: &'static str, given: Option<String>| {
            given
                .map(|text| text.trim().parse::<i64>())
                .transpose()
                .map_err(|_| SetupFlagError::NotANumber { flag })
        };
        Ok(SystemFlags {
            answers,
            operator_login,
            state,
            logs,
            operator_sudo: match (operator_sudo, no_operator_sudo) {
                (true, _) => Some(true),
                (false, true) => Some(false),
                (false, false) => None,
            },
            adopt_keys_from,
            tape_nice,
            tape_ionice,
            post_warning_bytes,
            staging_jobs: number("--staging-jobs", staging_jobs)?,
            verify_interval_days: number("--verify-interval-days", verify_interval_days)?,
            contender_process,
            tar,
            kit_out,
            rehearse_serial,
            rehearse_work,
            backup_keep: number("--backup-keep", backup_keep)?,
            no_escrow,
            through,
            staging,
            device,
            generation,
            operator,
            escrow_public_key,
            mint_escrow,
            location: locations,
            collection_root,
            collection,
            tenant,
            backup_dir,
            no_timers,
        })
    }

    /// Refuse a flag of the other mode, and `--json` under `--system`.
    pub fn check_mode(&self, json: bool) -> std::result::Result<(), SetupFlagError> {
        if self.system {
            return if json {
                Err(SetupFlagError::NoJson)
            } else {
                Ok(())
            };
        }
        match self.system_only.first_given() {
            Some(flag) => Err(SetupFlagError::NeedsSystem { flag }),
            None => Ok(()),
        }
    }
}

/// Run `tapectl setup` for `startup`'s home.
pub fn run(
    startup: &crate::startup::Startup,
    args: &SetupArgs,
    globals: Globals,
) -> anyhow::Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    args.check_mode(json_output)?;
    crate::setup::run(
        startup,
        args,
        json_output,
        Mode::choose(dry_run, assume_yes),
        &Facts::from_env(),
        &mut std::io::stdin().lock(),
    )?;
    Ok(())
}

/// Run `tapectl setup --system`. `named` is what on the command line or in
/// the environment names an archive ([`crate::startup::named_source`]): this
/// host has one, so anything is refused.
pub fn run_system(args: &SetupArgs, named: &HomeSource, globals: Globals) -> anyhow::Result<()> {
    let Globals {
        json,
        dry_run,
        yes: assume_yes,
    } = globals;
    args.check_mode(json)?;
    let places = SystemPlaces::from_env()?;
    let facts = Facts::from_env();
    let transcript = Transcript::new();
    let mut host = SudoHost::new(
        places.clone(),
        assume_yes,
        facts.path_var.clone(),
        transcript.clone(),
    );
    if dry_run {
        host = host.dry_run();
    }
    let arguments: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    system::run(
        &args.system_flags()?,
        Invocation {
            arguments: &arguments,
            cwd: &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            home_source: named,
            build: crate::build_info::VERSION,
            version: crate::build_info::PKG_VERSION,
        },
        &places,
        &facts,
        Mode::choose(dry_run, assume_yes),
        &mut host,
        &transcript,
        &mut std::io::stdin().lock(),
    )
    // As text: these errors say their cause in their own words, and `main`
    // prints an error's causes after it, which would say each twice.
    .map_err(|e| anyhow::Error::msg(e.to_string()))
}

/// The fixed actions of the hidden `tapectl setup-service`. Each answers one
/// question of `setup --system` as the only account that can, the service
/// user, or does one thing no public command does.
///
/// To add one: a variant here, its arm in [`run_service`], its body in
/// `src/setup/system/service.rs`, and its row in `tests/dry_run_contract.rs`.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ServiceAction {
    /// Print what this host's archive is, as one JSON document
    State,
    /// Say whether this account can reach and write a folder
    ProbeDir {
        /// The folder, from `/`
        dir: PathBuf,
    },
    /// Say whether this account may open a drive's node, without opening it
    ProbeDevice {
        /// The node, or a link to it
        node: PathBuf,
    },
    /// Say whether a tar is one tapectl can write with
    ProbeTar {
        /// Its path from `/`, or a bare name to look for on the PATH
        binary: String,
    },
    /// Say which Heir Kit a folder holds
    ProbeKit {
        /// The folder, from `/`
        dir: PathBuf,
    },
    /// Write this host's folders into config.toml, making it when there is none
    WriteConfig {
        /// The archive's own folder
        #[arg(long, value_name = "DIR")]
        state: PathBuf,
        /// The session logs' folder
        #[arg(long, value_name = "DIR")]
        logs: PathBuf,
        /// The staging folder
        #[arg(long, value_name = "DIR")]
        staging: PathBuf,
    },
    /// Put a tape drive into config.toml, before there is an archive
    AddDrive {
        /// Its name
        #[arg(long, value_name = "NAME")]
        name: String,
        /// Its node
        #[arg(long, value_name = "PATH")]
        device_tape: String,
        /// The generation it writes
        #[arg(long, value_name = "GENERATION")]
        generation: String,
        /// Its measured room past the early warning
        #[arg(long, value_name = "SIZE")]
        post_warning_bytes: Option<String>,
    },
    /// Give a drive that has none its measured room past the early warning
    DriveRoom {
        /// The drive's name
        name: String,
        /// The room
        size: String,
    },
    /// Set or clear the mark of an escrow secret not yet on paper
    EscrowMark {
        /// What to do with it
        mark: EscrowMark,
    },
    /// Put stdin in place as the record of this version's upgrade
    UpgradeRecord,
    /// Copy the catalog kept from before a schema change into the backup folder
    KeepSchemaCopy {
        /// The schema the kept catalog has
        schema: i64,
        /// The backup folder, from `/`
        dir: PathBuf,
    },
    /// The service user's half of `tapectl rehearse`
    Rehearse {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Append stdin to setup.log
    Log,
    /// List the volumes with an unfinished write session, changing nothing
    Sessions,
}

/// What `setup-service escrow-mark` does.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscrowMark {
    /// Put the mark in place
    Set,
    /// Take it away
    Clear,
}

/// Run `tapectl setup-service ACTION`: only as the owner of the config's
/// folder, and only on this host's system archive. Being called opens,
/// migrates, sweeps and makes nothing; an action does what it says.
///
/// An answer is one JSON document on stdout, with or without `--json`; an
/// action that cannot answer exits non-zero with one line on stderr. The
/// status returned is 0, or the rehearsal suite's own.
pub fn run_service(
    action: &ServiceAction,
    home_flag: Option<&str>,
    config_flag: Option<&str>,
    globals: Globals,
) -> anyhow::Result<i32> {
    // First: a dry run of `setup --system` or `rehearse` runs none of these.
    if globals.dry_run && action.changes_something() {
        return Err(crate::cli::refuse_dry_run(
            "setup-service",
            "it is what `setup --system` and `rehearse` run once a step is agreed to.",
        )
        .into());
    }
    let places = SystemPlaces::from_env()?;
    let euid = nix::unistd::geteuid().as_raw();
    service::require_config_owner(&places, euid)?;
    let archive = service::archive(&places, euid, home_flag, config_flag)?;
    let answer = match action {
        ServiceAction::State => service::state(&archive.paths, &service::surroundings(&places)),
        ServiceAction::ProbeDir { dir } => service::probe_dir(dir)?.to_json(),
        ServiceAction::ProbeDevice { node } => service::probe_device(node).to_json(),
        ServiceAction::ProbeTar { binary } => {
            service::probe_tar(binary, &std::env::temp_dir())?.to_json()
        }
        ServiceAction::ProbeKit { dir } => service::kit_to_json(&service::probe_kit(dir)?),
        ServiceAction::EscrowMark { mark } => {
            service::escrow_mark(&archive, *mark == EscrowMark::Set)?;
            return Ok(0);
        }
        ServiceAction::WriteConfig {
            state,
            logs,
            staging,
        } => {
            service::write_config(&places, state, logs, staging)?;
            return Ok(0);
        }
        ServiceAction::AddDrive {
            name,
            device_tape,
            generation,
            post_warning_bytes,
        } => {
            let drive = NewDrive {
                name,
                device: device_tape,
                generation,
                room: post_warning_bytes.as_deref(),
            };
            service::add_drive(&places, &drive)?;
            return Ok(0);
        }
        ServiceAction::DriveRoom { name, size } => {
            service::set_drive_room(&places, name, size)?;
            return Ok(0);
        }
        ServiceAction::UpgradeRecord => {
            let mut text = String::new();
            std::io::stdin().lock().read_to_string(&mut text)?;
            archive.require_layout()?;
            service::upgrade_record_write(&archive.paths, VERSION, &text)?;
            return Ok(0);
        }
        ServiceAction::KeepSchemaCopy { schema, dir } => {
            archive.require_layout()?;
            service::keep_schema_copy(&archive.paths, VERSION, *schema, dir)?
                .display()
                .to_string()
        }
        ServiceAction::Rehearse { command } => {
            archive.require_layout()?;
            let action = command.clone().action();
            let status = service::rehearse(
                &places,
                &archive.paths,
                &action,
                &mut std::io::stdout().lock(),
            )?;
            return Ok(status);
        }
        ServiceAction::Log => {
            let mut text = Vec::new();
            std::io::stdin().lock().read_to_end(&mut text)?;
            service::log_append(&places, &String::from_utf8_lossy(&text))?;
            return Ok(0);
        }
        ServiceAction::Sessions => service::sessions(&archive, euid)?.to_json(),
    };
    println!("{answer}");
    Ok(0)
}

/// This program's own version, which the upgrade's record and the kept
/// catalog are named by. Never an argument.
const VERSION: &str = env!("CARGO_PKG_VERSION");

impl ServiceAction {
    /// Whether it writes, moves or erases anything (`probe-tar` and
    /// `rehearse check` make and remove a temporary file).
    fn changes_something(&self) -> bool {
        match self {
            ServiceAction::State
            | ServiceAction::ProbeDir { .. }
            | ServiceAction::ProbeDevice { .. }
            | ServiceAction::ProbeTar { .. }
            | ServiceAction::ProbeKit { .. }
            | ServiceAction::Sessions => false,
            ServiceAction::WriteConfig { .. }
            | ServiceAction::AddDrive { .. }
            | ServiceAction::DriveRoom { .. }
            | ServiceAction::EscrowMark { .. }
            | ServiceAction::UpgradeRecord
            | ServiceAction::KeepSchemaCopy { .. }
            | ServiceAction::Log => true,
            ServiceAction::Rehearse { command } => match command {
                ServiceCommand::Check { .. }
                | ServiceCommand::Look { .. }
                | ServiceCommand::Old { .. } => false,
                ServiceCommand::Run { .. } | ServiceCommand::Tidy { .. } => true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> std::result::Result<SetupArgs, clap::Error> {
        let line = ["tapectl", "setup"].iter().chain(args);
        crate::cli::Cli::try_parse_from(line).map(|cli| match cli.command {
            crate::cli::Commands::Setup(args) => *args,
            other => panic!("{other:?}"),
        })
    }

    /// Every flag of `setup` as clap has it, `--system` aside: its long name
    /// and a value it takes (`None`: a switch).
    fn every_flag() -> Vec<(String, Option<&'static str>)> {
        let cli = <crate::cli::Cli as clap::CommandFactory>::command();
        cli.find_subcommand("setup")
            .unwrap()
            .get_arguments()
            .filter_map(|arg| Some((arg.get_long()?.to_string(), arg.get_action().takes_values())))
            .filter(|(name, _)| name != "system")
            .map(|(name, takes_value)| (name, takes_value.then_some("-7")))
            .collect()
    }

    fn words(flag: &str, value: Option<&str>) -> String {
        match value {
            Some(value) => format!("--{flag}={value}"),
            None => format!("--{flag}"),
        }
    }

    /// The flags of the plan's 5.3 that are new with `--system`.
    const NEW: [&str; 20] = [
        "answers",
        "operator-login",
        "state",
        "logs",
        "operator-sudo",
        "no-operator-sudo",
        "adopt-keys-from",
        "tape-nice",
        "tape-ionice",
        "post-warning-bytes",
        "staging-jobs",
        "verify-interval-days",
        "contender-process",
        "tar",
        "kit-out",
        "rehearse-serial",
        "rehearse-work",
        "backup-keep",
        "no-escrow",
        "through",
    ];

    #[test]
    fn a_flag_of_the_system_mode_is_refused_by_name_without_it() {
        let flags = every_flag();
        for new in NEW {
            assert!(flags.iter().any(|(name, _)| name == new), "no --{new}");
        }
        let mut refused = 0;
        for (flag, value) in &flags {
            let word = words(flag, *value);
            let checked = parse(&[&word]).unwrap().check_mode(false);
            if NEW.contains(&flag.as_str()) {
                let Err(SetupFlagError::NeedsSystem { flag: named }) = checked else {
                    panic!("{word}: {checked:?}");
                };
                assert_eq!(named, format!("--{flag}"));
                refused += 1;
            } else {
                assert_eq!(checked, Ok(()), "{word}");
            }
            assert_eq!(
                parse(&["--system", &word]).unwrap().check_mode(false),
                Ok(()),
                "{word}"
            );
        }
        assert_eq!(refused, NEW.len());
        assert_eq!(
            parse(&["--system"]).unwrap().check_mode(true),
            Err(SetupFlagError::NoJson)
        );
    }

    /// No flag is dropped on its way: each one alone, those of the
    /// single-user setup too, leaves its own mark on the answers.
    #[test]
    fn every_flag_reaches_the_system_answers() {
        let none = parse(&["--system"]).unwrap().system_flags().unwrap();
        assert_eq!(none, SystemFlags::default());
        let mut seen: Vec<SystemFlags> = vec![none];
        for (flag, value) in every_flag() {
            let word = words(&flag, value);
            let flags = parse(&["--system", &word]).unwrap().system_flags().unwrap();
            assert!(!seen.contains(&flags), "{word} is lost, or is another's");
            seen.push(flags);
        }
        assert_eq!(seen.len(), 1 + NEW.len() + 12);
    }

    #[test]
    fn the_flags_are_read_as_a_person_types_them() {
        let flags = parse(&[
            "--system",
            "--tape-nice",
            "-10",
            "--tape-ionice",
            "-c2 -n0",
            "--contender-process",
            "dd",
            "--contender-process",
            "mbuffer",
            "--location",
            "home",
            "--location",
            "bank",
            "--no-operator-sudo",
            "--staging-jobs",
            "-1",
        ])
        .unwrap()
        .system_flags()
        .unwrap();
        assert_eq!(flags.tape_nice.as_deref(), Some("-10"));
        assert_eq!(flags.tape_ionice.as_deref(), Some("-c2 -n0"));
        assert_eq!(flags.contender_process, ["dd", "mbuffer"]);
        assert_eq!(flags.location, ["home", "bank"]);
        assert_eq!(flags.operator_sudo, Some(false));
        assert_eq!(flags.staging_jobs, Some(-1), "the answers refuse it");
        let never = parse(&["--system", "--tape-nice", "", "--operator-sudo"])
            .unwrap()
            .system_flags()
            .unwrap();
        assert_eq!(never.tape_nice.as_deref(), Some(""));
        assert_eq!(never.operator_sudo, Some(true));
    }

    #[test]
    fn a_number_that_is_none_is_refused_and_not_repeated() {
        for flag in ["--staging-jobs", "--verify-interval-days", "--backup-keep"] {
            for given in ["AGE-SECRET-KEY-1ABC", "many", "", "1.5"] {
                let refused = parse(&["--system", &format!("{flag}={given}")])
                    .unwrap()
                    .system_flags()
                    .unwrap_err();
                assert_eq!(refused, SetupFlagError::NotANumber { flag });
                assert!(!refused.to_string().contains("SECRET"));
            }
        }
    }

    #[test]
    fn two_answers_to_one_question_are_refused() {
        for pair in [
            ["--operator-sudo", "--no-operator-sudo"],
            ["--mint-escrow", "--no-escrow"],
            ["--escrow-public-key=K", "--no-escrow"],
            ["--escrow-public-key=K", "--mint-escrow"],
        ] {
            let refused = parse(&["--system", pair[0], pair[1]]).unwrap_err();
            assert_eq!(
                refused.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{pair:?}"
            );
        }
    }
}
