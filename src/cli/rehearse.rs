//! `tapectl rehearse`: its command line, and which of its two ways a host
//! takes (`docs/design/v2.6-install-plan.md` section 8). The work is
//! [`crate::rehearse`].

use std::path::PathBuf;

use clap::{Args, Subcommand};

use crate::cli::Globals;
use crate::rehearse::{
    alone, operate, own_tape_lock, own_work_dir, RehearseError, Request, ServiceAction, Side, Typed,
};
use crate::setup::system::host::{Host, SudoHost};
use crate::setup::system::places::{SystemPlaces, SERVICE_USER};
use crate::setup::system::transcript::Transcript;
use crate::setup::system::values::{CheckedPath, Word};
use crate::setup::Mode;
use crate::startup::{HomeSource, Startup};

/// The end of the long help of `rehearse`: examples and the exit codes.
pub const REHEARSE_AFTER_LONG_HELP: &str = "\
EXAMPLES:
  Load a test cartridge, then type its serial when asked:
    tapectl rehearse --device /dev/tape/by-id/<DRIVE>-nst

  Unattended, for one cartridge named beforehand:
    tapectl rehearse --yes --device /dev/tape/by-id/<DRIVE>-nst --serial <SERIAL>

  See the commands it would run, and run none of them:
    tapectl rehearse --dry-run --device /dev/tape/by-id/<DRIVE>-nst

Exit status: 0 = the suite passed and this build is recorded as rehearsed on this
host; 1 = the suite found a failure (its folder is kept and named); 2 = refused
before anything was erased, or stopped by an error, and the message says which.";

/// `tapectl rehearse`'s flags.
#[derive(Args, Debug, Clone)]
pub struct RehearseArgs {
    /// The tape drive's node, preferably its /dev/tape/by-id/...-nst link
    #[arg(long, value_name = "PATH")]
    pub device: String,

    /// The serial of the cartridge to erase; needed under --yes
    ///
    /// The serial the cartridge's own chip reports. Without --yes it is typed
    /// at a question all the same, and must be this one.
    #[arg(long, value_name = "SERIAL")]
    pub serial: Option<String>,

    /// The folder for the throwaway homes, on a disk with room for them
    ///
    /// Made when only its last part is missing. Default: the
    /// TAPECTL_REHEARSE_WORK of /etc/default/tapectl, else
    /// /var/cache/tapectl/rehearsal; in a home of your own,
    /// ~/.cache/tapectl/rehearsal.
    #[arg(long, value_name = "DIR")]
    pub work: Option<String>,

    /// The folder that holds the rehearsal suite, lifecycle-suite.sh
    ///
    /// Default: /usr/lib/tapectl/rehearsal, where the package puts it.
    #[arg(long, value_name = "DIR")]
    pub suite: Option<String>,
}

/// `tapectl setup-service rehearse`: the service user's half, which
/// [`crate::rehearse::operate`] runs through sudo. The hidden command
/// `setup-service` takes this as one of its subcommands and hands
/// [`ServiceCommand::action`] to
/// [`crate::setup::system::service::rehearse`].
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ServiceCommand {
    /// Check that the suite, the programs it needs and its folder can be used
    Check {
        /// The folder for the throwaway homes
        #[arg(long, value_name = "DIR")]
        work: PathBuf,
        /// The suite's folder
        #[arg(long, value_name = "DIR")]
        suite: Option<PathBuf>,
    },
    /// Print which cartridge is in the drive, by its chip, as JSON
    Look {
        /// The tape drive's node
        #[arg(long, value_name = "PATH")]
        device: String,
    },
    /// ERASE the cartridge with this serial and run the suite on it
    Run {
        /// The tape drive's node
        #[arg(long, value_name = "PATH")]
        device: String,
        /// The serial of the cartridge to erase
        #[arg(long, value_name = "SERIAL")]
        serial: String,
        /// The folder for the throwaway homes
        #[arg(long, value_name = "DIR")]
        work: PathBuf,
        /// The suite's folder
        #[arg(long, value_name = "DIR")]
        suite: Option<PathBuf>,
    },
    /// Print the folders earlier rehearsals left, but for the newest, as JSON
    Old {
        /// The folder of the throwaway homes
        #[arg(long, value_name = "DIR")]
        work: PathBuf,
    },
    /// Remove these folders of earlier rehearsals
    Tidy {
        /// The folder of the throwaway homes
        #[arg(long, value_name = "DIR")]
        work: PathBuf,
        /// The folders' names, as `old` prints them
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
    },
}

