//! `tapectl setup --system`: the guided setup of a host with a service user
//! (`docs/design/v2.6-install-plan.md` sections 5 and 6.1).
//!
//! # Two processes
//!
//! `setup --system` is run by an operator who has sudo, never as root. The
//! **operator's process** borrows root for a host action and the service
//! user for an archive action, each through [`host::Host`]. It never opens
//! the catalog, the keys or `config.toml` itself: on a fresh host it is not
//! yet in the operators' group, and the state folder is the service user's
//! alone. Everything it knows about the archive it asks the **service user's
//! process** for (`tapectl setup-service state`, one JSON document), and
//! everything it changes there it changes by a command.
//!
//! Each file says in its first lines which side it is:
//!
//! | File | Side | Holds |
//! |---|---|---|
//! | this one | operator | the step type, [`Cx`], and the driver, [`run`] |
//! | [`places`] | both | every fixed path, from one root prefix |
//! | [`values`] | operator | the checks on every value that reaches a unit, a file or a sudo line |
//! | [`transcript`] | operator | what a run printed and ran, for `setup.log` |
//! | [`host`] | operator | the one way to the machine: sudo, and the fake |
//! | [`answers`] | operator | the flags, the answers file, and what they and the host come to |
//! | [`steps`] | operator | the thirteen steps, one file each |
//! | [`upgrade`] | operator | the finish of an upgrade by package, before the steps |
//! | [`state`] | service user (the document: both) | what the archive is, as one document |
//! | [`service`] | service user | the hidden command's actions |
//!
//! # Writing a step
//!
//! A step is a type with a [`Step::name`], a [`Step::state`] and a
//! [`Step::run`]. `state` says whether the step is done or lists what it
//! would do, and **changes nothing**: a dry run calls it too. `run` does it:
//! it shows its root lines whole and asks once before the first
//! ([`Cx::consent`]), reaches the machine only through [`Cx::host`], says
//! what it did with [`Cx::say`], and asks with [`Cx::ask_text`] and
//! [`Cx::confirm`], which keep the record. A step keeps its own refusals in
//! an error type of its own and returns them with [`StepError::refused`].
//! There is no state file of answers: a step reads what earlier ones left in
//! [`Cx::state`] and on the host.

pub mod answers;
pub mod host;
pub mod host_files;
pub mod places;
pub mod service;
pub mod state;
pub mod steps;
pub mod transcript;
pub mod upgrade;
pub mod values;

use std::io::BufRead;
use std::path::{Path, PathBuf};

use self::answers::{
    recorded_answers, recorded_answers_rule, Answers, AnswersArg, AnswersChoice, AnswersError,
    EscrowKeyCheck, OnHost, Resolved, SystemFlags,
};
use self::host::{Host, HostError};
use self::places::{SystemPlaces, SERVICE_USER};
use self::state::{ArchiveState, CatalogState, ConfigState, NotTheDocument};
use self::transcript::Transcript;
use self::values::{refuse_secret, ValueError};
use super::{Ask, Facts, Mode};
use crate::error::TapectlError;
use crate::startup::HomeSource;

/// The service user's command that reports the archive.
pub const STATE_ARGS: [&str; 2] = ["setup-service", "state"];

/// The service user's command that appends its stdin to `setup.log`.
pub const LOG_ARGS: [&str; 2] = ["setup-service", "log"];

// ── A step ───────────────────────────────────────────────────────────────

/// Whether a step has anything to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepState {
    /// Nothing: it is done already, and this is what shows it, in a few
    /// words (`already done: <note>`).
    Done(String),
    /// What it would do, one line each, root's commands included: what a
    /// dry run prints.
    Todo(Vec<String>),
}

impl StepState {
    /// The state of a step no one has built.
    pub fn not_built() -> StepState {
        StepState::Todo(vec!["not built yet".to_string()])
    }
}

/// Why a step stopped.
#[derive(Debug, thiserror::Error)]
pub enum StepError {
    /// The step has no body yet.
    #[error("the step `{step}` is not built yet")]
    NotBuilt {
        /// Its name.
        step: &'static str,
    },

    /// A command could not be run (sudo needs a password under `--yes`).
    #[error(transparent)]
    Host(#[from] HostError),

    /// A command ran and failed, and the step cannot go on without it.
    #[error("`{line}` exited {status}")]
    CommandFailed {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
    },

    /// An answer typed at a question was refused.
    #[error(transparent)]
    Value(#[from] ValueError),

    /// A question got no answer: none under `--yes` and no default, stdin
    /// closed, or Ctrl-C ([`TapectlError::Interrupted`]).
    #[error(transparent)]
    Question(#[from] TapectlError),

    /// The archive's state could not be read again, in the middle of a step
    /// ([`Cx::read_state`]) or after it.
    #[error(transparent)]
    State(Box<SetupError>),

    /// The person said no to something the step cannot go on without.
    #[error("not done: {what}")]
    Declined {
        /// What was declined.
        what: String,
    },

    /// A refusal of the step's own, by its own type
    /// ([`StepError::refused`], [`StepError::refusal`]).
    #[error(transparent)]
    Refused(Box<dyn std::error::Error + Send + Sync>),
}

impl StepError {
    /// A step's own typed refusal.
    pub fn refused(error: impl std::error::Error + Send + Sync + 'static) -> StepError {
        StepError::Refused(Box::new(error))
    }

    /// The step's own refusal, when it is an `E`: how a test holds a refusal
    /// to its variant.
    pub fn refusal<E: std::error::Error + 'static>(&self) -> Option<&E> {
        match self {
            StepError::Refused(error) => error.downcast_ref(),
            _ => None,
        }
    }
}

impl From<SetupError> for StepError {
    fn from(error: SetupError) -> StepError {
        StepError::State(Box::new(error))
    }
}

/// One of the thirteen steps.
pub trait Step {
    /// Its name: one word, or two with a dash. It heads the step's part of a
    /// run, and `--through` takes it.
    fn name(&self) -> &'static str;

    /// Whether it is done, or what it would do. **It changes nothing**: it is
    /// called in a dry run too. It may look at the host ([`Host::look`],
    /// [`Host::stat`], ..., and [`Host::root_look`] for what only root can
    /// see; never [`Host::root`]) and ask the service user's side to probe
    /// (`setup-service probe-dir`), which is why it is handed `cx` to use
    /// and not only to read.
    ///
    /// In a dry run a step after the first may be asked while
    /// [`Cx::service_side`] is not ready (step 1, which would put that right,
    /// was not run). It then neither probes through the service user, whose
    /// program refuses, nor reads [`Cx::state`] as "there is none": its lines
    /// say that what is done already is not known until step 1 has run.
    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError>;

    /// Do it. Called only when [`Step::state`] said there is something to
    /// do, and never in a dry run. The driver reads the archive's state
    /// again afterwards; a step that needs it sooner calls
    /// [`Cx::read_state`].
    fn run(&self, cx: &mut Cx) -> Result<(), StepError>;
}

/// What a step is given.
pub struct Cx<'a> {
    /// How answers are taken.
    pub mode: Mode,
    /// The resolved answers: flags over file over the host over defaults.
    pub answers: Resolved,
    /// The machine.
    pub host: &'a mut dyn Host,
    /// The question seam of [`crate::setup`]. A step asks through
    /// [`Cx::ask_text`] and [`Cx::confirm`].
    pub(crate) ask: Ask<'a>,
    /// The fixed places.
    pub places: SystemPlaces,
    /// The operator's account and process: the login, the groups, where the
    /// drives are listed.
    pub facts: &'a Facts,
    /// The archive, as the service user's side last reported it. **It says
    /// nothing while [`Cx::service_side`] is not ready**: it is then empty
    /// because no one could be asked, not because the host has no archive.
    pub state: ArchiveState,
    /// Whether the service user's side could be asked for [`Cx::state`]. Only
    /// step 1 ever runs with one that is not [`ServiceSide::Ready`] (in a dry
    /// run, the others' [`Step::state`] is called too).
    pub service_side: ServiceSide,
    /// The record of this run.
    pub transcript: Transcript,
    /// The version of this program, `X.Y.Z`.
    pub version: String,
}

impl Cx<'_> {
    /// Print `line` and keep it in the record.
    pub fn say(&self, line: &str) {
        self.transcript.say(line);
    }

