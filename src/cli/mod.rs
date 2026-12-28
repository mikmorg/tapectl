pub mod archive_set;
pub mod audit;
pub mod backend;
pub mod cartridge;
pub mod catalog;
pub mod collection;
pub mod config;
pub mod consent;
pub mod db;
pub mod drill;
pub mod drive;
pub mod export;
pub mod host;
pub mod key;
pub mod location;
pub mod rehearse;
/// Test support for remedy strings (#468): a message that tells the operator
/// to run a command is only right if the CLI's own definition accepts that
/// command line, and a substring pin cannot say so.
#[cfg(test)]
pub(crate) mod remedy_commands;
pub mod report;
pub mod restore;
pub mod setup;
pub mod snapshot;
pub mod stage;
pub mod staging;
pub mod status;
pub mod tenant;
/// Tests that drive several commands together, and the fixtures the noun
/// modules' tests share (A6: what was left of `operations.rs`).
#[cfg(test)]
pub(crate) mod test_support;
pub mod unit;
pub mod volume;

use clap::{Parser, Subcommand};

// `--version` prints the build identity (`build_info::VERSION`: package
// version, commit, build day), not the bare package version — ADR-0012,
// 2026-09-24 amendment, item 1. `examples/gen_man.rs` overrides it back to
// the package version so the committed man pages do not churn per commit.
// (A `///` comment here would become clap's long_about and land in the man
// page's DESCRIPTION — keep this a plain comment.)
/// tapectl — Multi-Tenant Archival Storage Management System
#[derive(Parser, Debug)]
#[command(
    name = "tapectl",
    version = crate::build_info::VERSION,
    about,
    after_long_help = ROOT_AFTER_LONG_HELP
)]
pub struct Cli {
    /// Output in JSON format, errors included
    ///
    /// Under it an error is one JSON document on stdout, `{"error": …,
    /// "exit_code": N}`, and the exit code is the command's own. Two
    /// commands print their payload as it is, with or without the flag:
    /// `key export` (the public key, one line) and `completions` (the
    /// script).
    #[arg(long, global = true, help_heading = GLOBAL_OPTIONS)]
    pub json: bool,

    /// Show what would be done without making changes
    ///
    /// Commands that cannot preview refuse the flag rather than ignore it.
    #[arg(long, short = 'n', global = true, help_heading = GLOBAL_OPTIONS)]
    pub dry_run: bool,

    /// Debug tracing on stderr
    ///
    /// Raises the log level to DEBUG (never lowers a `[logging] level` set
    /// higher); it never changes what a command does or prints on stdout.
    #[arg(long, short, global = true, help_heading = GLOBAL_OPTIONS)]
    pub verbose: bool,

    /// No live progress on stderr
    ///
    /// Long operations still write their session log under <home>/logs/, or
    /// the folder that `[paths] logs` in config.toml names:
    /// stage create, stage for-location, collection run, volume init, write,
    /// resume, verify, read-slices, compact-read, restore (not a dry run),
    /// and cartridge erase.
    #[arg(long, short, global = true, help_heading = GLOBAL_OPTIONS)]
    pub quiet: bool,

    /// Answer yes to the confirmation prompts of risks you may accept
    ///
    /// It never reaches a refusal: what is refused is a fact, not a risk to
    /// accept (ADR-0008, Tier 3). A command's own --force either confirms
    /// its prompt in advance, as --yes does, or overrides something --yes
    /// cannot reach; its help says which.
    #[arg(long, short, global = true, help_heading = GLOBAL_OPTIONS)]
    pub yes: bool,

    /// Path to config file
    ///
    /// NOTE: on its own this ALSO relocates the whole tapectl home to the
    /// config file's parent directory — database, keys, staging, stage
    /// reports.
    /// That is how every test harness gets an isolated home, so it still
    /// works, but it is surprising enough that it now warns. Use --home
    /// when you mean "operate on a different archive", and --config only
    /// to point at a config file inside that home. A config file with a
    /// [paths] table names its own archive: nothing is relocated.
    #[arg(long, global = true, help_heading = GLOBAL_OPTIONS)]
    pub config: Option<String>,

    /// tapectl home directory: database, keys, catalogs, stage-reports, logs
    ///
    /// The home is the first of: --home; TAPECTL_HOME; the directory of
    /// --config; this account's ~/.tapectl, when it exists; when the account
    /// has none of its own, the archive of the system config
    /// /etc/tapectl/config.toml (TAPECTL_SYSTEM_CONFIG names another file),
    /// then the home named by the home pointer /etc/tapectl/home
    /// (TAPECTL_HOME_POINTER names another file); else
    /// ~/.tapectl, where `tapectl init` makes a new one. The config file is
    /// <home>/config.toml unless --config names another. A `[paths]` table in
    /// it puts the database, keys and stage reports in the folder `state`
    /// names, and the logs in the one `logs` names. `tapectl status`
    /// and `tapectl config check` name the home in use and the rule that
    /// chose it.
    ///
    /// As root neither of those two files is read, and on a host that has one
    /// tapectl refuses unless --home or TAPECTL_HOME names the home: the
    /// service user's commands run through `tapectl-op`.
    #[arg(long, global = true, help_heading = GLOBAL_OPTIONS)]
    pub home: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

/// The three global flags a command acts on, `--json`, `--dry-run` and
/// `--yes`, as one value. Built once from the parsed [`Cli`] by
/// [`Cli::globals`] and passed whole, so a call names each flag by field and
/// two flags cannot trade places as loose `bool`s could (review finding A14).
/// A command that reads only some of them ignores the rest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Globals {
    /// `--json`: output, errors included, as JSON documents.
    pub json: bool,
    /// `--dry-run`: show what would be done and change nothing.
    pub dry_run: bool,
    /// `--yes`: answer yes to the confirmation prompts of acceptable risks.
    pub yes: bool,
}

impl Cli {
    /// The global flags this line set, as one [`Globals`].
    pub fn globals(&self) -> Globals {
        Globals {
            json: self.json,
            dry_run: self.dry_run,
            yes: self.yes,
        }
    }
}

/// The heading the global options are listed under, after a command's own
/// (ADR-0012 item 211).
pub const GLOBAL_OPTIONS: &str = "Global options";

/// The end of `tapectl --help`: the exit codes every command shares, and
/// where a command's own are (ADR-0012 item 212).
const ROOT_AFTER_LONG_HELP: &str = "\
Exit status: 0 = done; 2 = an error, a usage error included; 75 = the catalog was busy, run it \
again. A command with codes of its own (audit, host check, config check, db fsck, volume verify, \
cartridge erase, the commands that write a tape, the drive commands) names them in its own \
--help, and the CLI reference has every code in one table.";

/// What `tapectl -h` lists, and `tapectl --help` lists first: the commands of
/// an ordinary session, then those of the yearly round and of a write that
/// stopped, each by its path. Its text is the command's own about.
pub const EVERYDAY: &[(&str, &[&str])] = &[
    (
        "Every session",
        &[
            "status",
            "collection sync",
            "collection run",
            "volume write",
            "drive eject",
            "audit",
            "db backup",
        ],
    ),
    (
        "Each year, and after a stop",
        &[
            "volume verify",
            "key escrow-kit",
            "drill record",
            "volume resume",
            "restore unit",
            "restore file",
        ],
    ),
];

/// The commands a group's help lists in its second block, under
/// [`RARE_HEADING`], by path. They are ordinary commands: the man pages, the
/// CLI reference and the completions list them with the others.
pub const RARE: &[&str] = &[
    "volume retire",
    "volume unretire",
    "volume read-slices",
    "volume compact-read",
    "volume compact-finish",
    "volume deposit",
    "volume import",
    "report cartridge-health",
    "report capacity",
    "report age",
    "report events",
    "report compaction-candidates",
    "report reclaimable",
    "report failed-stages",
    "report dirty",
    "cartridge register",
    "cartridge retire",
    "cartridge unretire",
    "cartridge mark-erased",
    "cartridge edit",
    "cartridge relabel",
    "cartridge journal",
    "unit discover",
    "unit export",
    "unit tag",
    "unit remove",
    "snapshot diff",
    "snapshot delete",
    "snapshot purge",
    "snapshot mark-reclaimable",
    "stage for-location",
    "key generate",
    "key rotate",
    "key import",
    "db export",
    "db import",
    "db settle-import",
    "db stats",
    "catalog stats",
    "catalog rebuild",
    "drive poll",
    "drive cleaning-cartridge",
];