impl ServiceCommand {
    /// The action the command line names.
    pub fn action(self) -> ServiceAction {
        match self {
            ServiceCommand::Check { work, suite } => ServiceAction::Check { work, suite },
            ServiceCommand::Look { device } => ServiceAction::Look { device },
            ServiceCommand::Run {
                device,
                serial,
                work,
                suite,
            } => ServiceAction::Run {
                device,
                serial,
                work,
                suite,
            },
            ServiceCommand::Old { work } => ServiceAction::Old { work },
            ServiceCommand::Tidy { work, names } => ServiceAction::Tidy { work, names },
        }
    }
}

/// Whether this host has a system archive, as this account sees it. A config
/// folder it may not look into counts: an operator not yet in the operators'
/// group must not be taken for a person with a home of their own, whose
/// catalog knows none of the host's cartridges.
fn has_system_archive(startup: &Startup, host: &dyn Host) -> bool {
    startup.system_config_file.is_some()
        || !matches!(host.stat(&host.places().config_file()), Ok(None))
}

/// The pointer to the service home an older install set up, when this host has
/// one: that home's catalog is the one that knows the host's cartridges,
/// whatever named this account's archive. A pointer that cannot be told counts.
fn older_service_home(startup: &Startup, host: &dyn Host) -> Option<PathBuf> {
    if let Some(pointer) = &startup.pointer_file {
        return Some(pointer.clone());
    }
    // The standard place too, when TAPECTL_HOME_POINTER names another.
    let pointer = host.places().old_pointer();
    (!matches!(host.stat(&pointer), Ok(None))).then_some(pointer)
}

/// Refuse a home named on the command line or in the environment on a host
/// that has a system archive: the cartridge is checked against that one.
fn refuse_another_home(startup: &Startup, places: &SystemPlaces) -> Result<(), RehearseError> {
    let config = places.config_file();
    let named = match &startup.source {
        HomeSource::HomeFlag => "--home",
        HomeSource::TapectlHomeEnv => "TAPECTL_HOME",
        HomeSource::ConfigFlag if startup.paths.config_file != config => "--config",
        _ => return Ok(()),
    };
    Err(RehearseError::AnotherHomeNamed { named, config })
}

/// Run `tapectl rehearse`: its exit status, the suite's own when it ran.
pub fn run(startup: &Startup, args: &RehearseArgs, globals: Globals) -> anyhow::Result<i32> {
    use std::io::IsTerminal;
    if globals.json {
        return Err(RehearseError::NoJson.into());
    }
    let euid = nix::unistd::geteuid().as_raw();
    if euid == 0 {
        return Err(RehearseError::RunAsRoot.into());
    }
    let mode = Mode::choose(globals.dry_run, globals.yes);
    let path = |flag: &str, value: &Option<String>| {
        value
            .as_deref()
            .map(|value| CheckedPath::new(flag, value))
            .transpose()
    };
    let request = Request {
        mode,
        device: CheckedPath::new("--device", &args.device).map_err(RehearseError::from)?,
        serial: args
            .serial
            .as_deref()
            .map(|serial| Word::new("--serial", serial))
            .transpose()
            .map_err(RehearseError::from)?,
        work: path("--work", &args.work).map_err(RehearseError::from)?,
        suite: path("--suite", &args.suite).map_err(RehearseError::from)?,
    };
    if mode == Mode::Ask && !std::io::stdin().is_terminal() {
        return Err(RehearseError::NotATerminal.into());
    }
    let places = SystemPlaces::from_env()?;
    let transcript = Transcript::new();
    let host = SudoHost::new(
        places.clone(),
        mode == Mode::Yes,
        std::env::var_os("PATH").unwrap_or_default(),
        transcript.clone(),
    );
    let mut host = if mode == Mode::DryRun {
        host.dry_run()
    } else {
        host
    };
    if mode != Mode::DryRun {
        if let Some(warning) =
            crate::signal::unprotected_ssh_warning("rehearse", |k| std::env::var(k).ok())
        {
            eprintln!("{warning}");
        }
    }
    let mut answers = Typed::stdin()?;

    if has_system_archive(startup, &host) {
        refuse_another_home(startup, &places)?;
        if host.user(SERVICE_USER).is_some_and(|user| user.uid == euid) {
            return Err(RehearseError::RunAsServiceUser.into());
        }
        return Ok(operate(&mut host, &request, &mut answers, &transcript)?);
    }
    if let Some(pointer) = older_service_home(startup, &host) {
        return Err(RehearseError::OlderServiceHome { pointer }.into());
    }
    startup.require_layout()?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute());
    let work = own_work_dir(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        &home.unwrap_or_else(|| startup.paths.home.clone()),
    );
    let side = Side::of_process(&startup.paths, &places, own_tape_lock(&places))?;
    Ok(alone(&side, &request, &work, &mut answers, &transcript)?)
}