    /// Ask for one line of text, as [`crate::setup`]'s steps do, and keep
    /// the question and the answer in the record. `flag` answers it on the
    /// command line. `None` only in a dry run with no default. An answer
    /// that is a secret key is refused ([`ValueError::SecretKey`]) and never
    /// repeated or recorded.
    pub fn ask_text(
        &mut self,
        question: &str,
        default: Option<&str>,
        flag: &str,
    ) -> Result<Option<String>, StepError> {
        let answer = self.ask.text(question, default, flag)?;
        if let Some(answer) = &answer {
            refuse_secret(flag, answer)?;
            if self.mode == Mode::Ask {
                self.transcript.note(&format!("  {question}: {answer}"));
            }
        }
        Ok(answer)
    }

    /// Ask yes or no; Enter takes `default`, and so do `--yes` and a dry
    /// run. The question and the answer are kept in the record.
    pub fn confirm(&mut self, question: &str, default: bool) -> Result<bool, StepError> {
        let yes = self.ask.confirm(question, default)?;
        if self.mode == Mode::Ask {
            let answer = if yes { "yes" } else { "no" };
            self.transcript.note(&format!("  {question}: {answer}"));
        }
        Ok(yes)
    }

    /// Show `lines` whole (what root is about to run, as
    /// [`Host::root_line`] and [`Host::install_line`] spell it), then ask
    /// `question` once, Enter being yes. A no is `false`: the step says what
    /// is left undone, or stops with [`StepError::Declined`].
    pub fn consent(&mut self, lines: &[String], question: &str) -> Result<bool, StepError> {
        for line in lines {
            self.say(&format!("    {line}"));
        }
        self.confirm(question, true)
    }

    /// Run tapectl as the service user and give its stdout; an exit status
    /// other than 0 is [`StepError::CommandFailed`].
    pub fn service_ok(&mut self, args: &[&str]) -> Result<String, StepError> {
        let out = self.host.service(args)?;
        if !out.success() {
            return Err(StepError::CommandFailed {
                line: self.host.service_line(args),
                status: out.status,
            });
        }
        Ok(out.stdout)
    }

    /// Run `argv` as root and give its stdout; an exit status other than 0
    /// is [`StepError::CommandFailed`].
    pub fn root_ok(&mut self, argv: &[&str], why: &str) -> Result<String, StepError> {
        let out = self.host.root(argv, why)?;
        if !out.success() {
            return Err(StepError::CommandFailed {
                line: self.host.root_line(argv),
                status: out.status,
            });
        }
        Ok(out.stdout)
    }

    /// Ask the service user's side for the archive's state again, into
    /// [`Cx::state`]. A config that does not load is
    /// [`SetupError::ConfigDoesNotLoad`]; a service user's side that still
    /// cannot be asked is [`SetupError::ServiceSideNotReady`].
    ///
    /// When this is the first time it could be asked, an archive it reports
    /// is one the answers were settled without: they were not held to what
    /// the host has (#502), so the run stops there
    /// ([`SetupError::ArchiveFoundLate`]) and the next one starts with it.
    pub fn read_state(&mut self) -> Result<(), SetupError> {
        let side = service_side(self.host)?;
        if side != ServiceSide::Ready {
            return Err(SetupError::ServiceSideNotReady { side });
        }
        let state = read_state(self.host)?;
        let late = self.service_side != ServiceSide::Ready
            && (state.config != ConfigState::Absent || state.catalog != CatalogState::Absent);
        self.state = state;
        self.service_side = side;
        if late {
            return Err(SetupError::ArchiveFoundLate {
                config: self.places.config_file(),
            });
        }
        Ok(())
    }
}

// ── The service user's side ──────────────────────────────────────────────

/// Whether the service user's side can be asked anything, and if not, why.
/// Everything but [`ServiceSide::Ready`] is step 1's to put right or to name
/// (plan 5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceSide {
    /// It can: `setup-service` answers.
    Ready,
    /// The service user's account is not there.
    NoAccount,
    /// The program the service user runs is not there.
    NoProgram,
    /// The config's folder, `/etc/tapectl`, is not there, or is no folder.
    NoConfigFolder,
    /// The config's folder is another account's (root's, on a host an older
    /// install made it): `setup-service` runs only for its owner
    /// ([`service::require_config_owner`]).
    ConfigFolderNotOwned {
        /// Its owner's uid.
        owner: u32,
    },
}

impl std::fmt::Display for ServiceSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceSide::Ready => f.write_str("the service user's side answers"),
            ServiceSide::NoAccount => {
                write!(f, "the account {SERVICE_USER} is not there")
            }
            ServiceSide::NoProgram => f.write_str("the package's tapectl is not there"),
            ServiceSide::NoConfigFolder => f.write_str("the config's folder is not there"),
            ServiceSide::ConfigFolderNotOwned { owner } => write!(
                f,
                "the config's folder belongs to uid {owner}, not to {SERVICE_USER}"
            ),
        }
    }
}

/// Ask `host`, with no sudo, whether the service user's side can answer.
pub fn service_side(host: &dyn Host) -> Result<ServiceSide, HostError> {
    let Some(account) = host.user(SERVICE_USER) else {
        return Ok(ServiceSide::NoAccount);
    };
    if host.stat(&host.places().program())?.is_none() {
        return Ok(ServiceSide::NoProgram);
    }
    Ok(match host.stat(&host.places().config_dir())? {
        Some(dir) if dir.is_dir() && dir.uid == account.uid => ServiceSide::Ready,
        Some(dir) if dir.is_dir() => ServiceSide::ConfigFolderNotOwned { owner: dir.uid },
        _ => ServiceSide::NoConfigFolder,
    })
}

// ── The driver ───────────────────────────────────────────────────────────