/// The heading of a group's second block of commands ([`RARE`]).
pub const RARE_HEADING: &str = "Rare, recovery and maintenance";

/// The top-level help's groups: by job, in workflow order (ADR-0012 item
/// 211). Every visible top-level command is in exactly one group and no
/// hidden one is in any (`tests/help_text.rs` holds it to the tree);
/// `tapectl --help` lists them in this order, below [`EVERYDAY`].
pub const HELP_GROUPS: &[(&str, &[&str])] = &[
    (
        "Set up",
        &[
            "setup",
            "init",
            "tenant",
            "key",
            "location",
            "archive-set",
            "config",
            "host",
            "rehearse",
        ],
    ),
    ("Sources", &["collection", "unit", "snapshot"]),
    ("Stage and write", &["stage", "volume"]),
    ("Check", &["status", "audit", "report"]),
    ("Restore", &["restore", "drill"]),
    ("Drive and cartridges", &["drive", "cartridge"]),
    (
        "Catalog and maintenance",
        &["catalog", "db", "completions", "help"],
    ),
];

/// The command line tapectl parses: the derived [`Cli`] with its help in
/// layers. `tapectl -h` shows [`EVERYDAY`], `tapectl --help` that and then
/// every command by [`HELP_GROUPS`], and a group with a command of [`RARE`]
/// lists those in a block of their own.
pub fn command() -> clap::Command {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    // Built first, so clap's own `help` command is there to be listed, and
    // the global options are propagated to every subcommand.
    cmd.build();
    let everyday = everyday_block(&cmd);
    let groups = groups_block(&cmd);
    let template = top_help_template(&cmd);
    cmd.before_help(format!("{everyday}Every command, by job:  tapectl --help"))
        .before_long_help(format!("{everyday}{}", groups.trim_end()))
        .help_template(template)
        .mut_subcommands(|sub| hide_global_options(split_rare(sub)))
}

/// The command line the completion scripts are made from: [`Cli`] without
/// its hidden commands, which clap_complete would offer.
pub fn completions_command() -> clap::Command {
    use clap::CommandFactory;
    let full = Cli::command();
    clap::Command::new("tapectl")
        .version(crate::build_info::VERSION)
        .args(full.get_arguments().cloned())
        .subcommands(
            full.get_subcommands()
                .filter(|sub| !sub.is_hide_set())
                .cloned(),
        )
}

/// The global options are listed once, in `tapectl --help` (UX-16, ADR-0012
/// item 339): below the top they are hidden from the help, and parse as
/// before. The man pages and the CLI reference are generated from [`Cli`]
/// itself, so neither changes: each man page keeps its GLOBAL OPTIONS
/// section, and the reference lists them once.
fn hide_global_options(cmd: clap::Command) -> clap::Command {
    cmd.mut_args(|a| if a.is_global_set() { a.hide(true) } else { a })
        .mut_subcommands(hide_global_options)
}

/// Parse `args` (argv, the program name first) as the binary does, with
/// [`command`]'s grouped help.
pub fn try_parse_from(args: &[std::ffi::OsString]) -> Result<Cli, clap::Error> {
    use clap::FromArgMatches;
    let mut cmd = command();
    let mut matches = cmd.try_get_matches_from_mut(args)?;
    Cli::from_arg_matches_mut(&mut matches).map_err(|e| e.format(&mut cmd))
}

/// Whether `args` (argv, the program name first) asks for `--json`, read
/// from the line itself: for the errors raised before clap has parsed it, a
/// removed spelling's refusal and clap's own usage error, which under
/// `--json` are JSON documents too (ADR-0012 item 212, OQ7). Nothing after
/// `--` is read; once the line parses, `Cli::json` decides.
pub fn json_requested(args: &[std::ffi::OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| a.as_os_str() != "--")
        .any(|a| a.as_os_str() == "--json")
}

/// The text of clap's usage error `err` for its JSON document: clap's own
/// message without its `error: ` prefix, the usage and the hint after it
/// kept. A command that needs a subcommand says so first (clap's text for
/// it is the command's whole help).
pub fn usage_error_text(err: &clap::Error) -> String {
    let rendered = err.render().to_string();
    let text = rendered.trim();
    let text = text.strip_prefix("error: ").unwrap_or(text);
    if err.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        let usage = text
            .lines()
            .find(|l| l.starts_with("Usage:"))
            .unwrap_or("Usage:");
        return format!("a subcommand is required ({usage}); --help lists them");
    }
    text.to_string()
}

/// The width the lists of commands are laid out for, the narrowest terminal
/// in use. An about that is longer goes on below its own first word.
const LIST_WIDTH: usize = 80;

/// A list of commands under a heading, each `(name, command)` with its
/// one-line about, the abouts starting at one column (`width` past the name).
fn command_block(
    cmd: &clap::Command,
    heading: &str,
    commands: &[(&str, Option<&clap::Command>)],
    width: usize,
) -> String {
    let styles = cmd.get_styles();
    let header = styles.get_header();
    let literal = styles.get_literal();
    let mut block = format!("{header}{heading}:{header:#}\n");
    for (name, command) in commands {
        let about = command
            .and_then(|c| c.get_about())
            .map(|about| about.to_string())
            .unwrap_or_default();
        let pad = width - name.len();
        block.push_str(&format!("  {literal}{name}{literal:#}{:pad$}  ", ""));
        let start = width + 4;
        let mut at = start;
        for word in about.split_whitespace() {
            let len = word.chars().count();
            if at > start && at + 1 + len > LIST_WIDTH {
                block.push_str(&format!("\n{:start$}", ""));
                at = start;
            } else if at > start {
                block.push(' ');
                at += 1;
            }
            block.push_str(word);
            at += len;
        }
        block.push('\n');
    }
    block.push('\n');
    block
}

/// The blocks of `table`, whose entries are command paths below `cmd`.
fn blocks_of(cmd: &clap::Command, table: &[(&str, &[&str])]) -> String {
    let width = table
        .iter()
        .flat_map(|(_, paths)| paths.iter().map(|p| p.len()))
        .max()
        .unwrap_or(0);
    table
        .iter()
        .map(|(heading, paths)| {
            let commands: Vec<_> = paths
                .iter()
                .map(|path| {
                    let at = path
                        .split(' ')
                        .try_fold(cmd, |at, word| at.find_subcommand(word));
                    (*path, at)
                })
                .collect();
            command_block(cmd, heading, &commands, width)
        })
        .collect()
}

fn everyday_block(cmd: &clap::Command) -> String {
    blocks_of(cmd, EVERYDAY)
}

fn groups_block(cmd: &clap::Command) -> String {
    blocks_of(cmd, HELP_GROUPS)
}

/// clap's default help template with the command list replaced by the text
/// `-h` and `--help` each have of their own (clap's `before_help` and
/// `before_long_help`), and every option (all of them global at the top
/// level, `-h` and `-V` with them) under [`GLOBAL_OPTIONS`].
fn top_help_template(cmd: &clap::Command) -> String {
    let header = cmd.get_styles().get_header();
    format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{{before-help}}\
         {header}{GLOBAL_OPTIONS}:{header:#}\n{{options}}{{after-help}}"
    )
}

/// `group` with its commands listed in two blocks when [`RARE`] names one of
/// them, and unchanged when it names none.
fn split_rare(group: clap::Command) -> clap::Command {
    let prefix = format!("{} ", group.get_name());
    let is_rare = |c: &clap::Command| RARE.contains(&format!("{prefix}{}", c.get_name()).as_str());
    let (rare, common): (Vec<_>, Vec<_>) = group
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| (c.get_name(), Some(c)))
        .partition(|(_, c)| c.is_some_and(is_rare));
    if rare.is_empty() {
        return group;
    }
    let width = rare
        .iter()
        .chain(&common)
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);
    let header = group.get_styles().get_header();
    let template = format!(
        "{{before-help}}{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{}{}\
         {header}Options:{header:#}\n{{options}}{{after-help}}",
        command_block(&group, "Commands", &common, width),
        command_block(&group, RARE_HEADING, &rare, width),
    );
    group.help_template(template)
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Set up tapectl for one drive on your own account, step by step
    ///
    /// For one person with one tape drive on their own Linux account; with
    /// --system, for a host with a service user, below. Each step says what it is about to do, then what it did: the home
    /// (~/.tapectl unless --home names another; a config.toml already there
    /// is kept, never replaced); a staging directory; the
    /// drive, found under /dev/tape/by-id/ with its generation read from its
    /// model (the tape is never opened); the operator's keys and a new escrow
    /// identity, whose secret is printed once on stderr, as `init` prints it,
    /// to copy onto paper, and stored nowhere (under --yes, only with
    /// --mint-escrow; --escrow-public-key adopts one you hold instead); two
    /// locations; a first collection, its units registered on yes; a daily
    /// catalog-backup and a weekly audit timer as systemd user units (files only);
    /// `config check`. Then what needs root, as one
    /// block for you to run (setup never runs sudo), and the commands for the
    /// first two copies.
    ///
    /// A step already done is skipped, so a run that stopped is finished by
    /// running setup again, and a run on a finished home changes nothing.
    /// Each question has its flag; --yes takes every default and refuses a
    /// question that has none, naming its flag; --dry-run says what each step
    /// would do and changes nothing. Without a terminal, setup needs --yes or
    /// --dry-run.
    ///
    /// --system sets up this host's one system archive instead, on a host the
    /// tapectl package is installed on: its config is
    /// /etc/tapectl/config.toml, the service user `tapectl` owns it, and the
    /// members of the group `tapectl-ops` use it through `tapectl-op`. Run it
    /// as yourself, never as root: it shows each command root has to run,
    /// asks, and runs it with sudo. --answers FILE answers the questions from
    /// a file, and a flag given beside it wins.
    #[command(after_long_help = setup::SETUP_AFTER_LONG_HELP)]
    Setup(Box<setup::SetupArgs>),

    /// The service user's half of `setup --system`: not for a person to type
    #[command(hide = true)]
    SetupService {
        #[command(subcommand)]
        action: setup::ServiceAction,
    },

    /// Prove this build on a test cartridge, which it ERASES
    ///
    /// Runs the rehearsal suite with this very program: a year of writing,
    /// verifying and restoring in throwaway homes, on one cartridge that is
    /// erased. The cartridge is named by its serial, which you type and its
    /// own chip must report; one that this host's archive has ever used is
    /// refused, and so is every cartridge while the archive's catalog cannot
    /// be read.
    ///
    /// On a host with the system archive you run it as yourself, never as
    /// root: the drive poll's timer is stopped through sudo and started again
    /// however the rehearsal ends, and the suite runs as the service user. A
    /// pass is recorded for this build on this host. The throwaway homes are
    /// removed after a pass and kept, and named, after a failure.
    #[command(after_long_help = rehearse::REHEARSE_AFTER_LONG_HELP)]
    Rehearse(rehearse::RehearseArgs),

    /// Make a new archive: catalog, config, operator tenant, keys, escrow
    ///
    /// Creates the database, config.toml, the operator tenant with its keys,
    /// and the permanent escrow recipient (ADR-0005), whose secret it prints
    /// once. A config.toml already in the home (restored before init in a
    /// recovery) is kept as it is and never replaced; one that does not load
    /// is refused before anything is made. A home whose keys/ holds key files
    /// and that has no catalog is refused too: its catalog is missing, and the
    /// refusal names the ways to put it back. --no-escrow skips the escrow
    /// recipient; --escrow-public-key adopts an existing one instead of
    /// minting a new identity. It ends with the next steps.
    Init {
        /// Name of the operator tenant (default: the login name)
        ///
        /// Defaults to the login name ($USER), except under a system account
        /// (a uid below UID_MIN in /etc/login.defs, such as a `tapectl`
        /// service user), where it is required: `init` refuses rather than
        /// name the operator after the account.
        #[arg(long)]
        operator: Option<String>,
        /// Do not create the escrow recipient now
        ///
        /// By default `init` generates it (ADR-0005) and prints its secret
        /// once. Use this only when you will adopt an existing escrow
        /// identity with `key import --escrow` instead, or in tests and
        /// tooling that register escrow separately.
        #[arg(long)]
        no_escrow: bool,
        /// Adopt this escrow public key instead of minting one
        ///
        /// An age1pq1… literal, or a path to a .pub file. The disaster-recovery
        /// form: a rebuilt machine adopts the original recipient from the heir
        /// kit's cover sheet so every tape's receipts keep matching.
        #[arg(long, value_name = "KEY_OR_FILE", conflicts_with = "no_escrow")]
        escrow_public_key: Option<String>,
        /// Adopt this age identity file as the operator's key
        ///
        /// The SECRET, used instead of minting a pair, as `tenant add
        /// --adopt-key` does for a tenant: stored byte for byte as
        /// keys/<operator>-primary.age.key, mode 0600, and nothing is minted.
        /// A path only, never a key on the command line. Refused before
        /// anything is created when it is not one post-quantum identity
        /// (AGE-SECRET-KEY-PQ-1…), or when it is the secret of
        /// --escrow-public-key.
        #[arg(long, value_name = "PATH")]
        operator_key: Option<std::path::PathBuf>,
    },

    /// Manage tenants
    Tenant {
        #[command(subcommand)]
        command: tenant::TenantCommands,
    },

    /// Manage encryption keys
    Key {
        #[command(subcommand)]
        command: key::KeyCommands,
    },

    /// Manage archival units
    Unit {
        #[command(subcommand)]
        command: unit::UnitCommands,
    },

    /// Manage collections: folders of units, written in batches
    ///
    /// A collection is a source root whose folders are units (one folder, one
    /// unit); `collection run` stages and writes them a batch at a time.
    Collection {
        #[command(subcommand)]
        command: collection::CollectionCommands,
    },

    /// Manage snapshots
    Snapshot {
        #[command(subcommand)]
        command: snapshot::SnapshotCommands,
    },

    /// Stage snapshots for writing
    Stage {
        #[command(subcommand)]
        command: stage::StageCommands,
    },

    /// Manage volumes and tape operations
    Volume {
        #[command(subcommand)]
        command: volume::VolumeCommands,
    },

    /// Manage physical cartridges
    Cartridge {
        #[command(subcommand)]
        command: cartridge::CartridgeCommands,
    },

    /// Manage archive set policies
    ArchiveSet {
        #[command(subcommand)]
        command: archive_set::ArchiveSetCommands,
    },

    /// Policy compliance audit
    ///
    /// Exit status: 0 = clean. 1 = warnings only. 2 = at least one
    /// violation — and only that. 70 = the audit stopped on an error and
    /// reached no verdict (a database or config error, an unknown --unit, a
    /// mistyped command line). 75 = the catalog was busy; run it again.
    Audit {
        /// Show remediation commands
        #[arg(long)]
        action_plan: bool,
        /// Filter to a specific unit
        #[arg(long)]
        unit: Option<String>,
    },

    /// Browse and search the file catalog
    Catalog {
        #[command(subcommand)]
        command: catalog::CatalogCommands,
    },

    /// Manage storage locations
    Location {
        #[command(subcommand)]
        command: location::LocationCommands,
    },

    /// Record heir drills (RESTORE.sh run with the stock tools)
    Drill {
        #[command(subcommand)]
        command: drill::DrillCommands,
    },

    /// Generate reports
    Report {
        #[command(subcommand)]
        command: report::ReportCommands,
    },

    /// Restore data from volumes
    Restore {
        #[command(subcommand)]
        command: restore::RestoreCommands,
    },

    /// The tape drive: add it, see what is loaded, eject, health, cleanings
    ///
    /// Declare one (`drive add`), what is in it now (`drive status`), eject
    /// it (`drive eject`), its health on a schedule (`drive poll`), its
    /// cleanings (`drive cleaned`).
    Drive {
        #[command(subcommand)]
        command: drive::DriveCommands,
    },

    /// Back up, check, export and inspect the catalog database
    Db {
        #[command(subcommand)]
        command: DbCommands,
    },

    /// Show, check, read and edit config.toml
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },

    /// This host's fitness to feed a tape drive (the quiet-host check)
    Host {
        #[command(subcommand)]
        command: host::HostCommands,
    },

    /// The home screen: the home, what is running, units by state, next steps
    ///
    /// The home and why it was chosen, what is running, the units by state,
    /// the volumes due a verify, and the next commands. The home is named with the rule that chose it (see --home). What is
    /// running and how the last sessions ended come from the session logs:
    /// the live session's phase, progress, rate and ETA, and each recent
    /// session's outcome and phase timings. Then, from the catalog, the units
    /// by state (pending: never archived or dirty; staged, awaiting a write;
    /// under-copied, below their copy floor), the volumes due a verify (no
    /// full readback, or past the verify_interval_days of a unit on them),
    /// and at most three next commands: an interrupted write to resume,
    /// pending units, staged or under-copied units, a volume to verify.
    ///
    /// Under the home it says what `setup` or an upgrade left to finish: an
    /// upgrade by package that is not finished, an escrow secret no one has
    /// said is on paper, and, on a host with the system config, a build that
    /// has not passed `tapectl rehearse` there. In JSON these are
    /// `upgrade_pending` (`null`, or its `from` and `to`),
    /// `escrow_not_confirmed` and `rehearsed`, each `null` where it is not
    /// known or does not apply.
    ///
    /// An account in the home's `[ops] group` reads the session logs but not
    /// the catalog: it is shown the home and the sessions, and is told that
    /// the overview needs the service user (`tapectl-op status`).
    ///
    /// Exit status: 0 = shown (the catalog read, or an `[ops] group` account
    /// shown its part); 2 = the catalog could not be read (not initialized
    /// or damaged); 75 = the catalog was busy, run it again. Either failure
    /// is said on stderr after the home and the sessions.
    #[command(after_long_help = "\