/// Why `setup --system` stopped.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// It was run as root.
    #[error(
        "`tapectl setup --system` is run by an operator who has sudo, never as root: run it \
         again as yourself, without sudo. It asks sudo for each thing root has to do, and shows \
         it first"
    )]
    RunAsRoot,

    /// `--home`, `TAPECTL_HOME` or `--config` named an archive (the
    /// guarantees ledger's G18).
    #[error(
        "`tapectl setup --system` sets up this host's one system archive, whose config is {}, and \
         {named} names another: leave it out (`--state DIR` says where the archive is kept). For \
         a home of your own, `tapectl setup` without --system",
        config.display()
    )]
    AnotherHomeNamed {
        /// What named it.
        named: &'static str,
        /// The system config.
        config: PathBuf,
    },

    /// It would ask questions, and stdin is not a terminal.
    #[error(
        "`tapectl setup --system` asks questions, and stdin is not a terminal: run it in a \
         terminal, or pass --yes to take every default, or --dry-run to see what it would do"
    )]
    NotATerminal,

    /// `--through` names no step.
    #[error("--through {name}: there is no such step. The steps are {}", steps.join(", "))]
    NoSuchStep {
        /// What was given.
        name: String,
        /// The steps' names, in order.
        steps: Vec<&'static str>,
    },

    /// `/etc/default/tapectl` is not known to be absent and this account
    /// cannot read it, so what the host was set up with is not known.
    #[error(
        "{} is there, or may be, and this account cannot read it: it says which answers this \
         host was set up with, so setup does not go on without it. It is root's, mode 0644",
        file.display()
    )]
    DefaultsFileUnreadable { file: PathBuf },

    /// An answer was refused.
    #[error(transparent)]
    Answers(#[from] AnswersError),

    /// sudo, or the service user's program, could not be run.
    #[error(transparent)]
    Host(#[from] HostError),

    /// The service user's side did not report the archive.
    #[error("`{line}` exited {status}, so setup cannot tell what is done already")]
    NoState {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
    },

    /// The service user's side cannot be asked, and only step 1 may run
    /// then: any other would take a host whose archive no one could look at
    /// for one with none.
    #[error("setup cannot ask the service user what is done already: {side}")]
    ServiceSideNotReady {
        /// Why not.
        side: ServiceSide,
    },

    /// Step 1 made the service user's side answer, and it reports an archive
    /// the answers were settled without.
    #[error(
        "this host has an archive already (its config is {}), which could not be read when this \
         run began. Run the same command again: it now starts from what the archive has",
        config.display()
    )]
    ArchiveFoundLate {
        /// The config file.
        config: PathBuf,
    },

    /// What it printed is not the document.
    #[error(transparent)]
    NotTheDocument(#[from] NotTheDocument),

    /// `config.toml` is there and does not load (the guarantees ledger's
    /// G4). It is never rewritten or moved, in any mode.
    #[error(
        "{} is there and does not load: {why}. Setup never replaces or moves it: fix it \
         (`tapectl-op config check` names each problem), then run `tapectl setup --system` again",
        config.display()
    )]
    ConfigDoesNotLoad {
        /// The config file.
        config: PathBuf,
        /// The loader's words.
        why: String,
    },

    /// A step stopped.
    #[error(
        "setup stopped at step {number} of {of}, {step}: {source}. What the steps before it did \
         is kept: once that is put right, run it again to go on (`tapectl setup --system`, with \
         the same flags)"
    )]
    Step {
        /// The step's number, from 1.
        number: usize,
        /// How many there are.
        of: usize,
        /// Its name.
        step: &'static str,
        #[source]
        source: StepError,
    },

    /// Ctrl-C between two steps.
    #[error(transparent)]
    Stopped(TapectlError),
}

/// What [`run`] is told of the command it is.
#[derive(Debug, Clone, Copy)]
pub struct Invocation<'a> {
    /// The command line after the program's name, for the log's first line.
    pub arguments: &'a [String],
    /// The folder it was run in, for a relative `--answers`.
    pub cwd: &'a Path,
    /// What named the archive this process would use
    /// ([`crate::startup::Startup::source`]).
    pub home_source: &'a HomeSource,
    /// The build ([`crate::build_info::VERSION`]).
    pub build: &'a str,
    /// The version of this program, `X.Y.Z`.
    pub version: &'a str,
}

/// Run `tapectl setup --system`: the whole of it, from the refusals to the
/// log.
///
/// 1. Refuse who or what no answer changes: root, another home, questions
///    with no terminal.
/// 2. Hand `setup.log` its first line (the build, the arguments, the answers
///    file), before any answer is checked, so that a refused run is recorded
///    too (the guarantees ledger's G20; ADR-0012 item 187).
/// 3. Read the archive's state; a config that does not load stops the run.
/// 4. Settle the answers: `--through`, the recorded-answers rule, the file,
///    [`Resolved::resolve`], the escrow key.
/// 5. Run the steps ([`drive`]).
/// 6. Hand `setup.log` the transcript, whether the run went well or not.
///
/// A dry run does 1, 3, 4 and 5 and writes no log. `host` and this share
/// `transcript`.
///
/// On a host where the service user's side is not ready ([`ServiceSide`]: the
/// package is not installed, or an older install left `/etc/tapectl` root's)
/// nobody can be asked for the state or the log. The run says so and goes on
/// with an empty state to step 1, which names or corrects it (and refuses
/// when a folder it would correct holds an archive's config, plan 5.2). No
/// step after it runs until the state was read, and the log then gets its
/// first line with the rest.
#[allow(clippy::too_many_arguments)]
pub fn run(
    flags: &SystemFlags,
    invocation: Invocation,
    places: &SystemPlaces,
    facts: &Facts,
    mode: Mode,
    host: &mut dyn Host,
    transcript: &Transcript,
    input: &mut dyn BufRead,
) -> Result<(), SetupError> {
    run_these(
        &steps::all(),
        flags,
        invocation,
        places,
        facts,
        mode,
        host,
        transcript,
        input,
    )
}

/// [`run`] over the steps a test gives.
#[allow(clippy::too_many_arguments)]
fn run_these(
    steps: &[Box<dyn Step>],
    flags: &SystemFlags,
    invocation: Invocation,
    places: &SystemPlaces,
    facts: &Facts,
    mode: Mode,
    host: &mut dyn Host,
    transcript: &Transcript,
    input: &mut dyn BufRead,
) -> Result<(), SetupError> {
    refuse_who_and_where(invocation.home_source, places, facts, mode)?;
    let first = first_line(flags, invocation);
    let mut has_first_line = true;
    if mode != Mode::DryRun {
        has_first_line = hand_to_the_log(host, transcript, &first)?;
    }
    let result = settle(flags, invocation, places, facts, host, transcript, steps).and_then(
        |(answers, state, service_side)| {
            let through = answers.through.as_ref().map(|name| name.to_string());
            let mut cx = Cx {
                mode,
                answers,
                host: &mut *host,
                ask: Ask { mode, input },
                places: places.clone(),
                facts,
                state,
                service_side,
                transcript: transcript.clone(),
                version: invocation.version.to_string(),
            };
            if upgrade::finish(steps, &mut cx)? {
                return Ok(());
            }
            drive(steps, &mut cx, through.as_deref())
        },
    );
    if let Err(e) = &result {
        upgrade::name_the_notes(&mut *host, places, transcript, invocation.version, e);
        // The caller prints it; the log has it too.
        transcript.note(&format!("stopped: {e}"));
    }
    if mode != Mode::DryRun {
        let mut text = transcript.text();
        if !has_first_line {
            text.insert_str(0, &first);
        }
        match hand_to_the_log(host, transcript, &text) {
            Ok(true) => {}
            Ok(false) => transcript.say(&format!(
                "note: this run is not in {}: the service user, who writes it, cannot be asked yet",
                places.setup_log().display()
            )),
            // A run that stopped says why it did, and that is enough.
            Err(_) if result.is_err() => {}
            Err(e) => transcript.say(&format!("warning: setup.log was not written: {e}")),
        }
    }
    result
}