Examples:
  # Where things stand, and the next command
  tapectl status
  # The same as one JSON document; `next` holds the next commands
  tapectl --json status
  # From an operator account, the service user's whole view
  tapectl-op status")]
    Status {
        /// How many finished sessions to show, newest first
        ///
        /// Running sessions are always shown.
        #[arg(long, default_value_t = 5)]
        last: usize,
    },

    /// Print a shell completion script
    ///
    /// `tapectl completions bash` prints the script bash-completion loads;
    /// scripts/install-systemd.sh installs it for `tapectl` and `tapectl-op`.
    /// The script is the whole of stdout: `--json` does not wrap it.
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

/// Database operations.
#[derive(Subcommand, Debug)]
pub enum DbCommands {
    /// Back up the database, and optionally the private key directory
    ///
    /// Prints the size of the copy it wrote, and of the key files when it
    /// copied them (`size_bytes` and `keys_bytes` in `--json`): the catalog
    /// only grows, and the time a backup takes grows with it.
    #[command(after_long_help = "\
Examples:
  # A dated file in a directory on another disk
  tapectl db backup /mnt/backup/
  # A file of your naming, and the private keys beside it (secret)
  tapectl db backup /mnt/usb/tapectl.db --include-keys
  # A dated file, keeping the newest 14 dated copies in the directory
  tapectl db backup /mnt/backup/ --keep 14")]
    Backup {
        /// The backup file to write, or a directory for a dated one
        ///
        /// A directory gets `tapectl-YYYYmmddTHHMMSSZ.db` (the scheduled
        /// backup's name) and must already exist. An existing file is
        /// refused, never overwritten.
        #[arg(value_name = "PATH")]
        path: String,
        /// Also copy the private key directory, beside the backup
        ///
        /// Into a directory beside the backup named for it with its extension
        /// replaced by `.keys`
        /// (`db backup /mnt/usb/tapectl.db` copies the keys to
        /// `/mnt/usb/tapectl.keys/`). Off by default — the database alone
        /// is the common backup case. Private key material copied this way
        /// must be treated as secret wherever the destination ends up (USB
        /// stick, network share, cloud-synced folder, ...).
        #[arg(long)]
        include_keys: bool,
        /// After the copy, keep only the newest N dated backups in PATH
        ///
        /// PATH must be a directory. The copy just written counts first and
        /// is always kept; the older `tapectl-YYYYmmddTHHMMSSZ.db` copies
        /// beyond N are removed, each with its `.keys` directory, and named in
        /// the text output (`--json` does not list them). Other files in the
        /// directory are never touched. Nothing is removed when the new copy
        /// fails its integrity check. A copy that cannot be removed is
        /// reported after the backup's own report, and the command exits 2.
        /// `tapectl setup`'s backup timer runs it with `--keep 14`.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        keep: Option<u32>,
    },
    /// Check database integrity
    ///
    /// SQLite's integrity check, the rows whose parent row is missing, the
    /// file search index against the catalog's paths, and contradictions in
    /// the catalog's own records (a negative size, a cartridge recorded in a
    /// warehouse). It deletes nothing without `--repair`.
    ///
    /// Exit status: 0 = clean; 1 = problems found, repaired or not; 2 = the
    /// database's integrity is broken (or an error); 75 = the catalog was
    /// busy, run it again.
    Fsck {
        /// Rebuild the search index; delete rows whose parent is missing
        ///
        /// The file search index is made again from the catalog's paths when
        /// it does not match them, which loses nothing. Rows whose
        /// foreign-key parent is missing are deleted, with what hangs from
        /// them, in one transaction: each is named first, as `--dry-run`
        /// names it, and the command asks (`--yes` answers; without it and
        /// without a terminal it refuses). `tapectl catalog rebuild` puts
        /// back what a tape holds of them. Refused, deleting nothing, when
        /// the integrity check fails: put a backup back with `db import`
        /// instead.
        #[arg(long)]
        repair: bool,
    },
    /// Export database as JSON
    Export,
    /// Put a backup in the live catalog's place, keeping the one it replaces
    ///
    /// Runs when the live catalog is missing, empty, or damaged, as well as
    /// when it opens. The backup is checked first: it must pass SQLite's
    /// integrity check, be a catalog of tapectl's, and be of a schema version this
    /// tapectl can open (an older one is migrated by the next command; a
    /// newer one is refused). The catalog it replaces is kept beside it as
    /// `tapectl-replaced-<UTC stamp>.db`, and the output names it. Asks
    /// first (`--yes` answers); run `db fsck` after it.
    ///
    /// Refused, with nothing changed, while a tapectl command is running
    /// against the catalog (a write, a verify, a stage, anything in contact
    /// with a drive): it takes the locks every such session holds before it
    /// asks, and holds them until the new catalog is in place, so nothing
    /// goes on recording into the catalog it replaces. A tape written after
    /// the backup was made is not in it: `catalog rebuild --from-volume`
    /// puts each back from the tape.
    ///
    /// An older backup undoes what the catalog has learned since. A volume
    /// retired, erased or quarantined after the backup was made is sealed in
    /// it, and counts as a copy again: before it asks, the import lists each
    /// volume it would return to service, and lists them again when it is
    /// done (`returned_to_service` under `--json`). It can judge only the
    /// volumes the catalog it replaces has on record: the others, all of
    /// them after a fresh `init`, it names as not known. And a version made
    /// before the newer tapes are rebuilt can take a number a tape already
    /// holds. So rebuild from every tape written or changed since the backup
    /// BEFORE any `snapshot create`, `stage create`, `unit remove`,
    /// `volume retire` or `cartridge erase`.
    ///
    /// The catalog it puts in place says that it was imported, from what
    /// file, and which volumes came back into service, until `db
    /// settle-import`: `audit` warns on every run, `status` has a line, and
    /// a copy whose only others are on volumes that came back cannot be
    /// given up.
    Import {
        /// The backup file to put in the catalog's place
        path: String,
    },
    /// Say that you have looked at what a `db import` brought back
    ///
    /// A backup is older than the catalog it replaces: a volume retired,
    /// erased or quarantined since is in service again, and its tape may not
    /// hold what the catalog says. Until the import is settled `audit` warns
    /// of it, and `volume retire`, `volume compact-finish`, `cartridge
    /// retire` and `cartridge mark-erased` refuse to give up a copy when
    /// every other copy is on such a volume.
    ///
    /// Before running it, rebuild from each tape written since the backup
    /// (`catalog rebuild --from-volume`), then read each volume named
    /// (`volume verify`) or give it up again (`volume retire`). It reads no
    /// tape: it is your word that you have looked. It shows each import and
    /// each volume that came back and still counts as a copy, and asks first
    /// (`--yes` answers). Every open import is settled at once. With none
    /// open it says so and exits 0.
    #[command(after_long_help = "\
Examples:
  # See what is not settled, and change nothing
  tapectl db settle-import --dry-run
  tapectl db settle-import")]
    SettleImport,
    /// Show database statistics, and what each table weighs
    ///
    /// The database's size, then every table's row count and size, largest
    /// first. The journals (`health_logs`, `verification_results`, `events`,
    /// the forensic journals) are never pruned, so this is how their growth
    /// is seen. Sizes are measured with SQLite's dbstat table when the build
    /// has it (the bundled build does) and estimated otherwise; the output
    /// says which (`size_method` in `--json`).
    ///
    /// Then each journal's growth over the trailing 90 days, fastest first:
    /// the rows dated in the window, the bytes they take, and that pace over
    /// a year (`journal_growth` in `--json`). The row count is exact; the
    /// bytes are derived, the bytes in use on the table's pages shared among
    /// its rows by stored length. A catalog younger than 90 days is paced
    /// over its own age, from its oldest journal row.
    Stats,
}

/// Configuration management commands.
#[derive(Subcommand, Debug)]
pub enum ConfigCommands {
    /// Show current configuration
    Show,
    /// Check config.toml: whether every command can load it, and advice
    ///
    /// Says whether every other command can load the file (`config: valid`
    /// or `config: INVALID`), names the home it checked and why that one,
    /// then gives advice that never changes the exit code.
    ///
    /// Exit status: 0 = the configuration is valid; 2 = it is invalid (or an
    /// error).
    Check,
    /// Print one key's value in force, and where it comes from
    ///
    /// The source is config.toml, a default (the key is not in the file), or
    /// derived (a drive's device_sg, from its device_tape). KEY is spelled as
    /// for `config set`, and a bare key resolves to the one key of that name:
    /// `post_warning_bytes` is `backends.lto[lto6].post_warning_bytes` when
    /// one drive is configured, and with one drive `backends.lto.KEY` names
    /// its key too. A key that could be several is refused naming each, and a
    /// misspelt one names the key meant. `--json` gives `key`, `value` (null
    /// when nothing sets it) and `source` (`config.toml`, `default` or
    /// `derived`).
    #[command(after_long_help = "\
Examples:
  tapectl config get defaults.slice_size
  # One drive configured: its key by the bare name
  tapectl config get post_warning_bytes
  # The same key, spelled in full, for a script
  tapectl --json config get 'backends.lto[lto6].post_warning_bytes'")]
    Get {
        /// The key, e.g. defaults.slice_size or post_warning_bytes
        key: String,
    },
    /// Set one key in config.toml, keeping its comments and layout
    ///
    /// KEY is a dotted path as `config check` prints it:
    /// `defaults.slice_size`, `host_check.max_load_per_cpu`. An entry of a
    /// list of tables is selected by its name or its position from 0:
    /// `collections[movies].unit_depth`, `backends.lto[0].enospc_buffer`.
    /// A missing table is created. A bare key resolves to the one key of
    /// that name (`post_warning_bytes` with one drive), and a list of tables
    /// with one entry needs no selector (`backends.lto.enospc_buffer`).
    ///
    /// VALUE is tried as a TOML number, boolean or array first, and as a
    /// string when that does not load; quote it as TOML (`'"3"'`) to force a
    /// string. The edited file is checked as every command loads it before
    /// it is written: an unknown key or a bad value is refused by name and
    /// the file is left exactly as it was. The file is replaced atomically.
    #[command(after_long_help = "\
Examples:
  tapectl config set defaults.slice_size 2G
  tapectl config set defaults.verify_interval_days 365
  # One drive configured: its key by the bare name
  tapectl config set enospc_buffer 50M
  # An entry of a list of tables, by its name
  tapectl config set 'collections[movies].unit_depth' 2")]
    Set {
        /// The key, e.g. defaults.slice_size
        key: String,
        /// The value, e.g. 2G
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Add a table to a list of tables, or values to a list
    ///
    /// For a list of tables (`archive_sets`, `backends.lto`) each VALUE is
    /// one `field=value` of the new table:
    /// `config add backends.lto name=lto6 device_tape=/dev/tape/by-id/X
    /// generation=LTO-6`. Its name must not already be taken. A drive added
    /// as `backends.lto` gets the checks `drive add` makes. A collection is
    /// added with `collection add`, which checks its root, tenant and access
    /// first; `config add collections` is refused. For a list value
    /// (`defaults.global_excludes`, `collections[movies].exclude`), each
    /// VALUE is appended. Checked and written as `config set` is.
    Add {
        /// The list, e.g. defaults.global_excludes
        key: String,
        /// field=value pairs for a table, or the values to append
        ///
        /// After `--` when one begins with `-`.
        #[arg(required = true)]
        values: Vec<String>,
    },
    /// Remove a key, an entry of a list of tables, or values from a list
    ///
    /// `config remove defaults.slice_size` removes the key, so its default
    /// applies; `config remove 'backends.lto[lto6]'` removes that table;
    /// `config remove defaults.global_excludes '*.bak'` removes that value.
    /// A whole list of tables is removed one entry at a time; a collection
    /// is removed with `collection remove`, which keeps its units. Checked and
    /// written as `config set` is: removing a required key is refused. On a
    /// file that already fails to load, an edit that adds no problem goes
    /// through and names the problems left, so a broken file can be repaired
    /// one key at a time.
    Remove {
        /// The key, table or list
        key: String,
        /// Values to remove from a list (none: remove KEY itself)
        ///
        /// After `--` when one begins with `-`.
        values: Vec<String>,
    },
}

/// How the errors of `command` map to an exit code, decided before it runs
/// so the errors raised before the command's own module is reached (the
/// database, the config) map the same way. `main` asks the contract for the
/// code of whatever error the invocation returned.
///
/// - `volume verify`: [`ErrorContract::Verify`] (issue #356).
/// - `audit`: [`ErrorContract::Audit`] (issue #408).
/// - The write family — `volume write`, `volume resume`, `collection run`:
///   [`ErrorContract::Write`] (ADR-0012, 2026-10-07 item 20).
/// - `cartridge erase`: [`ErrorContract::Erase`] (ADR-0012 2026-10-12).
/// - Everything else: [`ErrorContract::Ordinary`].
///
/// [`ErrorContract::Erase`]: crate::error::ErrorContract::Erase
/// [`ErrorContract::Verify`]: crate::error::ErrorContract::Verify
/// [`ErrorContract::Audit`]: crate::error::ErrorContract::Audit
/// [`ErrorContract::Write`]: crate::error::ErrorContract::Write
/// [`ErrorContract::Ordinary`]: crate::error::ErrorContract::Ordinary
pub fn error_contract(command: &Commands) -> crate::error::ErrorContract {
    use crate::error::ErrorContract;
    match command {
        Commands::Volume { command } => volume::error_contract(command),
        Commands::Audit { .. } => ErrorContract::Audit,
        Commands::Collection {
            command: collection::CollectionCommands::Run { .. },
        } => ErrorContract::Write,
        Commands::Cartridge {
            command: cartridge::CartridgeCommands::Erase { .. },
        } => ErrorContract::Erase,
        // A refused step exits 2, as any command's error does.
        Commands::Setup(_) => ErrorContract::Ordinary,
        _ => ErrorContract::Ordinary,
    }
}

/// The error contract of the command `args` (argv, program name first)
/// names, whether or not the rest of it parses — for a command line that
/// did not parse, which leaves no [`Commands`] to ask. The same arguments
/// are parsed again leniently (`ignore_errors`), which keeps the subcommand
/// chain clap had matched before it hit the error. Scanning argv by hand
/// instead would have to know which global flags take a value (`--home X
/// volume verify`); the lenient parse knows because it IS the definition.
/// An invocation it cannot place (`volume verfy`, `audt`) is
/// [`crate::error::ErrorContract::Ordinary`].
pub fn invocation_contract(args: &[std::ffi::OsString]) -> crate::error::ErrorContract {
    use crate::error::ErrorContract;
    use clap::CommandFactory;
    let Ok(matches) = Cli::command()
        .ignore_errors(true)
        .try_get_matches_from(args)
    else {
        return ErrorContract::Ordinary;
    };
    match matches.subcommand() {
        Some(("volume", volume)) => match volume.subcommand_name() {
            Some("verify") => ErrorContract::Verify,
            Some("write" | "resume") => ErrorContract::Write,
            _ => ErrorContract::Ordinary,
        },
        Some(("collection", c)) if c.subcommand_name() == Some("run") => ErrorContract::Write,
        Some(("cartridge", c)) if c.subcommand_name() == Some("erase") => ErrorContract::Erase,
        Some(("audit", _)) => ErrorContract::Audit,
        _ => ErrorContract::Ordinary,
    }
}

/// The name of the progress session `command` opens (issue #386), or `None`
/// for a command short enough to need none. It names the session log
/// (`<home>/logs/<UTC>-<name>-<pid>.log`) and heads its first line.
pub fn progress_session_name(command: &Commands) -> Option<String> {
    use collection::CollectionCommands as C;
    use restore::RestoreCommands as R;
    use stage::StageCommands as S;
    use volume::VolumeCommands as V;
    Some(match command {
        // Issue #427: one unit by name, several as the first and a count.
        // Joining every name made a 27-unit stage's log name too long for
        // the filesystem, and the run got no session log at all.
        Commands::Stage {
            command: S::Create { name, .. },
        } => match name.as_slice() {
            [] => "stage create".to_string(),
            [one] => format!("stage create {one}"),
            [first, rest @ ..] => format!("stage create {first} +{} more", rest.len()),
        },
        // ADR-0012 item 357 (Q80): it stages units like `stage create`.
        Commands::Stage {
            command: S::ForLocation { location, .. },
        } => format!("stage for-location {location}"),
        Commands::Collection {
            command: C::Run { collection, .. },
        } => match collection {
            Some(name) => format!("collection run {name}"),
            None => "collection run".to_string(),
        },
        Commands::Volume { command } => match command {
            V::Init { label, .. } => format!("volume init {label}"),
            V::Write { label, .. } => {
                format!("volume write {}", label.as_deref().unwrap_or("loaded"))
            }
            V::Resume { label, .. } => {
                format!("volume resume {}", label.as_deref().unwrap_or("loaded"))
            }
            V::Verify { label, .. } => {
                format!("volume verify {}", label.as_deref().unwrap_or("loaded"))
            }
            V::ReadSlices { from, .. } => format!("volume read-slices {from}"),
            V::CompactRead { label, .. } => format!("volume compact-read {label}"),
            _ => return None,
        },
        Commands::Restore { command } => match command {
            // A dry run reads nothing and opens no session.
            R::Unit { dry_run: true, .. } => return None,
            R::Unit { unit, .. } => format!("restore unit {}", unit.name()),
            R::Volume { dry_run: true, .. } => return None,
            R::Volume { label, .. } => {
                format!("restore volume {}", label.as_deref().unwrap_or("loaded"))
            }
            R::File { unit, .. } => format!("restore file {}", unit.name()),
            R::RawVolume { .. } => "restore raw-volume".to_string(),
        },
        // A long erase runs for hours on LTO (ADR-0012 2026-10-12 item 52).
        Commands::Cartridge {
            command: cartridge::CartridgeCommands::Erase { .. },
        } => "cartridge erase".to_string(),
        _ => return None,
    })
}

/// Resolve a `--device` for a WRITE path — STRICT (ADR-0010, "Backends
/// resolve by device").
///
/// A write needs the drive's own factor, ENOSPC buffer and sg node, so the
/// device must belong to a configured backend: the one whose `device_tape`
/// matches (canonicalised), else the sole configured backend, else an error
/// naming the candidates. The backend's own `device_tape` is returned rather
/// than the operator's spelling of it, so a by-id link and its `/dev/nstN`
/// target reach the tape layer as one path.
///
/// The counterpart for read paths is [`read_device`]; the split is the whole
/// point, so every call site should say which one it is.
pub(crate) fn write_device(
    config: &crate::config::Config,
    device: Option<&str>,
) -> crate::error::Result<String> {
    Ok(crate::config::resolve_lto_backend(config, device)?
        .device_tape
        .clone())
}

/// Resolve a `--device` for a READ path — LENIENT (ADR-0010, "Read paths
/// stay usable without a configured drive").
///
/// `identify`, `verify`, `read-slices`, `restore` and `catalog rebuild` must
/// work on the rebuilt machine that has keys and no `drive add` yet
/// (ADR-0005's DR path), so an explicit `--device` is taken exactly as given
/// and no backend need exist at all. Only the no-`--device` case can fail,
/// and then because there is genuinely nothing to read from.
pub(crate) fn read_device(
    config: &crate::config::Config,
    device: Option<&str>,
) -> crate::error::Result<String> {
    Ok(crate::config::resolve_device(config, device)?.0)
}

/// The one place every "`--dry-run` is not supported here" refusal is
/// worded (issue #241, #230's rule: "where a real dry-run is too large a
/// change, refuse the flag rather than ignore it — a refusal is honest;
/// silently writing a tape is not").
///
/// `command` is the full invocation as an operator would type it (e.g.
/// `"volume write"`), `why` is the one-clause, actionable reason a real
/// preview isn't offered here — what the command would otherwise have to
/// DO to produce one, and, where there is one, the alternative that gets
/// the operator most of the way there (e.g. `volume plan`). Called as the
/// FIRST statement of the arm, before any resource is touched, so the
/// refusal is never itself a side effect.
pub(crate) fn refuse_dry_run(command: &str, why: &str) -> crate::error::TapectlError {
    crate::error::TapectlError::Other(format!(
        "--dry-run is not supported by `tapectl {command}`: {why} Drop the flag to run it \
         for real."
    ))
}

/// The error for a catalog lookup that found no row: `not_found()` when the
/// database said "no rows", the database's own error otherwise, so a busy
/// catalog reaches `main` as such and exits 75 (item 355 Q72, finding U10)
/// instead of reading as a missing entity with exit 2.
pub(crate) fn not_found_or_db_error(
    e: rusqlite::Error,
    not_found: impl FnOnce() -> crate::error::TapectlError,
) -> crate::error::TapectlError {
    match e {
        rusqlite::Error::QueryReturnedNoRows => not_found(),
        other => other.into(),
    }
}

/// Test support for item 356 (Q76): a catalog that answers every read with
/// SQLITE_BUSY, so a lookup's error can be told from "no such row".
#[cfg(test)]
pub(crate) mod busy_catalog {
    /// A rollback-journal catalog file whose writer holds an EXCLUSIVE lock,
    /// and a reader on it that gives up at once. Keep the first element
    /// alive for as long as the reader is used.
    pub(crate) fn pair() -> (
        tempfile::TempDir,
        rusqlite::Connection,
        rusqlite::Connection,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("tapectl.db");
        {
            // WAL readers are never blocked by a writer: leave WAL first.
            let c = crate::db::open(&path).unwrap();
            c.pragma_update(None, "journal_mode", "DELETE").unwrap();
        }
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        (dir, writer, reader)
    }