fn refuse_who_and_where(
    source: &HomeSource,
    places: &SystemPlaces,
    facts: &Facts,
    mode: Mode,
) -> Result<(), SetupError> {
    if facts.euid == 0 {
        return Err(SetupError::RunAsRoot);
    }
    let named = match source {
        HomeSource::HomeFlag => Some("--home"),
        HomeSource::TapectlHomeEnv => Some("TAPECTL_HOME"),
        HomeSource::ConfigFlag => Some("--config"),
        _ => None,
    };
    if let Some(named) = named {
        return Err(SetupError::AnotherHomeNamed {
            named,
            config: places.config_file(),
        });
    }
    if mode == Mode::Ask && !facts.stdin_is_terminal {
        return Err(SetupError::NotATerminal);
    }
    Ok(())
}

/// The log's first line of a run.
fn first_line(flags: &SystemFlags, invocation: Invocation) -> String {
    format!(
        "=== {} tapectl {}: `tapectl {}`, run in {}; answers file: {}\n",
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ"),
        invocation.build,
        host::display_line(invocation.arguments),
        invocation.cwd.display(),
        flags.answers.as_deref().unwrap_or("not given"),
    )
}

/// Append `text` to `setup.log`, through the service user. `false`: there is
/// no one to hand it to yet ([`ServiceSide`]). A log that could not be
/// written is said, and stops nothing; sudo that cannot be run stops
/// the run, since nothing after it would work either.
fn hand_to_the_log(
    host: &mut dyn Host,
    transcript: &Transcript,
    text: &str,
) -> Result<bool, HostError> {
    if service_side(host)? != ServiceSide::Ready {
        return Ok(false);
    }
    // The arguments are as they were typed: no secret goes on.
    let text = crate::crypto::keys::without_secret_keys(text);
    let out = host.service_input(&LOG_ARGS, &text)?;
    if !out.success() {
        transcript.say(&format!(
            "warning: {} was not written (exit {})",
            host.places().setup_log().display(),
            out.status
        ));
    }
    Ok(true)
}

/// The archive's state, from a service user's side that is ready.
fn read_state(host: &mut dyn Host) -> Result<ArchiveState, SetupError> {
    let out = host.service(&STATE_ARGS)?;
    if !out.success() {
        return Err(SetupError::NoState {
            line: host.service_line(&STATE_ARGS),
            status: out.status,
        });
    }
    let state = ArchiveState::from_json(&out.stdout)?;
    if let ConfigState::DoesNotLoad { why } = &state.config {
        return Err(SetupError::ConfigDoesNotLoad {
            config: host.places().config_file(),
            why: why.clone(),
        });
    }
    Ok(state)
}

/// Everything that is decided before the first step: the archive's state and
/// the answers, every one checked.
fn settle(
    flags: &SystemFlags,
    invocation: Invocation,
    places: &SystemPlaces,
    facts: &Facts,
    host: &mut dyn Host,
    transcript: &Transcript,
    steps: &[Box<dyn Step>],
) -> Result<(Resolved, ArchiveState, ServiceSide), SetupError> {
    if let Some(name) = &flags.through {
        refuse_secret("--through", name).map_err(AnswersError::from)?;
        if !steps.iter().any(|step| step.name() == name) {
            return Err(SetupError::NoSuchStep {
                name: name.clone(),
                steps: steps.iter().map(|step| step.name()).collect(),
            });
        }
    }
    let defaults_file = places.defaults_file();
    let defaults = host.read(&defaults_file);
    if defaults.is_none() && !matches!(host.stat(&defaults_file), Ok(None)) {
        return Err(SetupError::DefaultsFileUnreadable {
            file: defaults_file,
        });
    }
    let recorded = defaults.as_deref().and_then(recorded_answers);
    let argument = AnswersArg::from_flag(flags.answers.as_deref(), invocation.cwd)?;
    let file = match recorded_answers_rule(recorded.as_deref(), &argument)? {
        AnswersChoice::NoFile => None,
        AnswersChoice::File { file, replaces } => {
            if let Some(other) = replaces {
                transcript.say(&format!(
                    "This host was set up with the answers file {other}; this run reads {file}, \
                     and that is what the host will record."
                ));
            }
            let answers = Answers::load(file.as_path())?;
            Some((file, answers))
        }
    };
    let side = service_side(host)?;
    let state = if side == ServiceSide::Ready {
        read_state(host)?
    } else {
        transcript.say(&format!(
            "note: {side}, so what this host has already is not known yet; the first step sees to \
             that"
        ));
        ArchiveState::default()
    };
    let answers = Resolved::resolve(
        flags,
        file.as_ref().map(|(path, answers)| (path, answers)),
        &OnHost::read(&state, defaults.as_deref()),
        places,
        &facts.user,
    )?;
    if let EscrowKeyCheck::LeftToInit(file) = answers.check_escrow_key()? {
        transcript.say(&format!(
            "note: this account cannot read {file}, so the escrow public key in it is checked \
             by `init`, before it makes anything"
        ));
    }
    Ok((answers, state, side))
}