    /// The control: the reader really is refused with a busy error.
    pub(crate) fn assert_busy(err: &crate::error::TapectlError) {
        assert!(
            crate::db::busy::is_busy_error(err),
            "a busy catalog must reach main as busy (exit 75), not as a missing row: {err:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture's reader really is refused (the positive control for
    /// every test that uses it).
    #[test]
    fn the_busy_catalog_fixture_refuses_reads() {
        let (_dir, _writer, reader) = busy_catalog::pair();
        let e = reader
            .query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get::<_, i64>(0))
            .unwrap_err();
        assert!(crate::db::busy::is_busy(&e), "{e:?}");
    }

    /// Item 355 (Q72), finding U10: a lookup that found nothing keeps its own
    /// words; a busy catalog (and any other database error) is passed on as
    /// the database error, which `main` maps to exit 75 when busy.
    #[test]
    fn a_lookup_error_is_not_found_only_for_no_rows() {
        let missing = not_found_or_db_error(rusqlite::Error::QueryReturnedNoRows, || {
            crate::error::TapectlError::Other("thing not found".into())
        });
        assert_eq!(missing.to_string(), "thing not found");
        assert!(!crate::db::busy::is_busy_error(&missing));

        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        let err = not_found_or_db_error(busy, || {
            crate::error::TapectlError::Other("thing not found".into())
        });
        assert!(crate::db::busy::is_busy_error(&err), "{err:?}");
        assert!(crate::db::busy::is_catalog_busy(&anyhow::Error::from(err)));
    }

    /// The call sites: a real missing row still says "not found" (the control
    /// for the test above), here through `location info`.
    #[test]
    fn location_info_of_a_missing_location_still_says_not_found() {
        let conn = crate::db::open_memory().unwrap();
        let err = crate::cli::location::run(
            &conn,
            &crate::cli::location::LocationCommands::Info {
                name: "nowhere".into(),
            },
            Globals::default(),
        )
        .unwrap_err();
        // Review 15 #39 (X4-6): with the known-locations hint, as every lookup.
        assert_eq!(
            err.to_string(),
            "location \"nowhere\" not found (no locations are defined yet — add one with \
             `tapectl location add <NAME>`)"
        );
    }

    /// `tapectl completions SHELL`'s script, as `main` generates it.
    fn completion_script(shell: clap_complete::Shell) -> String {
        script_of(shell, completions_command())
    }

    fn script_of(shell: clap_complete::Shell, mut cmd: clap::Command) -> String {
        let mut script = Vec::new();
        clap_complete::generate(shell, &mut cmd, "tapectl", &mut script);
        String::from_utf8(script).unwrap()
    }

    /// Every hidden command of the tree, as its words (`["report", "pending"]`).
    fn hidden_paths() -> Vec<Vec<String>> {
        fn walk(cmd: &clap::Command, path: &[String], out: &mut Vec<Vec<String>>) {
            for sub in cmd.get_subcommands() {
                let mut p = path.to_vec();
                p.push(sub.get_name().to_string());
                if sub.is_hide_set() {
                    out.push(p);
                } else {
                    walk(sub, &p, out);
                }
            }
        }
        let mut out = Vec::new();
        use clap::CommandFactory;
        walk(&Cli::command(), &[], &mut out);
        out
    }

    /// Whether `script`, `shell`'s completion script, offers the command
    /// `path` (its words) after its parent: bash's case arm for it, zsh's
    /// entry in its parent's list of commands, fish's candidate after its
    /// parent.
    fn offers(shell: clap_complete::Shell, script: &str, path: &[&str]) -> bool {
        let (parent, name) = path.split_at(path.len() - 1);
        let name = name[0];
        match shell {
            clap_complete::Shell::Bash => {
                let parent: Vec<String> = std::iter::once("tapectl".to_string())
                    .chain(parent.iter().map(|w| w.replace('-', "__")))
                    .collect();
                script.contains(&format!("{},{name})", parent.join("__")))
            }
            clap_complete::Shell::Zsh => {
                let list: String = parent.iter().map(|w| format!("__{w}")).collect();
                let head = format!("_tapectl{list}_commands() {{");
                script.split(&head).nth(1).is_some_and(|body| {
                    let body = &body[..body.find("\n}").unwrap_or(body.len())];
                    body.contains(&format!("\n'{name}:"))
                })
            }
            clap_complete::Shell::Fish => {
                let after = match parent {
                    [] => "__fish_tapectl_needs_command\"".to_string(),
                    [first, ..] => format!("__fish_tapectl_using_subcommand {first};"),
                };
                let mut lines = script.lines().filter(|l| l.contains(&after));
                if let [_, second] = parent {
                    let seen = format!("__fish_seen_subcommand_from {second}");
                    lines.any(|l| {
                        (l.contains(&format!("{seen};")) || l.contains(&format!("{seen}\"")))
                            && l.contains(&format!("-a \"{name}\""))
                    })
                } else {
                    lines.any(|l| l.contains(&format!("-a \"{name}\"")))
                }
            }
            _ => unreachable!("only bash, zsh and fish are checked"),
        }
    }

    /// 2.6.0 T3.4: a command that prints the escrow secret opens no session
    /// log, so there is none its tracing could be copied to.
    #[test]
    fn a_command_that_shows_the_escrow_secret_has_no_session_log() {
        let name = |args: &[&str]| {
            let args = std::iter::once("tapectl").chain(args.iter().copied());
            progress_session_name(&Cli::try_parse_from(args).unwrap().command)
        };
        for args in [
            &["init"][..],
            &["key", "generate", "--escrow"],
            &["setup"],
            &["setup", "--system"],
        ] {
            assert_eq!(name(args), None, "{args:?}");
        }
        assert_eq!(
            name(&["stage", "create", "photos"]).as_deref(),
            Some("stage create photos")
        );
    }

    /// One command of the tree is hidden, `setup --system`'s own half
    /// (2.6.0, plan 5.1; 1.x's stubs of removed spellings are gone, ADR-0012
    /// item 258(d)), and completion offers the live commands in every shell
    /// and never that one.
    #[test]
    fn completions_offer_the_live_commands_and_not_the_hidden_one() {
        assert_eq!(hidden_paths(), [["setup-service"]]);
        let live: &[&[&str]] = &[
            &["drive"],
            &["status"],
            &["drive", "add"],
            &["drive", "status"],
            &["stage", "list"],
            &["unit", "export"],
            &["volume", "import"],
            &["drive", "cleaning-cartridge", "add"],
        ];
        for shell in [
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Fish,
        ] {
            let script = completion_script(shell);
            for path in live {
                assert!(offers(shell, &script, path), "{shell} lacks {path:?}");
            }
            assert!(!script.contains("setup-service"), "{shell}");
            // The control: from the whole tree it would be offered.
            let whole = script_of(shell, <Cli as clap::CommandFactory>::command());
            assert!(offers(shell, &whole, &["setup-service"]), "{shell}");
        }
    }

    /// OQ7: `--json` is read from the line before clap parses it, wherever
    /// it stands, and never after `--`.
    #[test]
    fn json_is_read_from_the_line_before_clap() {
        let line = |a: &[&str]| -> Vec<std::ffi::OsString> {
            std::iter::once("tapectl")
                .chain(a.iter().copied())
                .map(Into::into)
                .collect()
        };
        assert!(json_requested(&line(&["--json", "volume", "info"])));
        assert!(json_requested(&line(&["volume", "info", "L", "--json"])));
        assert!(!json_requested(&line(&["volume", "info", "L"])));
        assert!(!json_requested(&line(&[
            "catalog", "search", "--", "--json"
        ])));
        assert!(!json_requested(&line(&["--jsonx"])));
    }

    /// Issue #427: a several-unit `stage create` names its session by the
    /// first unit and a count, never by every unit.
    #[test]
    fn a_several_unit_stage_names_its_session_by_first_unit_and_count() {
        use clap::Parser;
        let name = |args: &[&str]| {
            let cli = Cli::try_parse_from(std::iter::once("tapectl").chain(args.iter().copied()))
                .unwrap();
            progress_session_name(&cli.command)
        };
        assert_eq!(
            name(&["stage", "create", "keepsake/a"]).as_deref(),
            Some("stage create keepsake/a")
        );
        assert_eq!(
            name(&["stage", "create", "keepsake/a", "keepsake/b", "keepsake/c"]).as_deref(),
            Some("stage create keepsake/a +2 more")
        );
    }

    /// U12 (ADR-0012 item 347, Q14): `--quiet`'s help names every command
    /// that opens a progress session (and so writes a session log), as
    /// `progress_session_name` opens them.
    #[test]
    fn quiet_help_names_every_command_that_writes_a_session_log() {
        use clap::{CommandFactory, Parser};
        let help = Cli::command()
            .get_arguments()
            .find(|a| a.get_id() == "quiet")
            .and_then(|a| a.get_long_help())
            .expect("--quiet has a long help")
            .to_string();
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        let cases: &[(&[&str], &str)] = &[
            (&["stage", "create", "u"], "stage create"),
            (
                &["stage", "for-location", "loc", "--volume", "L"],
                "stage for-location",
            ),
            (&["collection", "run", "--label", "L"], "collection run"),
            (&["volume", "init", "L"], "init"),
            (&["volume", "write", "L"], "write"),
            (&["volume", "resume", "L"], "resume"),
            (&["volume", "verify", "L"], "verify"),
            (
                &["volume", "read-slices", "--from", "L", "u"],
                "read-slices",
            ),
            (&["volume", "compact-read", "L"], "compact-read"),
            (&["restore", "unit", "u", "--to", "/r"], "restore"),
            (&["cartridge", "erase"], "cartridge erase"),
        ];
        for (args, named) in cases {
            let cli = Cli::try_parse_from(std::iter::once("tapectl").chain(args.iter().copied()))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert!(
                progress_session_name(&cli.command).is_some(),
                "{args:?} opens no session: drop it from this list"
            );
            assert!(flat.contains(named), "{args:?}: {named:?} not in {flat:?}");
        }
    }

    /// ADR-0012, 2026-10-07 items 19 and 20 (issue #408): which commands'
    /// errors take which exit contract — from a parsed command line, and
    /// from one that did not parse (the lenient reparse).
    #[test]
    fn each_command_takes_its_error_contract() {
        use crate::error::ErrorContract::{self, *};
        let cases: &[(&[&str], ErrorContract)] = &[
            (&["volume", "write", "L"], Write),
            (&["volume", "resume", "L"], Write),
            (&["collection", "run", "c", "--label", "L"], Write),
            (&["collection", "run", "--label", "L"], Write),
            (&["volume", "verify", "L"], Verify),
            (&["audit"], Audit),
            (&["cartridge", "erase"], Erase),
            (
                &["cartridge", "erase", "--long", "--confirm-label", "L"],
                Erase,
            ),
            (&["cartridge", "mark-erased", "B"], Ordinary),
            (&["volume", "init", "L"], Ordinary),
            (&["volume", "compact-read", "L"], Ordinary),
            (&["volume", "compact-finish", "L"], Ordinary),
            (&["collection", "plan"], Ordinary),
            (&["report", "reclaimable"], Ordinary),
            (&["status"], Ordinary),
        ];
        for (args, want) in cases {
            let argv: Vec<&str> = std::iter::once("tapectl")
                .chain(args.iter().copied())
                .collect();
            let cli = Cli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(error_contract(&cli.command), *want, "{argv:?}");
            let os: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
            assert_eq!(invocation_contract(&os), *want, "{argv:?} reparsed");
        }
        // A line that does not parse past the subcommand still names it.
        let os = |a: &[&str]| -> Vec<std::ffi::OsString> { a.iter().map(Into::into).collect() };
        assert_eq!(
            invocation_contract(&os(&["argv0", "volume", "write", "--bogus"])),
            Write
        );
        assert_eq!(
            invocation_contract(&os(&["argv0", "volume", "wirte", "L"])),
            Ordinary
        );
    }

    /// Issue #169: `volume import --generation` lost its `"LTO-6"` default and is
    /// now a plain required `clap` field, so omitting it is a usage error
    /// clap itself enforces — never a value tapectl silently makes up. This
    /// is asserted at the `clap` layer (`Cli::try_parse_from`) rather than
    /// via `tests/cli_smoke.rs`'s process harness, since that file is
    /// outside this change's scope fence.
    #[test]
    fn import_without_generation_is_a_usage_error() {
        let result = Cli::try_parse_from(["tapectl", "volume", "import", "L1"]);
        let err = result.expect_err("missing --generation must be a clap usage error");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "unexpected error kind: {err}"
        );
        assert!(
            err.to_string().contains("generation"),
            "usage error should name the missing --generation flag: {err}"
        );
    }

    /// `--capacity` has no default any more either (it resolves from the
    /// generation table instead), but unlike `--generation` it is optional,
    /// not required — this is the negative case proving the two flags
    /// diverged correctly.
    #[test]
    fn import_without_capacity_still_parses() {
        let result =
            Cli::try_parse_from(["tapectl", "volume", "import", "L1", "--generation", "LTO-6"]);
        result.expect("omitting --capacity must still parse");
    }

    /// ADR-0012 item 365 (Q23, review 15 UX1-6): `restore raw-volume
    /// --label` is `--from`, the label the tape must carry, spelled as the
    /// other commands that name a volume spell it.
    #[test]
    fn raw_volume_takes_label_as_from() {
        for flag in ["--from", "--label"] {
            let cli = Cli::try_parse_from([
                "tapectl",
                "restore",
                "raw-volume",
                "--device",
                "/dev/nst0",
                "--to",
                "/tmp/out",
                flag,
                "L6-0001",
            ])
            .unwrap_or_else(|e| panic!("{flag}: {e}"));
            let text = format!("{:?}", cli.command);
            assert!(text.contains("from: Some(\"L6-0001\")"), "{flag}: {text}");
        }
    }

    /// ADR-0012 item 365 (Q23, review 15 UX1-6): `collection run
    /// --full-confirm` reads every copy back in full; `--full-confirm-first`,
    /// which read back the same one copy, is removed, and a removed spelling
    /// is an ordinary clap error (item 258(d)), not a named refusal.
    #[test]
    fn collection_run_full_confirm_parses_and_full_confirm_first_is_gone() {
        let run = |extra: &[&str]| {
            let mut argv = vec!["tapectl", "collection", "run", "lib", "--label", "L1"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        let confirm_of = |cli: Cli| match cli.command {
            Commands::Collection {
                command: crate::cli::collection::CollectionCommands::Run { confirm, .. },
            } => confirm,
            other => panic!("not collection run: {other:?}"),
        };
        use crate::collection::batch::RunConfirm;
        assert_eq!(confirm_of(run(&[]).unwrap()).confirm(), RunConfirm::Quick);
        assert_eq!(
            confirm_of(run(&["--full-confirm"]).unwrap()).confirm(),
            RunConfirm::FullEvery
        );
        let err = run(&["--full-confirm-first"]).expect_err("the flag is removed");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument, "{err}");
    }

    /// ADR-0012 item 210: `collection run [NAME]` takes one `--label`. The
    /// collection is optional (the only one configured, else named); a second
    /// `--label` is a usage error from clap that names the one-copy-per-run
    /// rule and how to write the further copies, and none is clap's own.
    #[test]
    fn collection_run_takes_one_label_and_an_optional_collection() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["tapectl", "collection", "run"]
                    .iter()
                    .chain(args.iter())
                    .copied(),
            )
        };
        let run_of = |cli: Cli| match cli.command {
            Commands::Collection {
                command:
                    crate::cli::collection::CollectionCommands::Run {
                        collection, label, ..
                    },
            } => (collection, label.label),
            other => panic!("not collection run: {other:?}"),
        };
        assert_eq!(
            run_of(parse(&["--label", "L1"]).unwrap()),
            (None, "L1".to_string())
        );
        assert_eq!(
            run_of(parse(&["keepsake", "--label", "L1"]).unwrap()),
            (Some("keepsake".to_string()), "L1".to_string())
        );

        for twice in [
            &["--label", "L1", "--label", "L2"][..],
            &["keepsake", "--label", "L1", "--label", "L1"][..],
        ] {
            let err = parse(twice).expect_err("a second --label is a usage error");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{err}"
            );
            let text = err.to_string();
            for says in [
                "collection run takes one --label",
                "more than one destination label",
                "One copy per run",
                "swap in the next cartridge",
                "tapectl volume write <NEW-LABEL> --init --full-confirm",
            ] {
                assert!(text.contains(says), "{says:?} in {text}");
            }
        }

        let err = parse(&["keepsake"]).expect_err("--label is required");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{err}"
        );
    }
}