/// Run `steps` in order, and stop after the one named `through`.
///
/// For each: `step N of 13: <name>`; one that is done is skipped with its
/// note; in a dry run a step's lines are printed and nothing is run; else
/// the step runs and the archive's state is read again. The first error
/// stops the run ([`SetupError::Step`]), a state that cannot be read again
/// after a step included.
pub fn drive(
    steps: &[Box<dyn Step>],
    cx: &mut Cx,
    through: Option<&str>,
) -> Result<(), SetupError> {
    let of = steps.len();
    for (index, step) in steps.iter().enumerate() {
        crate::signal::check(|| {
            "setup stopped between steps; run `tapectl setup --system` again to go on".to_string()
        })
        .map_err(SetupError::Stopped)?;
        let number = index + 1;
        let stopped = |source| SetupError::Step {
            number,
            of,
            step: step.name(),
            source,
        };
        cx.say(&format!("step {number} of {of}: {}", step.name()));
        match step.state(cx).map_err(stopped)? {
            StepState::Done(note) => {
                cx.say(&format!("  already done: {note}"));
                if cx.mode != Mode::DryRun && cx.service_side != ServiceSide::Ready {
                    cx.read_state().map_err(|e| stopped(StepError::from(e)))?;
                }
            }
            StepState::Todo(lines) if cx.mode == Mode::DryRun => {
                for line in lines {
                    cx.say(&format!("  would: {line}"));
                }
            }
            StepState::Todo(_) => {
                step.run(cx).map_err(stopped)?;
                // A state that cannot be read now is this step's doing, or
                // was found by it: it is named as where the run stopped.
                cx.read_state().map_err(|e| stopped(StepError::from(e)))?;
            }
        }
        if through == Some(step.name()) {
            match steps.get(number) {
                Some(next) => cx.say(&format!(
                    "Stopped after {}, as --through asked. Next is step {} of {of}, {}: \
                     `tapectl setup --system` goes on from there.",
                    step.name(),
                    number + 1,
                    next.name()
                )),
                None => cx.say(&format!("{} is the last step.", step.name())),
            }
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::host::{Account, Call, FakeHost, FileStat, Output};
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const SECRET: &str = "AGE-SECRET-KEY-PQ-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ";

    /// What a test's step does when it runs.
    type Body = Box<dyn Fn(&mut Cx) -> Result<(), StepError>>;

    /// A step that is done when `done` says so of the archive, and that
    /// notes each call in `calls`.
    struct TestStep {
        name: &'static str,
        done: fn(&ArchiveState) -> bool,
        body: Body,
        calls: Rc<RefCell<Vec<String>>>,
    }

    impl Step for TestStep {
        fn name(&self) -> &'static str {
            self.name
        }

        fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
            self.calls.borrow_mut().push(format!("state {}", self.name));
            Ok(if (self.done)(&cx.state) {
                StepState::Done(format!("{} is there", self.name))
            } else {
                StepState::Todo(vec![format!("make {}", self.name)])
            })
        }

        fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
            self.calls.borrow_mut().push(format!("run {}", self.name));
            (self.body)(cx)
        }
    }

    /// A host, its record, and what a run is told.
    struct World {
        host: FakeHost,
        transcript: Transcript,
        facts: Facts,
        flags: SystemFlags,
        arguments: Vec<String>,
        source: HomeSource,
        mode: Mode,
        input: &'static str,
        calls: Rc<RefCell<Vec<String>>>,
    }

    impl World {
        /// A host the package is installed on, whose archive's state is
        /// `states`, one after another, the last repeating.
        fn new(states: &[ArchiveState]) -> World {
            let transcript = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(transcript.clone());
            host.with_user(Account {
                name: SERVICE_USER.into(),
                uid: 990,
                gid: 990,
                home: "/var/lib/tapectl".into(),
                shell: "/usr/sbin/nologin".into(),
            });
            host.with_stat("/usr/bin/tapectl", FileStat::file(0, 0, 0o755));
            host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            for state in states {
                host.script_service(&STATE_ARGS, Output::ok(state.to_json()));
            }
            World {
                host,
                transcript,
                facts: Facts {
                    user: "op".into(),
                    euid: 1000,
                    user_home: "/home/op".into(),
                    groups: vec!["op".into()],
                    path_var: "".into(),
                    unit_dir: "/nonexistent".into(),
                    by_id_dir: "/nonexistent".into(),
                    tapectl_exe: "/usr/bin/tapectl".into(),
                    stdin_is_terminal: true,
                    linger: false,
                },
                flags: SystemFlags::default(),
                arguments: vec!["setup".into(), "--system".into()],
                source: HomeSource::Default,
                mode: Mode::Ask,
                input: "",
                calls: Rc::default(),
            }
        }

        fn step(
            &self,
            name: &'static str,
            done: fn(&ArchiveState) -> bool,
            body: impl Fn(&mut Cx) -> Result<(), StepError> + 'static,
        ) -> Box<dyn Step> {
            Box::new(TestStep {
                name,
                done,
                body: Box::new(body),
                calls: self.calls.clone(),
            })
        }

        fn run(&mut self, steps: &[Box<dyn Step>]) -> Result<(), SetupError> {
            run_these(
                steps,
                &self.flags,
                Invocation {
                    arguments: &self.arguments,
                    cwd: Path::new("/home/op"),
                    home_source: &self.source,
                    build: "2.6.0 (test)",
                    version: "2.6.0",
                },
                &SystemPlaces::host(),
                &self.facts,
                self.mode,
                &mut self.host,
                &self.transcript,
                &mut self.input.as_bytes(),
            )
        }

        fn step_calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }

        /// What was handed to `setup-service log`, in order.
        fn logged(&self) -> Vec<String> {
            self.host
                .calls()
                .iter()
                .filter_map(|call| match call {
                    Call::ServiceInput { args, input } if args == &LOG_ARGS => Some(input.clone()),
                    _ => None,
                })
                .collect()
        }

        /// Every call but the state read and the log.
        fn changing_calls(&self) -> Vec<Call> {
            self.host
                .calls()
                .iter()
                .filter(|call| {
                    !matches!(call, Call::Service { args } if args == &STATE_ARGS)
                        && !matches!(call, Call::ServiceInput { args, .. } if args == &LOG_ARGS)
                })
                .cloned()
                .collect()
        }
    }

    fn nothing() -> ArchiveState {
        ArchiveState::default()
    }

    /// An archive with a config and no more.
    fn configured() -> ArchiveState {
        ArchiveState {
            config: ConfigState::Loaded(Box::default()),
            ..ArchiveState::default()
        }
    }

    fn has_config(state: &ArchiveState) -> bool {
        state.config.facts().is_some()
    }

    fn never(_: &ArchiveState) -> bool {
        false
    }

    #[test]
    fn a_done_step_is_skipped_with_its_note() {
        let mut world = World::new(&[configured()]);
        let steps = [
            world.step("config", has_config, |_| panic!("it is done")),
            world.step("last", never, |_| Ok(())),
        ];
        world.run(&steps).unwrap();
        assert_eq!(
            world.step_calls(),
            ["state config", "state last", "run last"]
        );
        let lines = world.transcript.lines();
        assert!(lines.contains(&"step 1 of 2: config".to_string()));
        assert!(lines.contains(&"  already done: config is there".to_string()));
        assert!(lines.contains(&"step 2 of 2: last".to_string()));
    }

    #[test]
    fn the_state_is_read_again_after_each_step_that_ran() {
        // What step one makes is what tells step two that it is done.
        let mut world = World::new(&[nothing(), configured()]);
        let steps = [
            world.step("one", has_config, |cx| {
                assert!(!has_config(&cx.state));
                Ok(())
            }),
            world.step("two", has_config, |_| panic!("step one did it")),
        ];
        world.run(&steps).unwrap();
        assert_eq!(world.step_calls(), ["state one", "run one", "state two"]);
        let reads = world
            .host
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Service { args } if args == &STATE_ARGS))
            .count();
        assert_eq!(reads, 2, "once at the start, once after step one");
    }

    #[test]
    fn a_dry_run_prints_what_each_step_would_do_and_changes_nothing() {
        let mut world = World::new(&[nothing()]);
        world.mode = Mode::DryRun;
        world.facts.stdin_is_terminal = false;
        let steps = [
            world.step("one", never, |_| panic!("a dry run runs no step")),
            world.step("two", never, |_| panic!("a dry run runs no step")),
        ];
        world.run(&steps).unwrap();
        assert_eq!(world.step_calls(), ["state one", "state two"]);
        // The state was read, once, and that is all that was run: no log.
        assert_eq!(
            world.host.calls(),
            [Call::Service {
                args: STATE_ARGS.map(String::from).to_vec()
            }]
        );
        let lines = world.transcript.lines();
        assert!(lines.contains(&"  would: make one".to_string()));
        assert!(lines.contains(&"  would: make two".to_string()));
    }

    #[derive(Debug, PartialEq, thiserror::Error)]
    #[error("the volume is not mounted")]
    struct NotMounted;

    #[test]
    fn a_steps_error_stops_the_run_and_names_the_step() {
        let mut world = World::new(&[nothing()]);
        let steps = [
            world.step("one", never, |_| Ok(())),
            world.step("two", never, |_| Err(StepError::refused(NotMounted))),
            world.step("three", never, |_| panic!("the run stopped at two")),
        ];
        let err = world.run(&steps).unwrap_err();
        let said = err.to_string();
        assert!(said.contains("step 2 of 3, two"), "{said}");
        assert!(said.contains("run it again to go on"), "{said}");
        let SetupError::Step {
            number: 2,
            of: 3,
            step: "two",
            source,
        } = err
        else {
            panic!("{err:?}");
        };
        assert_eq!(source.refusal::<NotMounted>(), Some(&NotMounted));
        assert_eq!(
            world.step_calls(),
            ["state one", "run one", "state two", "run two"]
        );
        // The log has the run and why it stopped.
        let logged = world.logged();
        assert_eq!(logged.len(), 2);
        assert!(
            logged[1].contains("the volume is not mounted"),
            "{logged:?}"
        );
    }

    #[test]
    fn a_state_that_cannot_be_read_after_a_step_names_that_step() {
        let broken = ArchiveState {
            config: ConfigState::DoesNotLoad {
                why: "unknown field `stagin`".into(),
            },
            ..ArchiveState::default()
        };
        let mut world = World::new(&[nothing(), nothing(), broken]);
        let steps = [
            world.step("one", never, |_| Ok(())),
            world.step("two", never, |_| Ok(())),
            world.step("three", never, |_| panic!("the run stopped at two")),
        ];
        let err = world.run(&steps).unwrap_err();
        let said = err.to_string();
        assert!(said.contains("step 2 of 3, two"), "{said}");
        assert!(said.contains("unknown field `stagin`"), "{said}");
        assert!(
            said.contains("What the steps before it did is kept"),
            "{said}"
        );
        let SetupError::Step {
            source: StepError::State(source),
            ..
        } = err
        else {
            panic!("{err:?}");
        };
        assert!(matches!(*source, SetupError::ConfigDoesNotLoad { .. }));
    }

    #[test]
    fn the_log_gets_the_first_line_first_and_the_transcript_last() {
        let mut world = World::new(&[nothing()]);
        world.arguments = vec!["setup".into(), "--system".into(), "--yes".into()];
        world
            .host
            .script_root(&["systemctl", "daemon-reload"], Output::ok("root said\n"));
        world.host.script_service_terminal(&["init"], 0);
        let steps = [world.step("one", never, |cx| {
            cx.root_ok(&["systemctl", "daemon-reload"], "new units")?;
            cx.host.service_terminal(&["init"])?;
            cx.say("  made");
            Ok(())
        })];
        world.run(&steps).unwrap();
        // The guarantees ledger's G20: the first call is the log's.
        let Call::ServiceInput { args, input } = &world.host.calls()[0] else {
            panic!("{:?}", world.host.calls());
        };
        assert_eq!(args, &LOG_ARGS);
        assert!(input.contains("`tapectl setup --system --yes`"), "{input}");
        assert!(input.contains("2.6.0 (test)"), "{input}");
        assert!(input.contains("answers file: not given"), "{input}");
        assert!(input.ends_with('\n') && input.lines().count() == 1);

        let logged = world.logged();
        assert_eq!(logged.len(), 2);
        let last = world.host.calls().last().unwrap();
        assert!(matches!(last, Call::ServiceInput { .. }), "{last:?}");
        for line in [
            "step 1 of 1: one\n",
            "+ sudo systemctl daemon-reload\n",
            "config.toml init\n",
            "  made\n",
        ] {
            assert!(logged[1].contains(line), "{line:?} in {}", logged[1]);
        }
        // What a command printed is not in it unless a step says it.
        assert!(!logged[1].contains("root said"));
    }

    #[test]
    fn a_refused_run_is_in_the_log_too() {
        let mut world = World::new(&[nothing()]);
        world.flags.backup_dir = Some("backups".into());
        world
            .arguments
            .extend(["--backup-dir".into(), "backups".into()]);
        let steps = [world.step("one", never, |_| panic!("no step runs"))];
        assert!(matches!(
            world.run(&steps),
            Err(SetupError::Answers(AnswersError::Value(
                ValueError::NotAbsolute { .. }
            )))
        ));
        assert!(world.step_calls().is_empty());
        let logged = world.logged();
        assert!(logged[0].contains("--backup-dir backups"), "{logged:?}");
        assert!(logged[1].contains("must be an absolute path"), "{logged:?}");
        assert_eq!(world.changing_calls(), []);
    }

    /// The guarantees ledger's G5.
    #[test]
    fn a_secret_given_as_an_answer_reaches_no_line_and_no_log() {
        for mode in [Mode::Yes, Mode::DryRun] {
            let mut world = World::new(&[nothing()]);
            world.mode = mode;
            world.flags.adopt_keys_from = Some(SECRET.into());
            world
                .arguments
                .extend(["--adopt-keys-from".into(), SECRET.into()]);
            let steps = [world.step("one", never, |_| panic!("no step runs"))];
            let err = world.run(&steps).unwrap_err();
            assert!(matches!(
                err,
                SetupError::Answers(AnswersError::Value(ValueError::SecretKey { .. }))
            ));
            let everywhere = format!(
                "{err} {err:?} {:?} {:?}",
                world.host.calls(),
                world.transcript.lines()
            );
            assert!(!everywhere.contains("PQ-1Q"), "{everywhere}");
        }
        // Typed at a question, too.
        let mut world = World::new(&[nothing()]);
        world.input = concat!(
            "AGE-SECRET-KEY-PQ-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
            "\n"
        );
        let steps = [world.step("one", never, |cx| {
            cx.ask_text("The key", None, "--escrow-public-key")
                .map(|_| ())
        })];
        let err = world.run(&steps).unwrap_err();
        let SetupError::Step { source, .. } = &err else {
            panic!("{err:?}");
        };
        assert!(matches!(
            source,
            StepError::Value(ValueError::SecretKey { .. })
        ));
        assert!(!format!("{err} {:?}", world.host.calls()).contains("PQ-1Q"));
    }

    /// The guarantees ledger's G4: in every mode, and no command that
    /// changes something is run.
    #[test]
    fn a_config_that_does_not_load_stops_the_run_and_is_left_alone() {
        let broken = ArchiveState {
            config: ConfigState::DoesNotLoad {
                why: "unknown field `stagin`".into(),
            },
            ..ArchiveState::default()
        };
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            let mut world = World::new(std::slice::from_ref(&broken));
            world.mode = mode;
            let steps = [world.step("one", never, |_| panic!("no step runs"))];
            let err = world.run(&steps).unwrap_err();
            assert!(err.to_string().contains("config check"), "{err}");
            let SetupError::ConfigDoesNotLoad { config, why } = err else {
                panic!("{err:?}");
            };
            assert_eq!(config, Path::new("/etc/tapectl/config.toml"));
            assert_eq!(why, "unknown field `stagin`");
            assert!(world.step_calls().is_empty());
            assert_eq!(world.changing_calls(), []);
            assert!(world.host.installed().is_empty());
        }
    }

    #[test]
    fn through_stops_after_the_step_it_names_and_says_what_is_next() {
        let mut world = World::new(&[nothing()]);
        world.flags.through = Some("one".into());
        let steps = [
            world.step("one", never, |_| Ok(())),
            world.step("two", never, |_| panic!("--through one")),
        ];
        world.run(&steps).unwrap();
        assert_eq!(world.step_calls(), ["state one", "run one"]);
        let said = world.transcript.text();
        assert!(said.contains("Next is step 2 of 2, two"), "{said}");
        // A name that is no step's is refused before the first.
        let mut world = World::new(&[nothing()]);
        world.flags.through = Some("three".into());
        let steps = [world.step("one", never, |_| panic!("no step runs"))];
        assert!(matches!(
            world.run(&steps),
            Err(SetupError::NoSuchStep { name, steps }) if name == "three" && steps == ["one"]
        ));
    }

    #[test]
    fn root_another_home_and_no_terminal_are_refused_before_anything_is_run() {
        let refused = |change: fn(&mut World)| {
            let mut world = World::new(&[nothing()]);
            change(&mut world);
            let err = world.run(&[]).unwrap_err();
            assert_eq!(world.host.calls(), []);
            err
        };
        assert!(matches!(
            refused(|w| w.facts.euid = 0),
            SetupError::RunAsRoot
        ));
        assert!(matches!(
            refused(|w| w.facts.stdin_is_terminal = false),
            SetupError::NotATerminal
        ));
        for (source, flag) in [
            (HomeSource::HomeFlag, "--home"),
            (HomeSource::TapectlHomeEnv, "TAPECTL_HOME"),
            (HomeSource::ConfigFlag, "--config"),
        ] {
            let mut world = World::new(&[nothing()]);
            world.source = source;
            assert!(matches!(
                world.run(&[]),
                Err(SetupError::AnotherHomeNamed { named, .. }) if named == flag
            ));
            assert_eq!(world.host.calls(), []);
        }
        // Under --yes and in a dry run there is no question to answer.
        let mut world = World::new(&[nothing()]);
        world.facts.stdin_is_terminal = false;
        world.mode = Mode::Yes;
        world.run(&[]).unwrap();
    }

    #[test]
    fn a_host_without_the_package_still_reaches_the_step_that_names_it() {
        let mut world = World::new(&[]);
        world.host.remove(Path::new("/usr/bin/tapectl"));
        let steps = [world.step("host", never, |cx| {
            assert_eq!(cx.state, ArchiveState::default());
            Err(StepError::refused(NotMounted))
        })];
        assert!(matches!(
            world.run(&steps),
            Err(SetupError::Step { number: 1, .. })
        ));
        assert_eq!(world.host.calls(), [], "nobody could be asked");
    }

    /// Step 1's correction, on a host whose `/etc/tapectl` is not the service
    /// user's: `chown`, which makes it so.
    const CHOWN: [&str; 3] = ["chown", "tapectl:tapectl-ops", "/etc/tapectl"];

    /// A host whose `/etc/tapectl` is `folder`, until [`CHOWN`] is run.
    fn with_config_folder(states: &[ArchiveState], folder: Option<FileStat>) -> World {
        let mut world = World::new(states);
        world.host.remove(Path::new("/etc/tapectl"));
        if let Some(folder) = folder {
            world.host.with_stat("/etc/tapectl", folder);
        }
        world.host.script_root(&CHOWN, Output::ok(""));
        world
            .host
            .root_makes(&CHOWN, "/etc/tapectl", FileStat::dir(990, 989, 0o2750));
        world
    }

    /// home2: `first-run.sh` made `/etc/tapectl` as root, and the service
    /// user's program answers only its owner.
    #[test]
    fn a_config_folder_that_is_roots_or_missing_reaches_the_step_that_corrects_it() {
        for (folder, side) in [
            (
                Some(FileStat::dir(0, 0, 0o755)),
                ServiceSide::ConfigFolderNotOwned { owner: 0 },
            ),
            (None, ServiceSide::NoConfigFolder),
            (
                Some(FileStat::file(990, 989, 0o640)),
                ServiceSide::NoConfigFolder,
            ),
        ] {
            let mut world = with_config_folder(&[nothing()], folder);
            let steps = [
                world.step("host", never, move |cx| {
                    assert_eq!(cx.service_side, side);
                    assert_eq!(cx.state, ArchiveState::default());
                    cx.root_ok(&CHOWN, "")?;
                    Ok(())
                }),
                world.step("two", never, |cx| {
                    assert_eq!(cx.service_side, ServiceSide::Ready);
                    Ok(())
                }),
            ];
            world.run(&steps).unwrap();
            assert_eq!(
                world.step_calls(),
                ["state host", "run host", "state two", "run two"]
            );
            // Nothing was asked of the service user before it could answer,
            // and the log still has the run's first line, first.
            assert!(matches!(&world.host.calls()[0], Call::Root { .. }));
            let logged = world.logged();
            assert_eq!(logged.len(), 1);
            assert!(
                logged[0].starts_with("=== ")
                    && logged[0].lines().next().unwrap().contains("setup --system"),
                "{logged:?}"
            );
            assert!(logged[0].contains(&side.to_string()), "{logged:?}");
        }
        // A dry run shows every step.
        let mut world = with_config_folder(&[], None);
        world.mode = Mode::DryRun;
        let steps = [
            world.step("host", never, |_| panic!("a dry run")),
            world.step("two", never, |_| panic!("a dry run")),
        ];
        world.run(&steps).unwrap();
        assert_eq!(world.host.calls(), []);
    }

    /// An empty state is step 1's alone: no later step may take "could not
    /// be asked" for "there is no archive".
    #[test]
    fn no_step_after_the_first_runs_while_the_state_is_not_known() {
        for done in [true, false] {
            let mut world = with_config_folder(&[], Some(FileStat::dir(0, 0, 0o755)));
            let is_done: fn(&ArchiveState) -> bool = if done { |_| true } else { never };
            let steps = [
                world.step("host", is_done, |cx| {
                    cx.say("  left as it is");
                    Ok(())
                }),
                world.step("two", never, |_| panic!("the state is not known")),
            ];
            let err = world.run(&steps).unwrap_err();
            let SetupError::Step {
                number: 1,
                source: StepError::State(source),
                ..
            } = err
            else {
                panic!("{err:?}");
            };
            assert!(matches!(
                *source,
                SetupError::ServiceSideNotReady {
                    side: ServiceSide::ConfigFolderNotOwned { owner: 0 }
                }
            ));
            assert!(!world.step_calls().contains(&"state two".to_string()));
            // No one could write the log, and that is said.
            assert!(world.logged().is_empty());
            let said = world.transcript.text();
            assert!(
                said.contains("is not in /var/log/tapectl/setup.log"),
                "{said}"
            );
        }
    }

    /// The answers were settled with nothing known of the host, so an archive
    /// that turns up once the folder is corrected stops the run (#502).
    #[test]
    fn an_archive_found_only_after_step_one_stops_the_run() {
        let mut world = with_config_folder(&[configured()], Some(FileStat::dir(0, 0, 0o755)));
        let steps = [
            world.step("host", never, |cx| cx.root_ok(&CHOWN, "").map(|_| ())),
            world.step("two", never, |_| panic!("the answers know no archive")),
        ];
        let err = world.run(&steps).unwrap_err();
        assert!(err.to_string().contains("same command again"), "{err}");
        assert!(matches!(
            err,
            SetupError::Step { number: 1, source: StepError::State(source), .. }
                if matches!(*source, SetupError::ArchiveFoundLate { .. })
        ));
    }

    #[test]
    fn a_state_that_cannot_be_had_and_a_sudo_that_needs_a_password_stop_it() {
        let mut world = World::new(&[]);
        world
            .host
            .script_service(&STATE_ARGS, Output::exited(1, ""));
        assert!(matches!(
            world.run(&[]),
            Err(SetupError::NoState { status: 1, .. })
        ));
        let mut world = World::new(&[]);
        world.host.script_service(&STATE_ARGS, Output::ok("hello"));
        assert!(matches!(world.run(&[]), Err(SetupError::NotTheDocument(_))));
        let mut world = World::new(&[nothing()]);
        world.mode = Mode::Yes;
        world.host.set_password_needed(true);
        assert!(matches!(
            world.run(&[]),
            Err(SetupError::Host(HostError::SudoNeedsPassword { .. }))
        ));
        assert_eq!(world.host.calls().len(), 1);
    }

    #[test]
    fn a_log_that_cannot_be_written_is_said_and_stops_nothing() {
        let mut world = World::new(&[nothing()]);
        world
            .host
            .script_service_input(&LOG_ARGS, Output::exited(1, ""));
        let steps = [world.step("one", never, |_| Ok(()))];
        world.run(&steps).unwrap();
        assert!(world
            .transcript
            .text()
            .contains("/var/log/tapectl/setup.log was not written"));
    }

    #[test]
    fn the_host_s_recorded_answers_file_holds_before_the_first_step() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("host.toml");
        std::fs::write(&file, "backup-dir = \"/srv/from-file\"\n").unwrap();
        let file = file.to_str().unwrap().to_string();
        let defaults = format!("TAPECTL_BACKUP_DIR=/srv/old\nTAPECTL_SETUP_ANSWERS={file}\n");
        let run = |answers: Option<&str>, expected: &'static str| {
            let mut world = World::new(&[nothing()]);
            world.host.with_file("/etc/default/tapectl", &*defaults);
            world.flags.answers = answers.map(String::from);
            let steps = [world.step("one", never, move |cx| {
                assert_eq!(cx.answers.backup_dir.value.as_str(), expected);
                assert_eq!(cx.answers.on_host.backup_dir.as_deref(), Some("/srv/old"));
                Ok(())
            })];
            (world.run(&steps), world.step_calls())
        };
        let (result, calls) = run(None, "");
        assert!(matches!(
            result,
            Err(SetupError::Answers(
                AnswersError::RecordedAnswersNotGiven { recorded }
            )) if recorded == file
        ));
        assert!(calls.is_empty());
        run(Some(&file), "/srv/from-file").0.unwrap();
        // #502: with no file the host's own folder stays, not the default.
        run(Some("none"), "/srv/old").0.unwrap();

        // One that is there and cannot be read is not "nothing recorded".
        let mut world = World::new(&[nothing()]);
        world
            .host
            .with_stat("/etc/default/tapectl", FileStat::file(0, 0, 0o600));
        assert!(matches!(
            world.run(&[]),
            Err(SetupError::DefaultsFileUnreadable { .. })
        ));
        // Nor is one whose folder this account cannot enter.
        let mut world = World::new(&[nothing()]);
        world.host.close_dir("/etc/default");
        assert!(matches!(
            world.run(&[]),
            Err(SetupError::DefaultsFileUnreadable { .. })
        ));
    }

    #[test]
    fn questions_and_answers_are_in_the_record() {
        let mut world = World::new(&[nothing()]);
        world.input = "/srv/state\nn\n\n";
        let steps = [world.step("one", never, |cx| {
            let state = cx.ask_text("The state folder", Some("/var/lib/tapectl"), "--state")?;
            assert_eq!(state.as_deref(), Some("/srv/state"));
            assert!(!cx.confirm("Make it?", true)?);
            assert!(cx.consent(&["sudo mkdir /srv/state".into()], "Run this as root?")?);
            Ok(())
        })];
        world.run(&steps).unwrap();
        let said = world.transcript.text();
        for line in [
            "  The state folder: /srv/state\n",
            "  Make it?: no\n",
            "    sudo mkdir /srv/state\n",
            "  Run this as root?: yes\n",
        ] {
            assert!(said.contains(line), "{line:?} in {said}");
        }
    }

    #[test]
    fn the_thirteen_steps_are_named_in_order_and_none_is_built() {
        let steps = steps::all();
        let names: Vec<&str> = steps.iter().map(|step| step.name()).collect();
        assert_eq!(
            names,
            [
                "host",
                "tools",
                "places",
                "drive",
                "keys",
                "host-values",
                "locations",
                "tenants",
                "kit",
                "timers",
                "check",
                "rehearsal",
                "next"
            ]
        );
        let mut world = World::new(&[nothing()]);
        world.mode = Mode::DryRun;
        world.run(&steps).unwrap();
        let said = world.transcript.text();
        assert!(said.contains("step 13 of 13: next\n"), "{said}");
        assert_eq!(said.matches("  would: not built yet\n").count(), 9);

        let mut world = World::new(&[nothing()]);
        let err = world.run(&steps).unwrap_err();
        assert!(matches!(
            err,
            SetupError::Step {
                number: 1,
                of: 13,
                source: StepError::NotBuilt { step: "host" },
                ..
            }
        ));
    }
}
