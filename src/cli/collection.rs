use std::collections::HashSet;

use clap::Subcommand;
use rusqlite::Connection;

use crate::cli::Globals;
use crate::collection;
use crate::collection::fingerprint::RefusedUnit;
use crate::collection::outside::OutsideEntry;
use crate::config::{Config, TapectlPaths};
use crate::error::{Result, TapectlError};

/// Batch execution writes with the same fixed block size every other write
/// path uses (`cli::volume::DEFAULT_BLOCK_SIZE`) — 512 KiB, the format
/// constant (`docs/design/v2-open-questions.md` §8).
const DEFAULT_BLOCK_SIZE: usize = 512 * 1024;

// `cmd_run`'s budget line (issue #175) used to carry its own local
// `format_bytes`, decimal, duplicating (and diverging from)
// `cli::catalog`'s binary `format_size` — issue #204's "two divergent
// humanisers" finding. Both are gone now in favor of
// `crate::util::format_bytes_decimal`/`format_bytes_binary`.
//
// This call site (`budget.bytes`, `budget.binding_capacity_bytes`) is
// deliberately kept on the DECIMAL formatter, not moved to binary: both
// values are capacity-derived — `binding_capacity_bytes` IS
// `volumes.capacity_bytes` and `budget.bytes` is that same figure after the
// backend's usable-capacity factor and ENOSPC buffer, never a measured data
// size. ADR-0012 stores and markets capacity decimally (LTO-6 =
// `2_500_000_000_000`); rendering either through the binary formatter would
// understate them by ~7% at this scale — precisely the class-2 wrong-number
// bug issue #204 found live in `cartridge info` and `volume info`. Printing
// "budget X (capacity Y)" in matching decimal units also keeps the two
// halves of that one sentence comparable, which a binary/decimal split on
// the same line would not.

#[derive(Subcommand, Debug)]
pub enum CollectionCommands {
    /// Add a collection: a folder whose subfolders are each a unit
    ///
    /// Each unit folder becomes a unit of one tenant. ROOT must be an
    /// absolute path to a directory that exists, neither
    /// inside another collection's root nor holding one. The tenant and the
    /// archive set must exist. The user tapectl runs as (the service user,
    /// under tapectl-op) must be able to read the whole tree and, unless
    /// --no-dotfiles, write a .tapectl-unit.toml into each unit folder; when
    /// it cannot, the setfacl lines that grant it are printed and nothing
    /// is added, since it cannot grant them itself. Then the
    /// [[collections]] table is written into config.toml, its comments
    /// kept, and the sync dry run is shown: `tapectl collection sync`
    /// registers the units.
    ///
    /// Exit status: 0 = added (with --dry-run: it would be); 2 = refused,
    /// nothing written.
    #[command(after_long_help = COLLECTION_ADD_EXAMPLES)]
    Add {
        /// The collection's name, which begins each unit's name: NAME/FOLDER
        name: String,
        /// The folder to walk: an absolute path
        root: String,
        /// The tenant the collection's units are registered under
        #[arg(long)]
        tenant: String,
        /// How deep the unit folders are: 1 = ROOT's subfolders, 2 = theirs
        ///
        /// 2 is for a ROOT/show/season layout, where each season is a unit.
        #[arg(long, default_value = "1")]
        unit_depth: usize,
        /// A folder or file name to leave out, as a glob, e.g. '*.partial'
        ///
        /// Repeat it for several.
        #[arg(long)]
        exclude: Vec<String>,
        /// The archive set the collection's units are registered in
        #[arg(long)]
        archive_set: Option<String>,
        /// Write no .tapectl-unit.toml: each unit is known by its path
        ///
        /// For a source tapectl must not write. A renamed folder then reads
        /// as a new unit, and the old one as missing.
        #[arg(long)]
        no_dotfiles: bool,
    },

    /// Take a collection out of config.toml; its units stay registered
    ///
    /// Its units stay untouched: no sync walks its root after this, so none
    /// of them is marked missing for it. They stay ordinary units, with
    /// their versions, copies and staged sets: `tapectl unit list` names
    /// them.
    Remove {
        /// The collection's name
        name: String,
    },

    /// Sync every collection: register new unit folders, follow moved ones
    ///
    /// Registers each new unit folder, resolves a moved or renamed one by
    /// its dotfile's uuid, and marks a vanished one `missing` (never deleted
    /// or retired: those are operator acts).
    ///
    /// A unit registered before 1.9.0 whose .tapectl-unit.toml was never
    /// written is completed: the file is written with the unit's own
    /// identity. A dry run makes every check the real run makes, so it
    /// refuses what the real run would.
    ///
    /// Exit status: 0 = clean; 1 = warnings (a folder refused, an entry
    /// outside every unit, a unit marked missing); 2 = errors (a root that
    /// is not absolute or does not exist, a tenant or archive set that does
    /// not exist, permission denied, a .tapectl-unit.toml that could not be
    /// written). Every collection is synced whatever another's problems;
    /// the status is the worst seen.
    Sync {
        /// Report what would change without changing anything
        #[arg(long, short = 'n')]
        dry_run: bool,
    },

    /// Show each collection's pending, staged, under-copied and missing units
    ///
    /// Pending is a unit never archived or dirty (changed since its last
    /// version); staged is a version waiting in staging for a copy it is
    /// still owed, which `volume write` writes.
    ///
    /// Each unit whose newest snapshot left something out (an exclusion
    /// pattern's match, or a socket) is shown with the files and bytes left
    /// out; `--json` lists them, as `snapshot create --json` does. That
    /// changes no exit status.
    ///
    /// Exit status: 0 = clean; 1 = warnings (a unit refused, an entry
    /// outside every unit, a unit missing); 2 = errors (a root that is not
    /// absolute or does not exist, a tenant or archive set that does not
    /// exist). Every collection is shown whatever another's problems; the
    /// status is the worst seen.
    Status,

    /// Show how each collection's pending units pack into tapes
    ///
    /// The units are packed in name order, each tape filled until the plan
    /// passes its bound (next-fit): each batch is one tape's worth, and the
    /// unit that carries it past the bound is the batch's last, continued on
    /// the next cartridge. No unit is held to one tape; one larger than the
    /// staging area is refused. A run may take more than a batch lists: the
    /// batch is sized by estimate, and when its staged units pack smaller it
    /// stages the next units until the plan passes the bound.
    ///
    /// The units already staged and still owed a copy are listed after the
    /// batches, with the command that writes them.
    ///
    /// A plan needs no drive: it is sized for `--generation`, or the
    /// configured drive's own generation, and never opens or probes the
    /// drive, which need not be attached. `volume init` decides each
    /// cartridge's real capacity, and `collection run` packs against it.
    ///
    /// Exit status: 0 = clean; 1 = a unit refused; 2 = errors (a
    /// collection's root, tenant or archive set, or neither a drive
    /// configured nor `--generation` given). Every collection is planned
    /// whatever another's problems.
    Plan {
        /// How many copies to count cartridges for (the batches stay the same)
        ///
        /// Default: the largest copy floor among the units each collection's
        /// plan holds (each unit's `min_copies`, or the sum of its
        /// `copies_at` targets when that is larger), which the plan names,
        /// as `volume plan` does
        #[arg(long)]
        copies: Option<i64>,
        /// Plan for tapes of this generation (LTO-5, LTO-6) instead of the drive's
        ///
        /// E.g. sizing batches for LTO-5 stock that an LTO-6 drive will
        /// write. No cartridge need be loaded, and with no drive configured
        /// the plan takes a drive's defaults (the 97% fill ceiling, the 50M
        /// reserve before the hard end).
        #[arg(long)]
        generation: Option<String>,
        /// The configured drive to plan against, by its device path
        ///
        /// Only needed when more than one `[[backends.lto]]` is configured.
        #[arg(long)]
        device: Option<String>,
        /// Fill each tape to at most this fraction: `0.99` or `99%`
        ///
        /// For this command only. Overrides the drive's `fill_ceiling`
        /// (default 97%).
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// Pack first the units a write would help (too few copies or places)
        ///
        /// Those whose audit finds too few copies or a required location
        /// with no copy (a never-archived unit always does). Each group stays
        /// in name order. Batch numbers then follow this order, so give
        /// `collection run` the same flag to run the batch reviewed here.
        #[arg(long)]
        policy_aware: bool,
    },

    /// Stage one batch of a collection and write it to one tape
    ///
    /// Stages every unit in the batch once, writes one session to the
    /// destination label, then releases the staging of each unit that copy
    /// brings to its copy floor (the larger of its policy's `min_copies` and
    /// the sum of its `copies_at` targets); a unit still short keeps its
    /// staging for the further copies. Ends with what the copy holds and the
    /// next copy's command. Runs one collection (unlike `sync`, `status` and
    /// `plan`, which sweep every configured collection), since a batch write
    /// is a real, one-shot tape action.
    ///
    /// A unit that spans cartridges is released slice by slice, each slice
    /// once it has its copies, and the run names the slices released and the
    /// slices kept for the next `volume write`.
    ///
    /// With --init the destination is initialized first, on the blank
    /// cartridge in the drive, as `volume write --init` initializes it, and
    /// the batch is packed against the capacity the init records. With
    /// --move-to the tape is moved there once it is sealed and confirmed, as
    /// `volume write --move-to` moves it; a `volume resume` of an
    /// interrupted run keeps the move.
    ///
    /// Exit status: `volume write`'s, the worst outcome among its copies in
    /// the order 6 > 5 > 4 > 3 > 2 > 0 (6 quarantined, 5 aborted, 4
    /// interrupted, 3 confirm inconclusive, 2 nothing written, 0 sealed and
    /// confirmed); 1 when every copy sealed but a unit was refused (its
    /// dotfile or a folder of its source cannot be read, or it is too large
    /// to stage); 75 when the catalog was busy before
    /// anything was written.
    #[command(after_long_help = COLLECTION_RUN_EXAMPLES)]
    Run {
        /// The collection to run (default: the only one configured)
        ///
        /// With several configured, name one.
        #[arg(value_name = "NAME")]
        collection: Option<String>,
        /// Which batch to run (0 = the first)
        ///
        /// Numbered against THIS run's own budget — the destination
        /// volume's recorded capacity, not the drive's generation. This
        /// matches `collection plan`'s numbering only when `plan` was run
        /// (`--generation <GEN>`) for the generation that volume was
        /// actually initialised as; otherwise the batch reviewed in `plan`
        /// is not necessarily batch N here.
        #[arg(long, default_value = "0")]
        batch: usize,
        // `--label LABEL`: the destination volume, exactly one (`RunLabel`,
        // ADR-0012 item 210); its help is the flag's own.
        #[command(flatten)]
        label: RunLabel,
        /// Initialize the destination first, on the blank cartridge in the drive
        ///
        /// `volume init LABEL`, as `volume write --init` runs it (a cartridge
        /// with no barcode takes the label as its barcode). The batch is then
        /// packed against the capacity the init records. If the run stops
        /// after the init, the volume stays initialized and the run says what
        /// to run next.
        #[arg(long)]
        init: bool,
        /// Once sealed and confirmed, move the tape to this location
        ///
        /// The volume and its cartridge, as `volume write --move-to` moves
        /// them. A location that does not exist is refused before anything
        /// is staged.
        #[arg(long, value_name = "LOCATION")]
        move_to: Option<String>,
        /// The tape drive, by its by-id path
        ///
        /// Defaults to the only configured drive; required when more than
        /// one is configured.
        #[arg(long)]
        device: Option<String>,
        /// Hash every staged slice in full before the tape moves
        ///
        /// As `volume write --prewrite-hash`, for every copy this run writes.
        #[arg(long)]
        prewrite_hash: bool,
        /// Fill each tape to at most this fraction: `0.99` or `99%`
        ///
        /// For this command only. Overrides the drive's `fill_ceiling`
        /// (default 97%).
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// How many units to stage at once (1 to 16; default `[staging] jobs`)
        ///
        /// As `stage create --jobs`; `[staging] jobs` is itself 1 by default.
        #[arg(long)]
        jobs: Option<usize>,
        #[command(flatten)]
        confirm: RunConfirmArgs,
        /// Number the batches as `collection plan --policy-aware` does
        ///
        /// The units a write would help (too few copies, a required location
        /// with no copy) are packed first.
        #[arg(long)]
        policy_aware: bool,
    },
}

/// `collection add --help`'s EXAMPLES (ADR-0012 item 211, OQ16).
const COLLECTION_ADD_EXAMPLES: &str = "\
EXAMPLES:
  One folder per unit, each a unit of the tenant family:
    tapectl collection add photos /srv/photos --tenant family

  A show/season layout, each season a unit, partial downloads left out:
    tapectl collection add tv /srv/tv --tenant family --unit-depth 2 --exclude '*.partial'

  See what it would add first:
    tapectl collection add photos /srv/photos --tenant family --dry-run

  Then register the units:
    tapectl collection sync";

/// `collection run --help`'s EXAMPLES (ADR-0012 item 211, OQ16).
const COLLECTION_RUN_EXAMPLES: &str = "\
EXAMPLES:
  See the batches first:
    tapectl collection plan

  The first copy of batch 0, onto the blank cartridge in the drive, then to its shelf:
    tapectl collection run photos --label L6-0001 --init --full-confirm --move-to home

  The second copy of what that run staged, on the next blank cartridge:
    tapectl volume write L6-0002 --init --full-confirm --move-to offsite

  The next batch (batch 0 again: the units written are no longer pending):
    tapectl collection run photos --label L6-0003 --init --full-confirm --move-to home";

/// `collection run --label`: the destination volume, exactly one (ADR-0012
/// item 210). A second `--label` is a usage error, from clap, naming the
/// rule: one copy per run. A run cannot write a second copy (tapectl drives
/// no changer, so a second cartridge needs a human to swap it in, and a run
/// has no point where that could happen), and a repeated `--label` used to
/// reach the run, which refused it only after resolving the collection. clap
/// refuses a repeated single-value flag on its own, with words that name no
/// rule, so the flag is taken as a list and [`FromArgMatches`] refuses a
/// second value with these.
///
/// [`FromArgMatches`]: clap::FromArgMatches
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLabel {
    pub label: String,
}

/// The clap id of [`RunLabel`]'s flag.
const RUN_LABEL: &str = "label";

/// The usage error for a second `--label`. It keeps the words "more than one
/// destination label" and "swap in the next cartridge", which the lifecycle
/// suite's collection-second-copy scenario reads.
fn one_label_per_run(labels: &[String]) -> String {
    format!(
        "collection run takes one --label, and was given {} ({}): it refuses more than one \
         destination label. One copy per run: tapectl drives no changer, so a second copy \
         needs a human to swap cartridges, and a run has no point where that could happen. \
         Run it with one --label for the first copy; for each further copy your policy asks \
         for, swap in the next cartridge and run `tapectl volume write <NEW-LABEL> --init \
         --full-confirm` against the same staged data.",
        labels.len(),
        labels.join(", ")
    )
}

impl clap::FromArgMatches for RunLabel {
    fn from_arg_matches(matches: &clap::ArgMatches) -> std::result::Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(
        matches: &mut clap::ArgMatches,
    ) -> std::result::Result<Self, clap::Error> {
        let labels: Vec<String> = matches
            .remove_many::<String>(RUN_LABEL)
            .map(Iterator::collect)
            .unwrap_or_default();
        match <[String; 1]>::try_from(labels) {
            Ok([label]) => Ok(RunLabel { label }),
            Err(labels) => Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                one_label_per_run(&labels),
            )),
        }
    }

    fn update_from_arg_matches(
        &mut self,
        matches: &clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        self.update_from_arg_matches_mut(&mut matches.clone())
    }

    fn update_from_arg_matches_mut(
        &mut self,
        matches: &mut clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches_mut(matches)?;
        Ok(())
    }
}

impl clap::Args for RunLabel {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.arg(
            clap::Arg::new(RUN_LABEL)
                .long("label")
                .value_name("LABEL")
                .required(true)
                .action(clap::ArgAction::Append)
                .help("The destination volume: one, since a run writes one copy")
                .long_help(
                    "Destination volume label: exactly one, since a run writes one copy. \
                     tapectl drives no changer, so a second copy needs a human to swap \
                     cartridges, and a run has no point where that could happen: a second \
                     --label is refused. The volume is already initialized on its own \
                     cartridge, or --init initializes it first. For each further copy, swap in \
                     the next cartridge after this run finishes and run `tapectl volume write \
                     <NEW-LABEL> --init --full-confirm` against the same staged data",
                ),
        )
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

/// `collection run`'s readback choice (ADR-0012 2026-10-07 item 31; item
/// 365 removed `--full-confirm-first`, which read back the same one copy).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct RunConfirmArgs {
    /// Read every copy this run writes back in full after sealing it
    ///
    /// As `volume write --full-confirm`.
    #[arg(long)]
    pub full_confirm: bool,
}

impl RunConfirmArgs {
    /// Which copies get the full readback.
    pub fn confirm(&self) -> collection::batch::RunConfirm {
        use collection::batch::RunConfirm;
        if self.full_confirm {
            RunConfirm::FullEvery
        } else {
            RunConfirm::Quick
        }
    }
}

/// Run a collection subcommand.
///
/// `global_dry_run` is the process-wide `--dry-run` (issue #230). `main.rs`
/// never handed it to this dispatcher, so `collection run --dry-run` staged
/// a whole batch and wrote a real tape — the worst instance of the gap,
/// since ADR-0003 makes a sealed volume immutable and the cartridge is
/// consumed. `Status`/`Plan` are reads with nothing to suppress.
///
/// Returns a process exit code (issue #45/H10 precedent, extended by issue
/// #285): 0 when every unit was processed cleanly, non-zero when at least
/// one unit anywhere was REFUSED because its own dotfile could not be
/// parsed (ADR-0012's 2026-09-22 amendment). A refused unit is never
/// reported by returning `Err` here — `Err` would abort before the healthy
/// units in the same collection ever ran, which is exactly the
/// whole-collection-abort bug this issue exists to fix. `main.rs` mirrors
/// the `Volume`/`Config::Check` arms: capture the code, then
/// `exit_if_nonzero`.
pub fn run(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    command: &CollectionCommands,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run: global_dry_run,
        yes: assume_yes,
    } = globals;
    match command {
        CollectionCommands::Add {
            name,
            root,
            tenant,
            unit_depth,
            exclude,
            archive_set,
            no_dotfiles,
        } => cmd_add(
            conn,
            paths,
            config,
            &NewCollection {
                name,
                root,
                tenant,
                unit_depth: *unit_depth,
                exclude,
                archive_set: archive_set.as_deref(),
                dotfiles: !*no_dotfiles,
            },
            globals,
        ),
        CollectionCommands::Remove { name } => cmd_remove(conn, paths, config, name, globals),
        // `Sync` declares its OWN `--dry-run` as well. The two are OR-ed,
        // but NOT because the global one was being dropped here: both args
        // carry the clap id `dry_run`, so clap propagates the global value
        // into the subcommand's own field and `tapectl --dry-run collection
        // sync` already behaved as a dry run before issue #230. That was
        // measured, not assumed — reverting this OR does not make
        // `a_global_dry_run_before_collection_sync_registers_nothing` fail.
        // The OR is here so the behaviour stops depending on that clap
        // detail: rename either field and the two spellings would silently
        // diverge. Neither can turn a dry run back into a real one.
        CollectionCommands::Sync { dry_run } => cmd_sync(
            conn,
            config,
            Globals {
                dry_run: *dry_run || global_dry_run,
                ..globals
            },
        ),
        CollectionCommands::Status => cmd_status(conn, config, json_output),
        CollectionCommands::Plan {
            copies,
            generation,
            device,
            fill_ceiling,
            policy_aware,
        } => cmd_plan(
            conn,
            // ADR-0012 item 214: with no drive configured, `--generation`
            // stands in for one; the fill ceiling flag reaches it too.
            &crate::config::planning_config(config, generation.as_deref(), device.as_deref())
                .with_fill_ceiling(*fill_ceiling),
            *copies,
            generation.as_deref(),
            device.as_deref(),
            *policy_aware,
            json_output,
        ),
        CollectionCommands::Run {
            collection: name,
            batch,
            label,
            init,
            move_to,
            device,
            prewrite_hash,
            fill_ceiling,
            jobs,
            confirm,
            policy_aware,
        } => {
            let config = &config.with_fill_ceiling(*fill_ceiling);
            let device = crate::cli::write_device(config, device.as_deref())?;
            let drive = collection::batch::DeviceRunDrive {
                conn,
                paths,
                config,
                device: &device,
                block_size: DEFAULT_BLOCK_SIZE,
                prewrite_hash: *prewrite_hash,
                assume_yes,
            };
            cmd_run(
                conn,
                paths,
                config,
                &RunRequest {
                    collection: name.as_deref(),
                    batch: *batch,
                    label: &label.label,
                    init: *init,
                    move_to: move_to.as_deref(),
                    jobs: *jobs,
                    confirm: confirm.confirm(),
                    policy_aware: *policy_aware,
                },
                &device,
                &drive,
                globals,
            )
        }
    }
}

/// What each unit in `batches` that a write would help falls short of
/// (`coverage::Shortfall::describe`), keyed by unit name — only the units
/// that fall short. JSON strings, so `--json` and the plain listing print
/// the same words.
fn shortfalls<'a>(
    conn: &Connection,
    config: &Config,
    batches: impl Iterator<Item = &'a collection::selector::Batch>,
) -> Result<std::collections::HashMap<String, serde_json::Value>> {
    let mut out = std::collections::HashMap::new();
    for name in batches.flat_map(|b| b.unit_names()) {
        let Some(unit) = crate::db::queries::get_unit_by_name(conn, name)? else {
            continue;
        };
        let short = crate::policy::coverage::unit_shortfall(conn, config, &unit)?;
        if short.any() {
            out.insert(
                name.to_string(),
                serde_json::Value::String(short.describe()),
            );
        }
    }
    Ok(out)
}

/// With no collection configured, `sync`, `status` and `plan` print an
/// empty list under `--json`, the shape they print for several (ADR-0012
/// item 220), and otherwise name the command that adds one.
fn no_collections(json_output: bool) {
    if json_output {
        crate::render::print_json(&serde_json::json!([]));
    } else {
        println!("no collection is configured; {}", collection::ADD_ONE);
    }
}

/// Exit code for a `collection` command carrying a `refused`-unit list
/// (ADR-0012's 2026-09-22 amendment, issue #285). Mirrors the `audit`/`db
/// fsck` convention (0=clean, 1=warning, 2=violation): a refused unit is a
/// per-unit fault the command already worked around — every OTHER unit
/// still ran — so it is a warning, not a hard error. `EXIT_ERROR` stays
/// reserved for a genuine collection-wide failure (a bad root, a DB error)
/// that still propagates as `Err` and is handled by `main.rs`'s one error
/// path (`render_error`, then `error::exit_reporting_with`), exactly as `db
/// fsck`'s "the integrity check itself
/// failing is a violation, full stop" reasons about its own 1-vs-2 split.
fn refused_exit_code(any_refused: bool) -> i32 {
    if any_refused {
        crate::error::EXIT_WARNING
    } else {
        crate::error::EXIT_SUCCESS
    }
}

/// `refused`, shaped for `--json` output (issue #285: "if --json is set,
/// the refusals must appear in the JSON too, not only on stderr").
fn refused_json(refused: &[RefusedUnit]) -> Vec<serde_json::Value> {
    refused
        .iter()
        .map(|r| {
            serde_json::json!({
                "unit": r.unit_name,
                "path": r.path,
                "reason": r.reason,
            })
        })
        .collect()
}

/// Plain-text report for `refused`, shared by all four commands: names each
/// refused unit, marks it clearly as never archived (ADR-0012's 2026-09-22
/// amendment — refused, not best-effort). `r.reason` already carries the
/// dotfile's own path (issue #285's `read_dotfile` fix), so it is not
/// repeated here.
fn print_refused_plain(refused: &[RefusedUnit]) {
    for r in refused {
        println!("{}", refused_line(r));
    }
}

/// One refused unit's line. A walk error's reason starts "unreadable: " and is
/// not the dotfile's (item 358, Q88).
fn refused_line(r: &RefusedUnit) -> String {
    // Item 365 (Q13): a unit too large to stage says so itself.
    let why = if r.reason.starts_with("unreadable: ")
        || r.reason
            .starts_with(crate::collection::plan::TOO_LARGE_TO_STAGE)
    {
        ""
    } else {
        "its dotfile was refused: "
    };
    format!(
        "  REFUSED (not archived): unit \"{}\" — {why}{}",
        r.unit_name, r.reason
    )
}

/// `outside` (issue #382), shaped for `--json`.
fn outside_json(outside: &[OutsideEntry]) -> Vec<serde_json::Value> {
    outside
        .iter()
        .map(|e| serde_json::json!({"path": e.path, "kind": e.kind.label()}))
        .collect()
}

/// Plain-text report for `outside` (issue #382), shared by `sync` and
/// `status`: a count, then each entry by its path under the root, then the
/// two ways out (ADR-0012 item 220). Nothing when there is none, so a clean
/// collection reads as before.
fn print_outside_plain(collection: &str, outside: &[OutsideEntry]) {
    let n = outside.len();
    match n {
        0 => return,
        1 => {
            println!("  OUTSIDE ANY UNIT (not archived): 1 entry under the root belongs to no unit")
        }
        _ => println!(
            "  OUTSIDE ANY UNIT (not archived): {n} entries under the root belong to no unit"
        ),
    }
    for e in outside {
        println!("    {} ({})", e.path, e.kind.label());
    }
    println!(
        "    move each into a unit folder, or exclude it: tapectl config add \
         'collections[{collection}].exclude' PATTERN"
    );
}

/// `3 pending (2 never archived, 1 dirty)`: Pending as CONTEXT.md means it,
/// with its two forms beside it, a form that is zero left out (and the
/// parentheses with both). Always present, `0 pending` included, so the
/// line keeps its shape (ADR-0012 item 207).
fn pending_phrase(never_archived: usize, dirty: usize) -> String {
    let forms: Vec<String> = [(never_archived, "never archived"), (dirty, "dirty")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, form)| format!("{n} {form}"))
        .collect();
    match forms.is_empty() {
        true => format!("{} pending", never_archived + dirty),
        false => format!("{} pending ({})", never_archived + dirty, forms.join(", ")),
    }
}

/// ` · 3 staged, awaiting a write`, or nothing when no unit is.
fn staged_phrase(staged: usize) -> String {
    match staged {
        0 => String::new(),
        n => format!(" · {n} staged, awaiting a write"),
    }
}

/// `collection status`'s line for one collection (ADR-0012 item 207):
/// `3 pending (2 never archived, 1 dirty) · 3 staged, awaiting a write · 3
/// under-copied · 1 missing`, each part after the first left out at zero.
fn status_line(name: &str, s: &collection::status::CollectionStatus, staged: usize) -> String {
    let mut line = format!(
        "collection \"{name}\": {}{}",
        pending_phrase(s.never_archived, s.dirty),
        staged_phrase(staged)
    );
    if s.under_copied > 0 {
        line.push_str(&format!(" · {} under-copied", s.under_copied));
    }
    if s.missing > 0 {
        line.push_str(&format!(" · {} missing", s.missing));
    }
    line
}

/// The unit names with a stage set held in staging that is still owed a
/// copy: Staged in CONTEXT.md's sense, and `stage list --owing`'s rows (the
/// one selection, `cli::stage::stage_set_rows`), read once per command.
fn owing_units(conn: &Connection, config: &Config) -> Result<HashSet<String>> {
    Ok(
        crate::cli::stage::stage_set_rows(conn, config, crate::cli::stage::Shown::Held)?
            .into_iter()
            .filter(|row| row.owing)
            .map(|row| row.unit)
            .collect(),
    )
}

/// The units of the collection whose canonical root is `root` that
/// `owing` names, in name order.
fn staged_under(conn: &Connection, root: &str, owing: &HashSet<String>) -> Result<Vec<String>> {
    let mut names: Vec<String> = collection::units_under_root(conn, root)?
        .into_iter()
        .map(|u| u.name)
        .filter(|name| owing.contains(name))
        .collect();
    names.sort();
    Ok(names)
}

/// The line for a collection that could not be read at all: one per
/// problem, under its name.
fn print_collection_errors(name: &str, errors: &[String]) {
    for e in errors {
        println!(
            "collection \"{name}\": {}: {e}",
            crate::render::verdict("error")
        );
    }
}

/// `collection sync`'s JSON object for one collection: the same keys
/// whatever happened, the counts `null` when its own problems stopped it.
fn sync_json(
    name: &str,
    r: &collection::sync::SyncReport,
    staged: Option<usize>,
    dry_run: bool,
) -> serde_json::Value {
    use collection::Severity;
    let stopped = r.problems.iter().any(|p| p.folder.is_none());
    let count = |n: usize| (!stopped).then_some(n);
    let messages = |severity: Severity| {
        r.problems
            .iter()
            .filter(|p| p.severity == severity)
            .map(|p| p.message.clone())
            .collect::<Vec<_>>()
    };
    serde_json::json!({
        "collection": name,
        "dry_run": dry_run,
        "created": count(r.created),
        "completed": count(r.completed),
        "refused_folders": count(r.refused_folders()),
        "moved": count(r.moved),
        "reactivated": count(r.reactivated),
        "missing": count(r.missing),
        "missing_units": r.missing_units.iter().map(|(unit, path)| {
            serde_json::json!({"unit": unit, "path": path})
        }).collect::<Vec<_>>(),
        // ADR-0012 item 207: pending as CONTEXT.md means it, and its forms.
        "pending": count(r.pending()),
        "never_archived": count(r.never_archived),
        "dirty": count(r.dirty),
        "staged": staged,
        "errors": messages(Severity::Error),
        "warnings": messages(Severity::Warning),
        "refused": refused_json(&r.refused),
        "outside": outside_json(&r.outside),
        "tenant_differs": r.tenant_differs.iter().map(|(unit, tenant)| {
            serde_json::json!({"unit": unit, "tenant": tenant})
        }).collect::<Vec<_>>(),
    })
}

/// `collection sync`'s text for one collection: `would create N; M
/// refused` in a dry run, `N created; M refused` in a real one (ADR-0012
/// item 220), then each problem, warning and entry outside every unit.
fn print_sync_plain(
    lib: &crate::config::CollectionConfig,
    r: &collection::sync::SyncReport,
    staged: usize,
    dry_run: bool,
) {
    use collection::Severity;
    let name = &lib.name;
    if r.problems.iter().any(|p| p.folder.is_none()) {
        let errors: Vec<String> = r.problems.iter().map(|p| p.message.clone()).collect();
        print_collection_errors(name, &errors);
        return;
    }
    let (mode, created) = match dry_run {
        true => (" (dry run)", format!("would create {}", r.created)),
        false => ("", format!("{} created", r.created)),
    };
    let completed = match r.completed {
        0 => String::new(),
        n => format!(", {n} completed"),
    };
    println!(
        "collection \"{name}\"{mode}: {created}{completed}; {} refused · {} moved, {} reactivated, \
         {} missing · {}{}",
        r.refused_folders(),
        r.moved,
        r.reactivated,
        r.missing,
        pending_phrase(r.never_archived, r.dirty),
        staged_phrase(staged),
    );
    if r.completed > 0 {
        println!(
            "  completed: {} registered before 1.9.0 without their {}; {} with each unit's own \
             identity",
            crate::render::plural(r.completed as i64, "unit", "units"),
            crate::unit::dotfile::UNIT_DOTFILE,
            if dry_run {
                "it would be written"
            } else {
                "written now"
            },
        );
    }
    for p in &r.problems {
        let word = match p.severity {
            Severity::Error => "error",
            Severity::Warning => "refused",
        };
        println!("  {}: {}", crate::render::verdict(word), p.message);
    }
    for (unit, tenant) in &r.tenant_differs {
        println!(
            "  {}: unit \"{unit}\" is owned by tenant \"{tenant}\", not the collection's \"{}\"; \
             it keeps its owner (new units go to \"{}\")",
            crate::render::verdict("warning"),
            lib.tenant,
            lib.tenant
        );
    }
    for (unit, path) in &r.missing_units {
        println!(
            "  {}: unit \"{unit}\": its folder {path} is gone; {} missing (never deleted)",
            crate::render::verdict("warning"),
            if dry_run {
                "it would be marked"
            } else {
                "marked"
            },
        );
    }
    print_refused_plain(&r.refused);
    print_outside_plain(name, &r.outside);
}

fn cmd_sync(conn: &Connection, config: &Config, globals: Globals) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    if config.collections.is_empty() {
        no_collections(json_output);
        return Ok(crate::error::EXIT_SUCCESS);
    }

    let owing = owing_units(conn, config)?;
    let mut rows = Vec::new();
    let mut seen = Vec::new();
    for lib in &config.collections {
        // Issue #337, #382 and ADR-0012 item 220: every unit a sync could
        // not register, every entry no unit holds and every unit marked
        // missing is never archived, so each makes the exit status say so;
        // each collection's own problems are its own (OQ6).
        let report = collection::sync::sync_collection_with_config(conn, config, lib, dry_run)?;
        seen.extend(report.severities());
        let staged = match report.problems.iter().any(|p| p.folder.is_none()) {
            true => None,
            false => Some(staged_under(conn, &collection::canonical_root(lib)?, &owing)?.len()),
        };
        rows.push((lib, report, staged));
    }

    if json_output {
        let json: Vec<serde_json::Value> = rows
            .iter()
            .map(|(lib, r, staged)| sync_json(&lib.name, r, *staged, dry_run))
            .collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else {
        for (lib, r, staged) in &rows {
            print_sync_plain(lib, r, staged.unwrap_or(0), dry_run);
        }
    }
    Ok(collection::Severity::exit_code(seen))
}

/// One collection's `collection status`: its scan, or the problems that
/// stopped it.
struct StatusRow<'a> {
    name: &'a str,
    status: Option<collection::status::CollectionStatus>,
    staged: usize,
    /// What each unit's newest snapshot left out (#542).
    left_out: Vec<collection::status::NamedLeftOut>,
    errors: Vec<String>,
}

/// `collection status --json`'s `left_out` (#542): for each unit whose
/// newest snapshot left something out, its version, the files and bytes
/// left out, and the rows in `snapshot create --json`'s shape.
fn left_out_status_json(left: &[collection::status::NamedLeftOut]) -> Vec<serde_json::Value> {
    left.iter()
        .filter(|u| !u.left.rows.is_empty())
        .map(|u| {
            serde_json::json!({
                "unit": u.unit,
                "version": u.left.version,
                "files": u.left.files(),
                "bytes": u.left.bytes(),
                "left_out": u.left.rows.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// `collection status`'s lines for what each unit's newest snapshot left
/// out (#542): a count and bytes, one line a unit; none for a unit that
/// left nothing out. Last, one line counting the units whose newest snapshot
/// does not say (taken before 2.5.0, or rebuilt from a tape that does not):
/// nothing recorded is not nothing left out.
fn left_out_status_lines(left: &[collection::status::NamedLeftOut]) -> Vec<String> {
    let mut lines: Vec<String> = left
        .iter()
        .filter(|u| !u.left.rows.is_empty())
        .map(|u| {
            format!(
                "  LEFT OUT (not archived): unit \"{}\" v{}: {}, {} \
                 (`collection status --json` names them)",
                u.unit,
                u.left.version,
                crate::render::plural(u.left.files(), "file", "files"),
                crate::util::format_bytes_binary(u.left.bytes()),
            )
        })
        .collect();
    let silent = left
        .iter()
        .filter(|u| u.left.rows.is_empty() && !u.left.recorded)
        .count();
    if silent > 0 {
        lines.push(format!(
            "  not recorded: what the newest snapshot of {} left out",
            crate::render::plural(silent as i64, "unit", "units")
        ));
    }
    lines
}

fn cmd_status(conn: &Connection, config: &Config, json_output: bool) -> Result<i32> {
    use collection::Severity;
    if config.collections.is_empty() {
        no_collections(json_output);
        return Ok(crate::error::EXIT_SUCCESS);
    }

    let owing = owing_units(conn, config)?;
    let mut rows = Vec::new();
    let mut seen = Vec::new();
    for lib in &config.collections {
        // ADR-0012 item 220: a missing root or an unknown tenant is this
        // collection's error, said as one, and the next is still shown.
        let errors = collection::collection_problems(conn, lib)?;
        if !errors.is_empty() {
            seen.push(Severity::Error);
            rows.push(StatusRow {
                name: &lib.name,
                status: None,
                staged: 0,
                left_out: Vec::new(),
                errors,
            });
            continue;
        }
        let status = collection::status::status_for_collection(conn, config, lib)?;
        if !status.refused.is_empty() || !status.outside.is_empty() || status.missing > 0 {
            seen.push(Severity::Warning);
        }
        let staged = staged_under(conn, &collection::canonical_root(lib)?, &owing)?.len();
        // #542: what each unit's newest snapshot left out. A report, not a
        // fault: it leaves the exit status as it is.
        let left_out = collection::status::left_out_for_collection(conn, lib)?;
        rows.push(StatusRow {
            name: &lib.name,
            status: Some(status),
            staged,
            left_out,
            errors: Vec::new(),
        });
    }

    if json_output {
        let json: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let s = row.status.as_ref();
                serde_json::json!({
                    "collection": row.name,
                    // ADR-0012 item 207: pending as CONTEXT.md means it, its
                    // two forms, and the staged units awaiting a write.
                    "pending": s.map(|s| s.pending()),
                    "never_archived": s.map(|s| s.never_archived),
                    "dirty": s.map(|s| s.dirty),
                    "staged": s.map(|_| row.staged),
                    "missing": s.map(|s| s.missing),
                    "under_copied": s.map(|s| s.under_copied),
                    "refused": s.map(|s| refused_json(&s.refused)).unwrap_or_default(),
                    "outside": s.map(|s| outside_json(&s.outside)).unwrap_or_default(),
                    "left_out": left_out_status_json(&row.left_out),
                    "errors": row.errors,
                })
            })
            .collect();
        crate::render::print_json(&serde_json::Value::Array(json));
    } else {
        for row in &rows {
            match &row.status {
                None => print_collection_errors(row.name, &row.errors),
                Some(s) => {
                    println!("{}", status_line(row.name, s, row.staged));
                    print_refused_plain(&s.refused);
                    print_outside_plain(row.name, &s.outside);
                    for line in left_out_status_lines(&row.left_out) {
                        println!("{line}");
                    }
                }
            }
        }
    }
    Ok(Severity::exit_code(seen))
}

/// `collection add`'s arguments.
struct NewCollection<'a> {
    name: &'a str,
    root: &'a str,
    tenant: &'a str,
    unit_depth: usize,
    exclude: &'a [String],
    archive_set: Option<&'a str>,
    dotfiles: bool,
}

impl NewCollection<'_> {
    fn config(&self) -> crate::config::CollectionConfig {
        crate::config::CollectionConfig {
            name: self.name.to_string(),
            root: self.root.to_string(),
            tenant: self.tenant.to_string(),
            unit_depth: self.unit_depth,
            exclude: self.exclude.to_vec(),
            archive_set: self.archive_set.map(str::to_string),
            dotfiles: self.dotfiles,
            snapshot_command: None,
            release_command: None,
        }
    }

    /// The `[[collections]]` table, as the `field=value` list
    /// `config_edit::plan_collection_add` takes: each value TOML text, so a
    /// name such as `2024` stays a string. A key at its default is left
    /// out, as an operator writing the table would.
    fn fields(&self) -> Vec<String> {
        let q = |v: &str| toml_edit::Value::from(v).to_string().trim().to_string();
        let mut fields = vec![
            format!("name={}", q(self.name)),
            format!("root={}", q(self.root)),
            format!("tenant={}", q(self.tenant)),
        ];
        if self.unit_depth != 1 {
            fields.push(format!("unit_depth={}", self.unit_depth));
        }
        if !self.exclude.is_empty() {
            let list: toml_edit::Array = self.exclude.iter().map(String::as_str).collect();
            fields.push(format!("exclude={}", list.to_string().trim()));
        }
        if let Some(set) = self.archive_set {
            fields.push(format!("archive_set={}", q(set)));
        }
        if !self.dotfiles {
            fields.push("dotfiles=false".to_string());
        }
        fields
    }
}

/// `collection add` (ADR-0012 item 206): refuse what would make the
/// collection unusable, check the access the user tapectl runs as needs
/// (`collection::access`), write the table, then show the sync dry run.
fn cmd_add(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    new: &NewCollection<'_>,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let refuse = |why: String| Err(TapectlError::Other(why));
    collection::validate_collection_name(new.name)?;
    if config.collections.iter().any(|c| c.name == new.name) {
        return refuse(format!(
            "a collection named \"{}\" is already configured in {}; choose another name",
            new.name,
            paths.config_file.display()
        ));
    }
    if !std::path::Path::new(new.root).is_absolute() {
        return refuse(format!(
            "ROOT \"{}\" is not an absolute path: give the whole path, from /",
            new.root
        ));
    }
    let canonical = std::fs::canonicalize(new.root).map_err(|e| {
        TapectlError::Other(format!(
            "ROOT \"{}\" does not exist or cannot be reached: {e}",
            new.root
        ))
    })?;
    if !canonical.is_dir() {
        return refuse(format!("ROOT \"{}\" is not a directory", new.root));
    }
    if new.unit_depth == 0 {
        return refuse(
            "--unit-depth 0 would make ROOT itself the unit: give 1 for its subfolders, 2 for \
             theirs"
                .to_string(),
        );
    }
    match crate::db::queries::get_tenant_by_name(conn, new.tenant)? {
        None => {
            return refuse(format!(
                "tenant \"{}\" does not exist: `tapectl tenant list` names the tenants, and \
                 `tapectl tenant add NAME` adds one",
                new.tenant
            ));
        }
        // Item 356 Q73: a deleted tenant is not a target.
        Some(t) => crate::tenant::refuse_deleted(&t)?,
    }
    crate::db::queries::resolve_archive_set(conn, new.archive_set)?;
    if let Some(other) = config
        .collections
        .iter()
        .find(|c| collection::roots_overlap(new.root, &c.root))
    {
        return refuse(format!(
            "ROOT \"{}\" overlaps collection \"{}\" (root \"{}\"): a folder would belong to two \
             collections. Give a root outside it, and holding none",
            new.root, other.name, other.root
        ));
    }
    let lib = new.config();
    let access = collection::access::check(&canonical, &lib);
    if let Some(grant) = access.grant() {
        return refuse(grant);
    }

    let file = &paths.config_file;
    let original = std::fs::read_to_string(file)?;
    let planned = crate::config_edit::plan_collection_add(&original, file, new.fields())?;
    for w in &planned.warnings {
        eprintln!("{w}");
    }
    if !dry_run {
        crate::config_edit::replace_file(file, &original, &planned.new_text)?;
    }

    // The sync this collection would get now: nothing is registered by it.
    let mut with = config.clone();
    with.collections.push(lib.clone());
    let preview = collection::sync::sync_collection_with_config(conn, &with, &lib, true)?;
    if json_output {
        crate::render::print_json(&serde_json::json!({
            "collection": new.name,
            "file": file.display().to_string(),
            "added": !dry_run,
            "dry_run": dry_run,
            "table": planned.json["table"],
            "sync_preview": sync_json(new.name, &preview, Some(0), true),
        }));
    } else {
        let what = format!(
            "collection \"{}\" (root {}, tenant {}, a unit per folder {} below the root{})",
            new.name,
            new.root,
            new.tenant,
            crate::render::plural(new.unit_depth as i64, "level", "levels"),
            if new.dotfiles {
                ""
            } else {
                ", known by path: no dotfiles"
            },
        );
        match dry_run {
            true => println!(
                "would add {what} to {} (DRY RUN — no changes made)",
                file.display()
            ),
            false => println!("added {what} to {}", file.display()),
        }
        println!("its sync, as `tapectl collection sync` would run it now:");
        print_sync_plain(&lib, &preview, 0, true);
    }
    Ok(crate::error::EXIT_SUCCESS)
}

/// `collection remove` (ADR-0012 item 206, the coordinator's OQ23): the
/// table goes, and the collection's units stay registered and untouched. No
/// sync walks the root after this, so none of them is ever marked missing
/// for it; `collection status`, which shows the configured collections,
/// says nothing of them, and `unit list` and `audit` go on showing them as
/// the ordinary units they are.
fn cmd_remove(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    name: &str,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let lib = collection::find_collection(config, name)?;
    let root = collection::canonical_root(lib)
        .unwrap_or_else(|_| lib.root.trim_end_matches('/').to_string());
    let units = collection::units_under_root(conn, &root)?.len();

    let file = &paths.config_file;
    let original = std::fs::read_to_string(file)?;
    let planned = crate::config_edit::plan_collection_remove(&original, file, name)?;
    if !dry_run {
        crate::config_edit::replace_file(file, &original, &planned.new_text)?;
    }
    if json_output {
        crate::render::print_json(&serde_json::json!({
            "collection": name,
            "file": file.display().to_string(),
            "removed": !dry_run,
            "dry_run": dry_run,
            "units_kept": units,
        }));
    } else {
        let kept = crate::render::plural(units as i64, "unit", "units");
        match dry_run {
            true => println!(
                "would remove collection \"{name}\" from {}; its {kept} would stay registered \
                 and untouched (DRY RUN — no changes made)",
                file.display()
            ),
            false => println!(
                "removed collection \"{name}\" from {}; its {kept} {} registered and \
                 untouched (`tapectl unit list` names them), and no sync walks {} now",
                file.display(),
                if units == 1 { "stays" } else { "stay" },
                lib.root
            ),
        }
    }
    Ok(crate::error::EXIT_SUCCESS)
}

/// `collection plan`'s `largest_unit` JSON object, or `null` when nothing is
/// pending (issue #456).
fn largest_unit_json(largest: Option<&collection::plan::LargestUnit>) -> serde_json::Value {
    match largest {
        None => serde_json::Value::Null,
        Some(l) => serde_json::json!({
            "name": l.name,
            "bytes": l.size_bytes,
            "tape_budget_bytes": l.tape_budget_bytes,
            "percent_of_tape_budget": l.percent_of_tape_budget,
            "above_a_tenth_of_a_cartridge": l.above_a_tenth_of_a_cartridge,
        }),
    }
}

/// `collection plan`'s largest-unit line (issue #456): the unit, its size and
/// its share of the tape; past a tenth of a cartridge it says why that
/// matters (ADR-0012 2026-10-15 item 69).
fn largest_unit_line(l: &collection::plan::LargestUnit) -> String {
    let mut line = format!(
        "largest unit: {}, {} ({:.1}% of the tape's {} budget)",
        l.name,
        crate::util::format_bytes_binary(i64::try_from(l.size_bytes).unwrap_or(i64::MAX)),
        l.percent_of_tape_budget,
        crate::util::format_bytes_binary(i64::try_from(l.tape_budget_bytes).unwrap_or(i64::MAX)),
    );
    if l.above_a_tenth_of_a_cartridge {
        line.push_str(
            " — above a tenth of a cartridge: the packing order (alphabetical next-fit) \
             is due a re-examination (ADR-0012 2026-10-15 item 69)",
        );
    }
    line
}

/// The lines naming where a batch's units sit on its tape past the fill
/// ceiling ([`collection::plan::BatchPlacement`]): the units planned past it
/// (ADR-0012 item 113) and the unit that carries the plan past its bound
/// (items 123, 288 and 289), which continues on the next cartridge. None when
/// the batch fits under the ceiling.
fn placement_lines(at: &collection::plan::BatchPlacement) -> Vec<String> {
    let mut lines = Vec::new();
    if !at.past_ceiling.is_empty() {
        lines.push(format!(
            "past the fill ceiling (the tape's early warning may end it inside one; the rest \
             of that unit continues on the next cartridge): {}",
            at.past_ceiling.join(", ")
        ));
    }
    if let Some(unit) = &at.continues {
        lines.push(format!(
            "last on its batch's tape, continued on the next cartridge: {unit}"
        ));
    }
    lines
}

/// The line after `collection plan`'s cartridge count when a batch has a
/// unit that spans (#478): its continuation takes room the count does not.
const SPAN_COUNT_CAVEAT: &str = "the count is a minimum: a unit that continues on the next \
                                 cartridge goes there ahead of the units planned there";

/// The line after `collection plan`'s batches (ADR-0012 item 289): the plan
/// reads sizes estimated before staging, and a run goes by the staged ones.
const RUN_MAY_TAKE_MORE: &str = "a run may take more than a batch lists: the batch is sized by \
                                 estimate, and when its staged units pack smaller the run \
                                 stages the next units until the plan passes the tape's bound";

/// Every file the run's release could not remove (issue #108): the
/// whole-set release's and the per-slice release's. Their `staging_path`
/// rows are already nulled, so no later `stage clean` can find them.
fn stranded_paths(report: &collection::batch::BatchExecutionReport) -> Vec<&std::path::Path> {
    report
        .cleaned
        .iter()
        .flat_map(|c| c.stranded.iter())
        .chain(report.slices.stranded.iter())
        .map(|p| p.as_path())
        .collect()
}

/// The stderr warning naming [`stranded_paths`], as `volume write` words it,
/// or `None` when every file went.
fn stranded_warning(label: &str, stranded: &[&std::path::Path]) -> Option<String> {
    if stranded.is_empty() {
        return None;
    }
    let mut msg = format!(
        "warning: volume \"{label}\" is sealed and confirmed and counts as a copy, but {} could \
         NOT be removed and no later `stage clean` can find {}. Remove by hand:",
        crate::render::plural(stranded.len() as i64, "staged file", "staged files"),
        if stranded.len() == 1 { "it" } else { "them" },
    );
    for p in stranded {
        msg.push_str(&format!("\n  {}", p.display()));
    }
    Some(msg)
}

fn cmd_plan(
    conn: &Connection,
    config: &Config,
    copies: Option<i64>,
    generation: Option<&str>,
    device: Option<&str>,
    policy_aware: bool,
    json_output: bool,
) -> Result<i32> {
    use collection::Severity;
    if config.collections.is_empty() {
        no_collections(json_output);
        return Ok(crate::error::EXIT_SUCCESS);
    }
    // No drive to plan against is no collection's problem: refused here,
    // before any collection is read, as each plan below would refuse it.
    // By configuration alone (ADR-0012 item 214): a plan opens no device and
    // asks nothing of one, so a drive that is not attached plans as well.
    crate::config::resolve_planning_backend(config, device)?;

    let owing = owing_units(conn, config)?;
    let mut rows = Vec::new();
    let mut broken: Vec<(&str, Vec<String>)> = Vec::new();
    let mut seen = Vec::new();
    for lib in &config.collections {
        // ADR-0012 item 220: a collection's own problems are its error, and
        // the next is still planned.
        let errors = collection::collection_problems(conn, lib)?;
        if !errors.is_empty() {
            seen.push(Severity::Error);
            broken.push((&lib.name, errors));
            continue;
        }
        let (packed, tape) = collection::plan::plan_for_collection_with_budget(
            conn,
            config,
            lib,
            generation,
            device,
            policy_aware,
        )?;
        if !packed.refused.is_empty() {
            seen.push(Severity::Warning);
        }
        // Issue #456: the largest unit beside the tape, so ADR-0012 item 69's
        // trigger (a unit above a tenth of a cartridge) is visible.
        let largest = collection::plan::largest_unit(&packed.batches, &tape);
        // ADR-0012 item 207: the staged units, which no batch holds, and the
        // write they wait for.
        let staged = staged_under(conn, &collection::canonical_root(lib)?, &owing)?;
        // Finding U9 (ADR-0012 item 347, Q26): the copies `volume plan`
        // would plan for these units, `--copies` over it.
        let planned = crate::cli::volume::plan_copies_of(
            conn,
            config,
            packed.batches.iter().flat_map(|b| b.unit_names()),
            copies,
        )?;
        rows.push((lib.name.clone(), packed, largest, tape, staged, planned));
    }
    // `--policy-aware` (issue #144): what each prioritised unit falls short
    // of, printed beside it so the order explains itself.
    let findings = if policy_aware {
        shortfalls(
            conn,
            config,
            rows.iter().flat_map(|(_, p, _, _, _, _)| p.batches.iter()),
        )?
    } else {
        std::collections::HashMap::new()
    };

    if json_output {
        let mut json: Vec<serde_json::Value> = rows
            .iter()
            .map(|(name, packed, largest, tape, staged, planned)| {
                let copies = planned.copies;
                let batches = &packed.batches;
                let refused = &packed.refused;
                let batch_json: Vec<serde_json::Value> = batches
                    .iter()
                    .enumerate()
                    .map(|(i, b)| {
                        let at = packed.placement(b);
                        serde_json::json!({
                            "index": i,
                            "units": b.unit_names(),
                            "total_bytes": b.total_bytes,
                            "padded_bytes": b.padded_bytes,
                            // ADR-0012 item 113: empty unless the drive
                            // declares post_warning_bytes.
                            "past_ceiling": at.past_ceiling,
                            // Items 288 and 289: the unit that carries the
                            // plan past its bound and continues on the next
                            // cartridge; null when the batch fits.
                            "continues": at.continues,
                            "findings": b
                                .unit_names()
                                .into_iter()
                                .filter_map(|u| findings.get(u).map(|f| (u.to_string(), f.clone())))
                                .collect::<serde_json::Map<String, serde_json::Value>>(),
                        })
                    })
                    .collect();
                serde_json::json!({
                    "collection": name,
                    "copies": copies,
                    // Finding U9, additive as in `volume plan`: where
                    // `copies` came from, "--copies" or "copy floor", and
                    // the unit whose floor it is (null unless "copy floor").
                    "copies_from": planned.from(),
                    "copy_floor_unit": planned.floor_of,
                    "policy_aware": policy_aware,
                    "batches": batch_json,
                    "cartridges_needed": batches.len() as i64 * copies,
                    "largest_unit": largest_unit_json(largest.as_ref()),
                    "refused": refused_json(refused),
                    // ADR-0012 item 113: what one tape takes under the fill
                    // ceiling, and what a batch is packed to (the same
                    // figure unless the drive declares post_warning_bytes).
                    "fill_bytes": tape.bytes,
                    "packing_bytes": tape.packing_bytes(),
                    // ADR-0012 item 207.
                    "staged": staged,
                    "write_staged": (!staged.is_empty()).then_some(WRITE_STAGED),
                    "errors": Vec::<String>::new(),
                })
            })
            .collect();
        // A collection its problems stopped: the same keys, nothing planned.
        json.extend(broken.iter().map(|(name, errors)| {
            serde_json::json!({
                "collection": name,
                // Nothing planned, so no floor to read: `--copies` or null.
                "copies": copies,
                "copies_from": copies.map(|_| "--copies"),
                "copy_floor_unit": null,
                "policy_aware": policy_aware,
                "batches": null,
                "cartridges_needed": null,
                "largest_unit": null,
                "refused": [],
                "fill_bytes": null,
                "packing_bytes": null,
                "staged": [],
                "write_staged": null,
                "errors": errors,
            })
        }));
        crate::render::print_json(&serde_json::Value::Array(json));
    } else {
        for (name, packed, largest, tape, staged, planned) in &rows {
            let copies = planned.copies;
            let (batches, refused) = (&packed.batches, &packed.refused);
            if batches.is_empty() {
                println!("collection \"{name}\": nothing pending");
            } else {
                println!(
                    "collection \"{name}\" plan ({}):",
                    planned.describe_among("planned")
                );
                // ADR-0012 item 113: printed only when the drive declares
                // post_warning_bytes; every other line is as before.
                if tape.plan_bound_bytes.is_some() {
                    println!("  packing: {}", tape.describe_packing());
                }
                for (i, b) in batches.iter().enumerate() {
                    println!(
                        "  batch {i}: {}, {} raw, {} on-tape (padded)",
                        crate::render::plural(b.units.len() as i64, "unit", "units"),
                        crate::util::format_bytes_binary(b.total_bytes as i64),
                        crate::util::format_bytes_binary(b.padded_bytes as i64),
                    );
                    for u in b.unit_names() {
                        match findings.get(u) {
                            Some(serde_json::Value::String(f)) => println!("    {u}  ({f})"),
                            _ => println!("    {u}"),
                        }
                    }
                    for line in placement_lines(&packed.placement(b)) {
                        println!("    {line}");
                    }
                }
                println!(
                    "  {} x {} = {} needed",
                    crate::render::plural(batches.len() as i64, "batch", "batches"),
                    crate::render::plural(copies, "copy", "copies"),
                    crate::render::plural(batches.len() as i64 * copies, "cartridge", "cartridges"),
                );
                if batches
                    .iter()
                    .any(|b| packed.placement(b).continues.is_some())
                {
                    println!("  {SPAN_COUNT_CAVEAT}");
                }
                if !batches.is_empty() {
                    println!("  {RUN_MAY_TAKE_MORE}");
                }
                if let Some(l) = largest {
                    println!("  {}", largest_unit_line(l));
                }
            }
            // Printed regardless of whether `batches` is empty — the
            // `continue` this replaced (issue #285) used to skip refusal
            // reporting whenever a collection's ENTIRE pending set was
            // refused, which is exactly the case that most needs it.
            print_refused_plain(refused);
            if !staged.is_empty() {
                println!(
                    "  staged, awaiting a write: {}: {}",
                    crate::render::plural(staged.len() as i64, "unit", "units"),
                    staged.join(", ")
                );
                println!("    write them: {WRITE_STAGED}");
            }
        }
        for (name, errors) in &broken {
            print_collection_errors(name, errors);
        }
    }
    Ok(Severity::exit_code(seen))
}

/// The command that writes what is staged (ADR-0012 item 207): the
/// one-command copy `volume write`'s help gives, onto a new cartridge.
const WRITE_STAGED: &str =
    "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>";

/// What the operator asked of one `collection run` (ADR-0012 item 210).
pub(crate) struct RunRequest<'a> {
    /// `NAME`: the collection, or `None` for the only one configured.
    pub collection: Option<&'a str>,
    /// `--batch`.
    pub batch: usize,
    /// `--label`: the destination volume.
    pub label: &'a str,
    /// `--init`: initialize the destination first.
    pub init: bool,
    /// `--move-to`: where the tape goes once sealed and confirmed.
    pub move_to: Option<&'a str>,
    /// `--jobs`.
    pub jobs: Option<usize>,
    pub confirm: collection::batch::RunConfirm,
    /// `--policy-aware`.
    pub policy_aware: bool,
}

/// `--init`'s refusal, under `collection run`, which has none of `volume
/// init`'s own flags (finding U4, ADR-0012 item 347; round 2's U4):
///
/// - A contact refusal `--force` overrides ends "re-run with --force". That
///   tail becomes the way on that parses: `volume init LABEL --force` on its
///   own, then the run again without `--init`.
/// - A refusal that names one of [`INIT_ONLY_FLAGS`] with its value, alone in
///   backticks (a barcode another cartridge already wears: `--barcode
///   <sticker>`, or `--cartridge B` for a cartridge registered by hand),
///   names it as the `volume init LABEL` line that takes it, then the run
///   again without `--init`. A flag named bare (the unwitnessed-displacement
///   refusal's "re-run this init without `--cartridge`") is prose about the
///   flag, not a command, and is left as it is.
///
/// Every other error passes unchanged.
fn init_refusal_under_run(err: TapectlError, collection: &str, label: &str) -> TapectlError {
    let names_an_init_only_flag = |msg: &str| {
        msg.split('`')
            .skip(1)
            .step_by(2)
            .any(init_only_flag_with_value)
    };
    match err {
        TapectlError::Other(msg) if msg.ends_with(crate::volume::write::RERUN_WITH_FORCE) => {
            let head = &msg[..msg.len() - crate::volume::write::RERUN_WITH_FORCE.len()];
            TapectlError::Other(format!(
                "{head}initialize it on its own, `tapectl volume init {label} --force`, and then \
                 run `tapectl collection run {collection} --label {label}` with this run's other \
                 flags and without --init: `collection run` has no --force."
            ))
        }
        TapectlError::Other(msg) if names_an_init_only_flag(&msg) => {
            let named: Vec<String> = msg
                .split('`')
                .enumerate()
                .map(|(i, part)| {
                    if i % 2 == 1 && init_only_flag_with_value(part) {
                        format!("tapectl volume init {label} {part}")
                    } else {
                        part.to_string()
                    }
                })
                .collect();
            TapectlError::Other(format!(
                "{} Initialize it on its own that way, and then run `tapectl collection run \
                 {collection} --label {label}` with this run's other flags and without --init: \
                 `collection run` names no cartridge or barcode of its own.",
                named.join("`")
            ))
        }
        other => other,
    }
}

/// The flags `volume init` takes and `collection run` does not, which an
/// init refusal may name ([`init_refusal_under_run`]).
const INIT_ONLY_FLAGS: &[&str] = &["--barcode", "--cartridge", "--generation"];

/// A backticked span that is one of [`INIT_ONLY_FLAGS`] followed by a space
/// and its value (`--barcode <sticker>`, `--cartridge B`): a `volume init`
/// argument [`init_refusal_under_run`] names as the line that takes it. The
/// flag alone is not one: `--cartridge` with no value does not parse.
fn init_only_flag_with_value(span: &str) -> bool {
    INIT_ONLY_FLAGS.iter().any(|f| {
        span.strip_prefix(f)
            .and_then(|rest| rest.strip_prefix(' '))
            .is_some_and(|value| !value.trim().is_empty())
    })
}

/// `collection run`: the collection, then `--move-to`'s destination, checked
/// before anything is read or staged; with `--init` the batch planned against
/// the drive's generation to see that it exists, then the destination
/// initialized ([`collection::batch::RunDrive::init`]); then the batch planned
/// against the destination's recorded capacity, staged, written, moved and
/// released ([`run_batch`]).
///
/// `drive` makes the two calls that touch the tape
/// ([`collection::batch::DeviceRunDrive`] on `device` in production).
///
/// A run whose init succeeded and whose rest did not leaves the volume
/// initialized, and says so with the next command ([`run_left_initialized`]),
/// as `volume write --init` does; the exit code is the rest's.
fn cmd_run(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    req: &RunRequest<'_>,
    device: &str,
    drive: &dyn collection::batch::RunDrive,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    // `--jobs` stands in for `[staging] jobs` for this run (issue #368).
    let mut with_jobs;
    let config = match req.jobs {
        Some(jobs) => {
            if !(1..=crate::staging::jobs::MAX_JOBS).contains(&jobs) {
                return Err(TapectlError::Other(format!(
                    "--jobs {jobs}: stage between 1 and {} units at once",
                    crate::staging::jobs::MAX_JOBS
                )));
            }
            with_jobs = config.clone();
            with_jobs.staging.jobs = jobs;
            &with_jobs
        }
        None => config,
    };
    let lib = collection::collection_to_run(config, req.collection)?;
    // As `volume write --move-to` (issue #438): a mistyped location is
    // refused before anything is staged or the tape touched, not found once
    // the copy is done.
    if let Some(to) = req.move_to {
        crate::cli::volume::check_move_destination(conn, to)?;
    }
    if !req.init {
        return run_batch(conn, paths, config, lib, req, device, drive, None, globals);
    }

    // `--init` (ADR-0012 item 210). What the catalog and the collection can
    // refuse is refused before the cartridge is touched, as `volume write
    // --init` asks its own pre-flight first: a label a volume already has,
    // and a batch that does not exist. The batch is looked for in a plan
    // against the drive's generation; once the init has recorded the
    // cartridge's real capacity, the run plans again against that.
    refuse_existing_destination(conn, req.label)?;
    let (packed, tape) = collection::plan::plan_for_collection_with_budget(
        conn,
        config,
        lib,
        None,
        Some(device),
        req.policy_aware,
    )?;
    let Some(batch) = packed.batches.get(req.batch) else {
        return Err(no_such_batch(
            &lib.name,
            req.batch,
            packed.batches.len(),
            " Nothing was initialized.",
            staged_write_when_nothing_is_pending(conn, config, req, true, packed.batches.len())?,
        ));
    };
    if dry_run {
        if !json_output {
            println!(
                "collection \"{}\": budget {} from {} (an estimate: --init has not initialized \
                 \"{}\" yet, and the run packs against the capacity `volume init` records)",
                lib.name,
                crate::util::format_bytes_decimal(i64::try_from(tape.bytes).unwrap_or(i64::MAX)),
                tape.subject,
                req.label,
            );
            if tape.plan_bound_bytes.is_some() {
                println!("  packing: {}", tape.describe_packing());
            }
            print_refused_plain(&packed.refused);
        }
        print_dry_run(
            &DryRun {
                lib,
                batch_idx: req.batch,
                batch,
                at: &packed.placement(batch),
                budget_bytes: tape.bytes,
                budget_from: &tape.subject,
                packing_bytes: tape.packing_bytes(),
                req,
                refused: &packed.refused,
                warnings: &[],
            },
            json_output,
        );
        return Ok(refused_exit_code(!packed.refused.is_empty()));
    }
    let init = drive
        .init(req.label)
        .map_err(|e| init_refusal_under_run(e, &lib.name, req.label))?;
    // stderr, so `--json` keeps stdout to the one document, as `volume
    // write --init` says it.
    eprintln!(
        "volume \"{}\" initialized (id={}); staging and writing collection \"{}\" batch {} to \
         it now. If the run does not complete the volume stays initialized, and what to run \
         next is said when it stops.",
        req.label, init.volume_id, lib.name, req.batch
    );
    eprintln!("{}", init.medium.operator_line());
    let ran = run_batch(
        conn,
        paths,
        config,
        lib,
        req,
        device,
        drive,
        Some(&init),
        globals,
    );
    match ran {
        Err(e) => {
            // Whether the run again would find its batch: planned as that
            // run plans it. A plan that fails says nothing, and the run again
            // is named as before. It walks the whole collection, so it is
            // asked only where its answer is used (review 16 S4): a stop
            // with nothing open on the volume and sets waiting to be written.
            let batch_pending = || {
                collection::plan::plan_for_run_moving_to(
                    conn,
                    config,
                    lib,
                    device,
                    &[req.label.to_string()],
                    req.policy_aware,
                    req.move_to,
                )
                .map(|(packed, _)| packed.batches.get(req.batch).is_some())
                .unwrap_or(true)
            };
            let left = LeftInitialized {
                lib,
                req,
                init: &init,
                error: &e,
            };
            match run_left_initialized(conn, config, &left, batch_pending, json_output) {
                Some(doc) => Err(TapectlError::with_json(doc, e)),
                None => Err(e),
            }
        }
        ok => ok,
    }
}

/// `collection run --init LABEL` where a volume already has the label:
/// refused before anything is read or staged (ADR-0012 item 210). The init
/// would refuse it too, but only once the batch had been planned.
fn refuse_existing_destination(conn: &Connection, label: &str) -> Result<()> {
    use rusqlite::OptionalExtension;
    crate::naming::validate_volume_label(label)?;
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM volumes WHERE label = ?1",
            [label],
            |r| r.get(0),
        )
        .optional()?;
    let Some(status) = status else {
        return Ok(());
    };
    let instead = if status == "initialized" {
        "run this again without --init to write to it"
    } else {
        "name a new label for the blank cartridge in the drive"
    };
    Err(TapectlError::Other(format!(
        "volume \"{label}\" already exists ({status}), and --init initializes a new volume: \
         {instead}. Nothing was initialized or staged."
    )))
}

/// A batch index past the batches a plan found.
///
/// `write_staged` (review 16 WP-5) is the write of what is staged, given when
/// no batch is pending at all and stage sets are waiting: the state a run
/// leaves that staged its whole batch and whose write then stopped, where
/// "run it again" has nothing to stage.
fn no_such_batch(
    collection: &str,
    batch: usize,
    batches: usize,
    nothing: &str,
    write_staged: Option<String>,
) -> TapectlError {
    let staged = write_staged.map_or_else(String::new, |command| {
        format!(
            " Units are staged and waiting for their write, though (an earlier run staged \
             them): `{command}` writes them, with the cartridge loaded."
        )
    });
    TapectlError::Other(format!(
        "collection \"{collection}\": batch {batch} does not exist ({} currently pending — \
         run `collection plan` to see them).{nothing}{staged}",
        crate::render::plural(batches as i64, "batch", "batches")
    ))
}

/// The keys a destination's document in `collection run --json` takes from
/// `volume write --json`, under the same names and with the same meaning:
/// how the tape ended (`ending`, `ended_after`, `range_units`,
/// `deferred_units`, `keep_together`; review 16 WP-9, additive) and
/// `--move-to`'s. The catalog keeps the ending; one that cannot answer gives
/// the empty answer, never a failed run: the copy stands.
pub(crate) fn insert_write_keys(
    conn: &Connection,
    destination: &str,
    moved: &crate::staging::post_seal::MoveAfterWrite,
    doc: &mut serde_json::Value,
) {
    crate::cli::volume::insert_ending_json(
        doc,
        &crate::volume::recorded::recorded_ending(conn, destination).unwrap_or_default(),
    );
    crate::cli::volume::insert_move_json(doc, moved);
}

/// Whether a stage set is waiting for a write: staged with a slice on disk
/// and still owed a copy, whatever collection it came from. "Owed" is
/// `stage list --owing`'s test ([`crate::cli::stage::stage_set_rows`]): a
/// set stays `staged` after its copies are written until `stage clean`
/// releases it, and such a set waits for nothing (review 16 S5).
fn anything_owed_a_write(conn: &Connection, config: &Config) -> Result<bool> {
    let held = crate::cli::stage::stage_set_rows(conn, config, crate::cli::stage::Shown::Held)?;
    for row in held.iter().filter(|r| r.owing) {
        let on_disk: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM stage_slices
              WHERE stage_set_id = ?1 AND staging_path IS NOT NULL)",
            [row.id],
            |r| r.get(0),
        )?;
        if on_disk {
            return Ok(true);
        }
    }
    Ok(false)
}

/// [`write_of_what_is_staged`] when no batch is pending and a staged set is
/// owed a write, for [`no_such_batch`]; `None` otherwise.
fn staged_write_when_nothing_is_pending(
    conn: &Connection,
    config: &Config,
    req: &RunRequest<'_>,
    init: bool,
    batches: usize,
) -> Result<Option<String>> {
    Ok((batches == 0 && anything_owed_a_write(conn, config)?)
        .then(|| write_of_what_is_staged(req, init)))
}

/// `tapectl volume write LABEL` with `--init` when asked and the flags of
/// the run `req` that `volume write` shares: the write of what is staged
/// (review 16 WP-5).
fn write_of_what_is_staged(req: &RunRequest<'_>, init: bool) -> String {
    // Each operand as one shell word (review 16 S5): a location named
    // `mums house` pasted bare is two words, and the second a stray operand.
    let mut command = format!(
        "tapectl volume write {}",
        crate::unit::shell_word(req.label)
    );
    if init {
        command.push_str(" --init");
    }
    if req.confirm == collection::batch::RunConfirm::FullEvery {
        command.push_str(" --full-confirm");
    }
    if let Some(to) = req.move_to {
        command.push_str(&format!(" --move-to {}", crate::unit::shell_word(to)));
    }
    command
}

/// The next command after a run that initialized its volume and stopped
/// ([`run_left_initialized`]), by what the catalog holds of the volume
/// (`stopped`), whether the run's batch is still pending (`batch_pending`)
/// and whether anything is staged (`staged`).
fn left_initialized_next(
    collection: &str,
    req: &RunRequest<'_>,
    stopped: crate::volume::write::StoppedWrite,
    batch_pending: bool,
    staged: bool,
) -> String {
    let label = req.label;
    match stopped {
        // Review 16 WP-5: the batch is staged and nothing of it is pending,
        // so the run again would find no batch to stage.
        crate::volume::write::StoppedWrite::NothingOpen if staged && !batch_pending => format!(
            "Next: `{}` (without --init, which would be refused: the volume exists). It \
             writes what this run staged; the run again would find no batch, since a staged \
             unit is no longer pending.",
            write_of_what_is_staged(req, false)
        ),
        crate::volume::write::StoppedWrite::NothingOpen => format!(
            "Next: `tapectl collection run {} --label {}` (without --init, which would be \
             refused: the volume exists).",
            crate::unit::shell_word(collection),
            crate::unit::shell_word(label)
        ),
        _ => "The error says what to run next.".to_string(),
    }
}

/// The run [`run_left_initialized`] speaks of: its collection, its request,
/// the init that succeeded and the error that stopped the rest.
#[derive(Clone, Copy)]
struct LeftInitialized<'a> {
    lib: &'a crate::config::CollectionConfig,
    req: &'a RunRequest<'a>,
    init: &'a crate::volume::write::Initialized,
    error: &'a TapectlError,
}

/// What a run whose `--init` succeeded says when the rest of it stopped
/// (ADR-0012 items 210 and 220): the volume stays initialized, and (only
/// when the error does not, by what the catalog records of the volume now)
/// the next command, the same run without `--init`. With `--json`, the
/// document `volume write --init` prints for the same stop, naming the
/// collection.
fn run_left_initialized(
    conn: &Connection,
    config: &Config,
    left: &LeftInitialized<'_>,
    batch_pending: impl FnOnce() -> bool,
    json_output: bool,
) -> Option<serde_json::Value> {
    let LeftInitialized {
        lib,
        req,
        init,
        error,
    } = *left;
    let label = req.label;
    let fact = format!(
        "volume \"{label}\" was initialized by this run (id={}) and stays initialized, \
         whatever followed: the exit code describes the run, not the init.",
        init.volume_id
    );
    let stopped = crate::volume::write::stopped_write(conn, label)
        .unwrap_or(crate::volume::write::StoppedWrite::Other);
    // The plan of the run again is asked only where `left_initialized_next`
    // reads it (review 16 S4): elsewhere the error names the next command,
    // or nothing waits and the run again is named whatever it would find.
    let staged = anything_owed_a_write(conn, config).unwrap_or(false);
    let batch_pending =
        !(stopped == crate::volume::write::StoppedWrite::NothingOpen && staged) || batch_pending();
    let next = left_initialized_next(&lib.name, req, stopped, batch_pending, staged);
    eprintln!("{fact} {next}");
    json_output.then(|| {
        let mut doc = crate::cli::volume::left_initialized_json(label, init, error);
        if let Some(obj) = doc.as_object_mut() {
            obj.insert("collection".into(), lib.name.clone().into());
        }
        doc
    })
}

/// What `collection run --dry-run` reports: the plan the run would carry out
/// (issue #230).
struct DryRun<'a> {
    lib: &'a crate::config::CollectionConfig,
    batch_idx: usize,
    batch: &'a collection::selector::Batch,
    at: &'a collection::plan::BatchPlacement,
    budget_bytes: u64,
    /// What the budget is: the destination volume, or with `--init` the
    /// drive's generation (`one LTO-6 tape`).
    budget_from: &'a str,
    packing_bytes: u64,
    req: &'a RunRequest<'a>,
    refused: &'a [RefusedUnit],
    warnings: &'a [String],
}

/// Print a [`DryRun`]: one JSON document, or the batch's units, the
/// destination, and what the run would do around them.
fn print_dry_run(d: &DryRun<'_>, json_output: bool) {
    let name = d.lib.name.as_str();
    if json_output {
        crate::render::print_json(&serde_json::json!({
                "collection": name,
                "batch": d.batch_idx,
                "budget_bytes": d.budget_bytes,
                "budget_from": d.budget_from,
                "packing_bytes": d.packing_bytes,
                "past_ceiling": d.at.past_ceiling,
                "continues": d.at.continues,
                "units": d.batch.unit_names(),
                "labels": [d.req.label],
                // ADR-0012 item 210, additive.
                "init": d.req.init,
                "move_to": d.req.move_to,
                "dry_run": true,
                "snapshot_command": d.lib.snapshot_command,
                "release_command": d.lib.release_command,
                "refused": refused_json(d.refused),
                "warnings": d.warnings,
        }));
    } else {
        let nothing = if d.req.init {
            "nothing initialized or staged"
        } else {
            "nothing staged"
        };
        println!(
            "collection \"{name}\" batch {}: {} would be staged and written to 1 destination \
             (DRY RUN — {nothing}, no tape written)",
            d.batch_idx,
            crate::render::plural(d.batch.units.len() as i64, "unit", "units"),
        );
        for u in d.batch.unit_names() {
            println!("    {u}");
        }
        if d.req.init {
            println!(
                "  destination: {}, initialized first on the blank cartridge in the drive \
                 (--init)",
                d.req.label
            );
        } else {
            println!("  destination: {}", d.req.label);
        }
        if let Some(to) = d.req.move_to {
            println!(
                "  then moved to \"{}\" once sealed and confirmed",
                to.trim()
            );
        }
        if let Some(command) = &d.lib.snapshot_command {
            println!(
                "  snapshot_command (would run before any unit is read; not run now): {command}"
            );
        }
    }
    // Copy-distinctness warnings (issue #144). Only a dry run prints them
    // here: a real run's `volume write` names them as it writes.
    for warning in d.warnings {
        eprintln!("{warning}");
    }
}

/// The run once its destination exists: the batch planned against the
/// destination's recorded capacity (ADR-0010; issue #175), then, unless a
/// dry run, staged, written, moved and released
/// ([`collection::batch::execute_batch`]), ending with what the copy holds
/// and the next copy's command (ADR-0012 item 216). `initialized` is the
/// init `--init` ran, for the report.
#[allow(clippy::too_many_arguments)]
fn run_batch(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    lib: &crate::config::CollectionConfig,
    req: &RunRequest<'_>,
    device: &str,
    drive: &dyn collection::batch::RunDrive,
    initialized: Option<&crate::volume::write::Initialized>,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let collection_name = lib.name.as_str();
    let batch_idx = req.batch;
    let labels = [req.label.to_string()];
    // No `--generation` here: `collection run` writes to volumes that are
    // already `volume init`-ed (by the operator, or by this run's `--init`
    // just now), so each destination's real capacity is on
    // its own `volumes.capacity_bytes` row (ADR-0010) — `plan_for_run`
    // resolves that budget from every `--label` FIRST (`destination_budget`,
    // never `planning_capacity_bytes`) before planning a single batch, so an
    // unknown label or an empty `--label` list fails here, before
    // `execute_batch` stages anything (issue #175). The device IS given
    // though: `run` already resolved the drive it is writing to, and its
    // usable-capacity factor / ENOSPC buffer still come from that drive.
    //
    // `refused` (issue #285): units this same collection's scan excluded
    // because their own dotfile could not be parsed. They never appear in
    // `batches` — the batch that follows only ever contains healthy units —
    // so nothing below needs to special-case them; they are only reported,
    // and their presence is what makes this command's exit code non-zero.
    let (packed, budget) = collection::plan::plan_for_run_moving_to(
        conn,
        config,
        lib,
        device,
        &labels,
        req.policy_aware,
        req.move_to,
    )?;
    let (batches, refused) = (&packed.batches, &packed.refused);
    let exit_code = refused_exit_code(!refused.is_empty());

    if !json_output {
        println!(
            "collection \"{collection_name}\": budget {} from volume \"{}\" (capacity {}, \
             smallest of {} destination{})",
            crate::util::format_bytes_decimal(budget.bytes as i64),
            budget.binding_label,
            crate::util::format_bytes_decimal(budget.binding_capacity_bytes),
            budget.num_destinations,
            if budget.num_destinations == 1 {
                ""
            } else {
                "s"
            },
        );
        // ADR-0012 item 113: only when the drive declares
        // post_warning_bytes; the line above is unchanged.
        if budget.plan_bound_bytes.is_some() {
            println!("  packing: {}", budget.describe());
        }
        print_refused_plain(refused);
    }

    let Some(batch) = batches.get(batch_idx) else {
        return Err(no_such_batch(
            collection_name,
            batch_idx,
            batches.len(),
            "",
            staged_write_when_nothing_is_pending(conn, config, req, false, batches.len())?,
        ));
    };
    // ADR-0012 item 113: the units of this batch planned past the fill
    // ceiling, and (#478, items 83, 94, 95 and 123) the units that allow
    // spanning past it and the one that spans, named before anything is
    // staged (`volume write` names the exact ones again before the tape
    // moves). Empty without a plan bound.
    let at = packed.placement(batch);
    if !json_output {
        for line in placement_lines(&at) {
            println!("  batch {batch_idx}: {line}");
        }
    }

    // Issue #230. Everything above is planning: `plan_for_run` resolved the
    // destination budget and refused an unknown or non-write-target label,
    // and the batch index was bounds-checked — so a dry run has already
    // surfaced every reason this run would fail, and is not merely silent.
    // `execute_batch` below is where it stops being reversible: it stages
    // the whole batch (tar + age, hours and a tape's worth of staging disk)
    // and then writes and SEALS a volume, which ADR-0003 makes immutable.
    // The cartridge is consumed; there is no undo. So the return goes here,
    // printing the plan the run would have executed: the budget line above,
    // the units in the chosen batch, and the destinations they would be
    // written to.
    if dry_run {
        print_dry_run(
            &DryRun {
                lib,
                batch_idx,
                batch,
                at: &at,
                budget_bytes: budget.bytes,
                budget_from: &budget.binding_label,
                packing_bytes: budget.packing_bytes(),
                req,
                refused,
                warnings: &budget.warnings,
            },
            json_output,
        );
        return Ok(exit_code);
    }

    // ADR-0012 item 289: the units pending after this batch, for the rounds
    // that follow its staging, and the destination's whole room the plan of
    // the staged bytes is asked against.
    let following: Vec<collection::selector::PendingUnit> = batches
        .iter()
        .skip(batch_idx + 1)
        .flat_map(|b| b.units.iter().cloned())
        .collect();
    let report = collection::batch::execute_batch_rounds(
        conn,
        paths,
        config,
        lib,
        batch,
        req.label,
        drive,
        req.confirm,
        req.move_to,
        assume_yes,
        Some(collection::batch::Rounds {
            room: collection::selector::BatchRoom {
                fill: budget.fill_bytes,
                bound: budget.plan_bound_bytes,
            },
            following: &following,
        }),
    )?;

    // Issue #108: a file the release could not remove is named, whatever
    // else is printed — nothing will ever find it again.
    let stranded = stranded_paths(&report);
    let destination = req.label;
    if let Some(warning) = stranded_warning(destination, &stranded) {
        eprintln!("{warning}");
    }
    // A stage set released whole, or slice by slice to its last slice (#478).
    let sets_released =
        report.cleaned.as_ref().map_or(0, |c| c.sets_cleaned) + report.slices.sets_cleaned;
    // ADR-0012 item 216: the run ends as `volume write` does, with what the
    // copy holds and the next copy's command. Best-effort: the copy stands.
    let summary = crate::volume::recorded::copy_summary(conn, destination).ok();
    let next = crate::cli::volume::next_copy_after(conn, config, destination);
    if json_output {
        let mut doc = serde_json::json!({
                "collection": collection_name,
                "batch": batch_idx,
                "budget_bytes": budget.bytes,
                "budget_from": budget.binding_label,
                "packing_bytes": budget.packing_bytes(),
                "past_ceiling": at.past_ceiling,
                "continues": at.continues,
                "units_staged": report.units_staged,
                // ADR-0012 item 289: the units staged in rounds after the
                // batch, because the plan had not yet passed its bound.
                "rounds_staged": report.rounds_staged,
                "copies_written": report.copies_written,
                // ADR-0012 item 217: per unit. True when no unit of the batch
                // kept its staging (the release did not fail); the units
                // released beside a kept one are `units_released`.
                "staging_released": report.release_warning.is_none() && report.under_copied.is_empty(),
                "stage_sets_released": sets_released,
                "units_released": report.released_units,
                "under_copied": report.under_copied.iter().map(|p| serde_json::json!({
                    "unit": p.unit_name,
                    "copies": p.copies,
                    // OQ5: the copy floor, named for what it is.
                    "copy_floor": p.min_copies,
                    // Additive, as `volume write --json` has it: the
                    // per-location targets unmet (empty: a run releases at
                    // the copy floor).
                    "short_locations": p.short_at.iter().map(|l| serde_json::json!({
                        "location": l.location,
                        "copies": l.copies,
                        "target": l.target,
                    })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                // #478 (ADR-0012 item 129): slices released on their own from
                // sets that span cartridges, and those still short of copies.
                // Always present, as `stage clean --json` gives them.
                "slices_released": crate::cli::staging::slice_runs_json(&report.slices.slices_released),
                "slices_short": crate::cli::staging::slice_runs_json(&report.slices.slices_short),
                // Issue #108: the paths, not a count; nothing will find them
                // again.
                "stranded": stranded,
                "release_warning": report.release_warning,
                // ADR-0012 item 216, additive, as `volume write --json` has
                // them: what the copy holds, and the next copy's command
                // (null when every unit is covered or the catalog could not say).
                "summary": summary,
                "next_command": next.as_ref().and_then(crate::cli::volume::next_copy_command),
                "snapshot_path": report.snapshot_path,
                "snapshot_release_warning": report.snapshot_release_warning,
                "refused": refused_json(refused),
                // ADR-0012 item 210, additive, as `volume write --json` has
                // them: whether `--init` initialized the destination, and
                // what it decided of the medium (null without it).
                "initialized": initialized.is_some(),
                "medium": initialized.map(|i| i.medium.to_json()),
        });
        insert_write_keys(conn, destination, &report.moved, &mut doc);
        crate::render::print_json(&doc);
    } else {
        println!(
            "collection \"{collection_name}\" batch {batch_idx}: {} staged, {} written to \
             \"{destination}\"",
            crate::render::plural(report.units_staged as i64, "unit", "units"),
            crate::render::plural(report.copies_written as i64, "copy", "copies"),
        );
        if !report.rounds_staged.is_empty() {
            println!(
                "  the batch packed smaller staged than estimated, so the run staged {} more \
                 until the plan passed the tape's bound (ADR-0012 item 289): {}",
                crate::render::plural(report.rounds_staged.len() as i64, "unit", "units"),
                report.rounds_staged.join(", ")
            );
        }
        if let Some(summary) = &summary {
            println!("{}", summary.line());
        }
        // The release block `volume write` prints (ADR-0012 items 216 and
        // 217): the units released, the units kept and why, the slices of a
        // set that spans cartridges. Its stranded files were named above.
        let release = match report.release_warning {
            // Item 33: the copies are sealed and confirmed, so a failed
            // release is a warning and the run exits as before.
            Some(warning) => crate::staging::post_seal::StagingRelease::Failed(warning),
            None => crate::staging::post_seal::StagingRelease::of_outcome(
                crate::staging::release::ReleaseOutcome {
                    cleaned: report.cleaned,
                    released_units: report.released_units,
                    under_copied: report.under_copied,
                    slices: report.slices,
                },
                crate::staging::release::Hold::CopyFloor,
            ),
        };
        let (out, err) = crate::cli::volume::render_staging_release(destination, &release);
        for line in out {
            println!("{line}");
        }
        if let crate::staging::post_seal::StagingRelease::Failed(_) = release {
            for line in err {
                eprintln!("{line}");
            }
        }
        // `--move-to` (ADR-0012 item 210), in `volume write --move-to`'s
        // words and place: after the release, so a warning carrying the
        // command that finishes the move comes last but for the next one.
        crate::cli::volume::print_move_after_write(destination, &report.moved);
        // The next copy's command, where "swap in the next cartridge" was.
        if let Some(next) = &next {
            println!("{}", crate::cli::volume::next_copy_line(next));
        }
    }
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_walk_error_is_not_blamed_on_the_dotfile() {
        let line = |reason: &str| {
            super::refused_line(&super::RefusedUnit {
                unit_name: "u".into(),
                path: "/x/.tapectl-unit.toml".into(),
                reason: reason.into(),
            })
        };
        assert!(!line("unreadable: /x/d: Permission denied").contains("dotfile"));
        assert!(line("unknown key `x`").contains("its dotfile was refused: "));
    }

    use super::*;
    use crate::config::{CollectionConfig, TapectlPaths};
    use crate::db;
    use rusqlite::params;

    /// Three units under `root`: alpha/beta/gamma, each with a healthy
    /// `f.txt` and no snapshot yet. When `malformed_beta` is true, beta
    /// additionally gets the real issue #263 typo (`[excludes] pattern`,
    /// singular, not `patterns`) — otherwise beta has no dotfile at all
    /// (equally healthy; `dotfiles: true` on the returned `CollectionConfig`
    /// does not require one to already exist).
    fn seed_three_unit_collection(
        conn: &Connection,
        root: &std::path::Path,
        malformed_beta: bool,
    ) -> CollectionConfig {
        // Canonicalized up front: on this VM `/tmp` is itself a symlink (to
        // `/scratch/root-offload/tmp`), and `collection::canonical_root`
        // resolves `CollectionConfig::root` through `std::fs::canonicalize`
        // before string-comparing it against each unit's `current_path` —
        // an un-canonicalized `root` here would make every unit vanish from
        // the scan (not just the malformed one), which a purely negative
        // ("exit 0") assertion could not tell apart from correct behaviour.
        let root = root.canonicalize().unwrap();
        let root = root.as_path();

        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 'media'", [], |r| {
                r.get(0)
            })
            .unwrap();

        for name in ["alpha", "beta", "gamma"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                 VALUES (?1, ?2, ?3, ?4, 'active')",
                params![
                    format!("u-{name}"),
                    format!("testlib/{name}"),
                    tenant_id,
                    dir.to_string_lossy().to_string()
                ],
            )
            .unwrap();
        }

        if malformed_beta {
            std::fs::write(
                root.join("beta/.tapectl-unit.toml"),
                r#"
[unit]
uuid = "u-beta"
name = "testlib/beta"
created = "2026-01-01T00:00:00Z"
tenant = "media"

[excludes]
pattern = ["*.tmp"]
"#,
            )
            .unwrap();
        }

        CollectionConfig {
            name: "testlib".into(),
            root: root.to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        }
    }

    /// Issue #285 / ADR-0012's 2026-09-22 amendment: the top-level
    /// dispatcher `cli::collection::run` — what `main.rs` actually calls —
    /// must return a non-zero code when one unit's dotfile is malformed,
    /// WHILE the other two units in the same collection are still fully
    /// processed by the underlying scan. If this fails by returning 0, the
    /// exit-code wiring from `pending_units_for_collection`'s `refused`
    /// list up through `cli::collection::run` is broken — an unattended
    /// `collection run` would report success while silently never
    /// archiving one unit forever.
    #[test]
    fn a_malformed_dotfile_makes_the_command_exit_non_zero() {
        let conn = db::open_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = seed_three_unit_collection(&conn, root.path(), true);

        let mut config = Config::default();
        config.collections.push(lib.clone());

        let home = tempfile::tempdir().unwrap();
        let paths = TapectlPaths::new(home.path().to_path_buf());

        let code = run(
            &conn,
            &paths,
            &config,
            &CollectionCommands::Status,
            Globals::default(),
        )
        .unwrap();
        assert_ne!(
            code, 0,
            "a refused unit must make the command exit non-zero"
        );

        // Independently confirm the healthy units were still processed —
        // not just that the exit code happens to be non-zero for some
        // unrelated reason: alpha and gamma have no snapshot yet, so both
        // must still be counted `pending`, and beta must be the one named
        // refusal.
        let status = collection::status::status_for_collection(&conn, &config, &lib).unwrap();
        assert_eq!(
            status.never_archived, 2,
            "alpha and gamma must still be counted pending, never archived"
        );
        assert_eq!(status.refused.len(), 1);
        assert_eq!(status.refused[0].unit_name, "testlib/beta");
    }

    /// Issue #337: `collection sync` meets a directory the catalog does not
    /// know yet whose dotfile does not parse. Step 1 cannot register it, so
    /// it will never be archived -- the command must exit non-zero, not 0.
    /// Positive control: the same fresh collection without that directory
    /// syncs cleanly (alpha is registered) and exits 0, so the non-zero
    /// comes from the unregistrable unit. (Not `seed_three_unit_collection`:
    /// its units are catalog rows with no dotfiles, a state `dotfiles =
    /// true` never produces, and sync rightly reports each as an error.)
    #[test]
    fn sync_exits_non_zero_when_an_unregistered_units_dotfile_does_not_parse() {
        for with_bad_new_unit in [true, false] {
            let conn = db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
                [],
            )
            .unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let alpha = root.join("alpha");
            std::fs::create_dir_all(&alpha).unwrap();
            std::fs::write(alpha.join("f.txt"), b"hello").unwrap();
            if with_bad_new_unit {
                let delta = root.join("delta");
                std::fs::create_dir_all(&delta).unwrap();
                std::fs::write(delta.join("f.txt"), b"hello").unwrap();
                std::fs::write(
                    delta.join(".tapectl-unit.toml"),
                    "[unit]\nuuid = \"u-delta\"\nname = \"testlib/delta\"\n\
                     created = \"2026-01-01T00:00:00Z\"\ntenant = \"media\"\n\n\
                     [excludes]\npattern = [\"*.tmp\"]\n",
                )
                .unwrap();
            }
            let mut config = Config::default();
            config.collections.push(CollectionConfig {
                name: "testlib".into(),
                root: root.to_string_lossy().to_string(),
                tenant: "media".into(),
                unit_depth: 1,
                exclude: vec![],
                archive_set: None,
                dotfiles: true,
                snapshot_command: None,
                release_command: None,
            });
            let home = tempfile::tempdir().unwrap();
            let paths = TapectlPaths::new(home.path().to_path_buf());

            let code = run(
                &conn,
                &paths,
                &config,
                &CollectionCommands::Sync { dry_run: false },
                Globals::default(),
            )
            .unwrap();
            let names: Vec<String> = conn
                .prepare("SELECT name FROM units ORDER BY name")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                names,
                vec!["testlib/alpha".to_string()],
                "alpha is registered; the unparseable delta never is"
            );
            if with_bad_new_unit {
                assert_ne!(
                    code, 0,
                    "an unregistrable unit must make sync exit non-zero"
                );
            } else {
                assert_eq!(code, 0, "positive control: a clean sync exits 0");
            }
        }
    }

    /// Positive control for the test above (issue #285's own point: a
    /// command that always returns non-zero would also pass
    /// `a_malformed_dotfile_makes_the_command_exit_non_zero`). Same
    /// three-unit fixture, no malformed dotfile anywhere — must exit 0 with
    /// no refusals.
    #[test]
    fn a_collection_with_no_malformed_dotfile_exits_zero() {
        let conn = db::open_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = seed_three_unit_collection(&conn, root.path(), false);

        let mut config = Config::default();
        config.collections.push(lib);

        let home = tempfile::tempdir().unwrap();
        let paths = TapectlPaths::new(home.path().to_path_buf());

        let code = run(
            &conn,
            &paths,
            &config,
            &CollectionCommands::Status,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(code, 0, "no unit was refused, so the command must exit 0");
    }

    /// Issue #382: a loose file and a symlinked directory under the root
    /// belong to no unit and are never archived. `status` and `sync` both
    /// name them and exit non-zero, the way they do for a refused unit; the
    /// test above, the same fixture with nothing outside a unit, is the
    /// positive control that they exit 0 otherwise.
    #[test]
    fn content_outside_every_unit_makes_status_and_sync_exit_non_zero() {
        let conn = db::open_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let lib = seed_three_unit_collection(&conn, root.path(), false);
        let root_path = std::path::Path::new(&lib.root).to_path_buf();
        std::fs::write(root_path.join("loose.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root_path.join("delta")).unwrap();

        let status =
            collection::status::status_for_collection(&conn, &Config::default(), &lib).unwrap();
        let named: Vec<&str> = status.outside.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(named, vec!["delta", "loose.txt"]);

        let mut config = Config::default();
        config.collections.push(lib.clone());
        let report =
            collection::sync::sync_collection_with_config(&conn, &config, &lib, true).unwrap();
        assert_eq!(report.outside.len(), 2);

        let home = tempfile::tempdir().unwrap();
        let paths = TapectlPaths::new(home.path().to_path_buf());
        for command in [
            CollectionCommands::Status,
            CollectionCommands::Sync { dry_run: true },
        ] {
            let code = run(&conn, &paths, &config, &command, Globals::default()).unwrap();
            assert_ne!(code, 0, "{command:?} must exit non-zero");
        }
    }

    /// #542's criterion 3: `collection status` shows, for each unit, what
    /// the patterns left out of its newest snapshot: a count and bytes in
    /// the text, the same with the rows in `snapshot create --json`'s shape
    /// in `--json`, and nothing for a unit that left nothing out (beta,
    /// snapshotted; gamma, never). It is a report: the exit status is the
    /// one the collection had without it.
    #[test]
    fn status_shows_what_each_units_newest_snapshot_left_out() {
        let conn = db::open_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = seed_three_unit_collection(&conn, root.path(), false);
        let alpha = std::path::Path::new(&lib.root).join("alpha");
        std::fs::write(alpha.join("a.tmp"), b"12345").unwrap();
        std::fs::create_dir_all(alpha.join("cache/sub")).unwrap();
        std::fs::write(alpha.join("cache/x"), b"123").unwrap();
        std::fs::write(alpha.join("cache/sub/y"), b"1234567").unwrap();
        let mut config = Config::default();
        config.defaults.global_excludes = vec!["*.tmp".into(), "cache/".into()];
        config.collections.push(lib.clone());
        crate::staging::snapshot_create(&conn, "testlib/alpha", &config).unwrap();
        crate::staging::snapshot_create(&conn, "testlib/beta", &config).unwrap();

        let left = collection::status::left_out_for_collection(&conn, &lib).unwrap();
        assert_eq!(
            left_out_status_json(&left),
            vec![serde_json::json!({
                "unit": "testlib/alpha",
                "version": 1,
                "files": 3,
                "bytes": 15,
                "left_out": [
                    {"reason": "pattern", "pattern": "*.tmp", "path": "a.tmp",
                     "kind": "file", "files": 1, "bytes": 5},
                    {"reason": "pattern", "pattern": "cache/", "path": "cache",
                     "kind": "folder", "files": 2, "bytes": 10},
                ],
            })]
        );
        assert_eq!(
            left_out_status_lines(&left),
            vec![
                "  LEFT OUT (not archived): unit \"testlib/alpha\" v1: 3 files, 15 B \
                 (`collection status --json` names them)"
                    .to_string()
            ]
        );

        // beta's snapshot as a rebuild from an older tape leaves it: one
        // more line, and the JSON as it was.
        conn.execute(
            "UPDATE snapshots SET left_out_recorded = 0
              WHERE unit_id = (SELECT id FROM units WHERE name = 'testlib/beta')",
            [],
        )
        .unwrap();
        let left = collection::status::left_out_for_collection(&conn, &lib).unwrap();
        assert_eq!(left_out_status_json(&left).len(), 1);
        let lines = left_out_status_lines(&left);
        assert_eq!(
            lines[1..],
            ["  not recorded: what the newest snapshot of 1 unit left out".to_string()]
        );

        let home = tempfile::tempdir().unwrap();
        let paths = TapectlPaths::new(home.path().to_path_buf());
        let code = run(
            &conn,
            &paths,
            &config,
            &CollectionCommands::Status,
            Globals {
                json: true,
                ..Globals::default()
            },
        )
        .unwrap();
        assert_eq!(code, 0, "what was left out does not change the exit status");
    }

    /// Item 356 Q73: `collection add` refuses a deleted tenant, and the same
    /// tenant active is not refused for that reason.
    #[test]
    fn collection_add_refuses_a_deleted_tenant() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("h"));
        paths.ensure_dirs().unwrap();
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('gone', 0, 'deleted')",
            [],
        )
        .unwrap();
        let root = tmp.path().join("media");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.to_string_lossy().to_string();
        let new = NewCollection {
            name: "media",
            root: &root,
            tenant: "gone",
            unit_depth: 1,
            exclude: &[],
            archive_set: None,
            dotfiles: true,
        };
        let err = cmd_add(&conn, &paths, &Config::default(), &new, Globals::default())
            .expect_err("a deleted tenant is not a target")
            .to_string();
        assert!(err.contains("\"gone\" is deleted"), "{err}");
        conn.execute(
            "UPDATE tenants SET status = 'active' WHERE name = 'gone'",
            [],
        )
        .unwrap();
        if let Err(e) = cmd_add(&conn, &paths, &Config::default(), &new, Globals::default()) {
            assert!(!e.to_string().contains("is deleted"), "{e}");
        }
    }
}

#[cfg(test)]
mod checksum_mode_tests {
    //! Issue #347: `collection sync` registers a unit with the resolved
    //! policy's checksum mode (dotfile `[policy]` > archive set >
    //! `[defaults]`) -- a fresh folder, a path-keyed one, and an adopted
    //! dotfile alike -- and never rewrites an existing unit's stored mode.
    use super::*;
    use crate::config::{CollectionConfig, TapectlPaths};
    use crate::db;

    struct Fixture {
        conn: Connection,
        root: tempfile::TempDir,
        home: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        Fixture {
            conn,
            root: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn lib(root: &std::path::Path, dotfiles: bool) -> CollectionConfig {
        CollectionConfig {
            name: "lib".into(),
            root: root.canonicalize().unwrap().to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles,
            snapshot_command: None,
            release_command: None,
        }
    }

    fn sync(f: &Fixture, config: &Config) {
        let paths = TapectlPaths::new(f.home.path().to_path_buf());
        let code = run(
            &f.conn,
            &paths,
            config,
            &CollectionCommands::Sync { dry_run: false },
            Globals::default(),
        )
        .unwrap();
        assert_eq!(code, 0);
    }

    fn stored_mode(conn: &Connection, name: &str) -> String {
        crate::db::queries::get_unit_by_name(conn, name)
            .unwrap()
            .unwrap_or_else(|| panic!("unit {name} must exist"))
            .checksum_mode
    }

    fn sha256_defaults(lib: CollectionConfig) -> Config {
        let mut config = Config::default();
        config.defaults.checksum_mode = "sha256".into();
        config.collections.push(lib);
        config
    }

    #[test]
    fn a_fresh_folder_is_registered_with_the_defaults_checksum_mode() {
        let f = fixture();
        std::fs::create_dir_all(f.root.path().join("alpha")).unwrap();
        sync(&f, &sha256_defaults(lib(f.root.path(), true)));
        assert_eq!(stored_mode(&f.conn, "lib/alpha"), "sha256");
    }

    #[test]
    fn a_path_keyed_folder_is_registered_with_the_defaults_checksum_mode() {
        let f = fixture();
        std::fs::create_dir_all(f.root.path().join("alpha")).unwrap();
        sync(&f, &sha256_defaults(lib(f.root.path(), false)));
        assert_eq!(stored_mode(&f.conn, "lib/alpha"), "sha256");
    }

    #[test]
    fn a_fresh_folder_takes_the_collections_archive_set_checksum_mode() {
        let f = fixture();
        f.conn
            .execute(
                "INSERT INTO archive_sets (name, checksum_mode) VALUES ('cold', 'sha256_on_archive')",
                [],
            )
            .unwrap();
        std::fs::create_dir_all(f.root.path().join("alpha")).unwrap();
        let mut l = lib(f.root.path(), true);
        l.archive_set = Some("cold".into());
        sync(&f, &sha256_defaults(l));
        assert_eq!(stored_mode(&f.conn, "lib/alpha"), "sha256_on_archive");
    }

    #[test]
    fn an_adopted_dotfile_without_a_checksum_mode_takes_the_defaults() {
        let f = fixture();
        let dir = f.root.path().join("alpha");
        std::fs::create_dir_all(&dir).unwrap();
        crate::unit::dotfile::write_dotfile(
            &dir.join(".tapectl-unit.toml"),
            &crate::unit::dotfile::UnitDotfile {
                uuid: uuid::Uuid::new_v4().to_string(),
                name: "lib/alpha".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec![],
                tenant: "media".into(),
                archive_set: None,
                checksum_mode: None,
                compression: None,
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec![],
            },
        )
        .unwrap();
        sync(&f, &sha256_defaults(lib(f.root.path(), true)));
        assert_eq!(stored_mode(&f.conn, "lib/alpha"), "sha256");
    }

    /// A production home already has units: changing `[defaults]` later must
    /// not rewrite the mode an existing unit was registered with.
    #[test]
    fn an_existing_unit_keeps_its_stored_checksum_mode() {
        let f = fixture();
        std::fs::create_dir_all(f.root.path().join("alpha")).unwrap();
        let l = lib(f.root.path(), true);
        let mut before = Config::default();
        before.collections.push(l.clone());
        sync(&f, &before);
        assert_eq!(stored_mode(&f.conn, "lib/alpha"), "mtime_size");

        sync(&f, &sha256_defaults(l));
        assert_eq!(
            stored_mode(&f.conn, "lib/alpha"),
            "mtime_size",
            "a later [defaults] change must not be applied retroactively"
        );
    }

    fn largest(bytes: u64, percent: f64, above: bool) -> collection::plan::LargestUnit {
        collection::plan::LargestUnit {
            name: "testlib/beta".into(),
            size_bytes: bytes,
            tape_budget_bytes: 10 * 1024 * 1024,
            percent_of_tape_budget: percent,
            above_a_tenth_of_a_cartridge: above,
        }
    }

    /// Issue #456: the human line names the unit, its size and its share of
    /// the tape; past a tenth of a cartridge it also says the packing order
    /// is due a re-examination, and below it does not.
    #[test]
    fn the_largest_unit_line_names_the_unit_its_size_and_its_share() {
        let line = largest_unit_line(&largest(3 * 1024 * 1024, 30.0, true));
        assert!(
            line.starts_with(
                "largest unit: testlib/beta, 3.0 MiB (30.0% of the tape's 10.0 MiB budget)"
            ),
            "{line}"
        );
        assert!(line.contains("above a tenth of a cartridge"), "{line}");
        assert!(line.contains("item 69"), "{line}");

        let line = largest_unit_line(&largest(512 * 1024, 5.0, false));
        assert!(line.contains("(5.0% of the tape's"), "{line}");
        assert!(!line.contains("above a tenth"), "{line}");
    }

    /// ADR-0012 items 113, 288 and 289: `collection plan` and `collection run`
    /// name a batch's units past the fill ceiling, in the batch's order, and
    /// the unit that carries the plan past the bound, which continues on the
    /// next cartridge; and say nothing for a batch under the ceiling.
    #[test]
    fn a_batch_names_its_units_past_the_fill_ceiling_and_the_one_that_continues() {
        let bs = 512 * 1024u64;
        let unit = |name: &str, blocks: u64| collection::selector::PendingUnit {
            name: name.into(),
            size_bytes: blocks * bs,
        };
        let batch = collection::selector::Batch {
            units: vec![unit("lib/a", 3), unit("lib/b", 3), unit("lib/c", 2)],
            ..Default::default()
        };
        let lines = |fill: u64, bound: u64| {
            let room = collection::selector::BatchRoom {
                fill,
                bound: Some(bound),
            };
            placement_lines(&collection::plan::placement(&batch, room))
        };
        assert!(lines(8 * bs, 20 * bs).is_empty(), "all under");
        // Fill 4 blocks, bound 20: a (3) is under, b (6) and c (8) are past
        // the ceiling within the bound.
        let past = lines(4 * bs, 20 * bs);
        assert_eq!(past.len(), 1, "{past:?}");
        assert!(
            past[0].starts_with("past the fill ceiling (the tape's early warning may end it"),
            "{past:?}"
        );
        assert!(past[0].ends_with(": lib/b, lib/c"), "{past:?}");
        // A bound of 7 blocks: c would end at 8, so it is the batch's last,
        // continued on the next cartridge.
        let tail = lines(4 * bs, 7 * bs);
        assert_eq!(
            tail.last().unwrap(),
            "last on its batch's tape, continued on the next cartridge: lib/c"
        );
    }

    /// #478 (ADR-0012 item 129): `collection run` names each spanning set's
    /// slices released and kept in `stage clean`'s words, and nothing
    /// when there were none.
    #[test]
    fn the_run_names_the_per_slice_release_as_staging_clean_does() {
        let report = crate::staging::clean::CleanReport {
            slices_released: vec![(7, vec![1, 2, 3])],
            slices_short: vec![(7, vec![4, 5])],
            ..Default::default()
        };
        assert_eq!(
            crate::cli::staging::slice_release_notice(&report),
            "  stage set 7: slices 1-3 released, each now has its copies (the set spans \
             cartridges and is released slice by slice)\n  stage set 7 kept in part: slices \
             4-5 are short of copies and continue its span; `tapectl volume write <LABEL>` \
             onto another cartridge of the same generation writes them (--force would leave \
             the ranges already on tape unable to be continued)\n"
        );
        assert!(crate::cli::staging::slice_release_notice(&Default::default()).is_empty());
        assert_eq!(
            crate::cli::staging::slice_runs_json(&report.slices_released),
            serde_json::json!([{ "stage_set_id": 7, "slices": [1, 2, 3] }])
        );
    }

    /// Issue #108 and #478: the files a run's release could not remove are
    /// named on stderr, the whole-set release's and the per-slice release's
    /// alike, and nothing is said when every file went.
    #[test]
    fn the_run_names_every_stranded_file_of_both_releases() {
        let whole = crate::staging::clean::CleanReport {
            stranded: vec!["/staging/a.age".into()],
            ..Default::default()
        };
        let slices = crate::staging::clean::CleanReport {
            stranded: vec!["/staging/span_2.age".into()],
            ..Default::default()
        };
        let report = collection::batch::BatchExecutionReport {
            units_staged: 2,
            rounds_staged: Vec::new(),
            copies_written: 1,
            cleaned: Some(whole),
            released_units: Vec::new(),
            under_copied: Vec::new(),
            slices,
            release_warning: None,
            snapshot_path: None,
            snapshot_release_warning: None,
            moved: crate::staging::post_seal::MoveAfterWrite::NotAsked,
        };
        let stranded = stranded_paths(&report);
        assert_eq!(
            stranded,
            [
                std::path::Path::new("/staging/a.age"),
                std::path::Path::new("/staging/span_2.age")
            ]
        );
        let warning = stranded_warning("L6-0003", &stranded).unwrap();
        assert!(
            warning.starts_with(
                "warning: volume \"L6-0003\" is sealed and confirmed and counts as a copy, but 2 \
                 staged files could NOT be removed and no later `stage clean` can find them"
            ),
            "{warning}"
        );
        assert!(
            warning.ends_with("Remove by hand:\n  /staging/a.age\n  /staging/span_2.age"),
            "{warning}"
        );
        assert_eq!(stranded_warning("L6-0003", &[]), None);
    }

    /// `--json` carries the same facts, and `null` when nothing is pending.
    #[test]
    fn the_largest_unit_json_carries_the_share_and_is_null_when_nothing_is_pending() {
        let json = largest_unit_json(Some(&largest(3 * 1024 * 1024, 30.0, true)));
        assert_eq!(json["name"], "testlib/beta");
        assert_eq!(json["bytes"], 3 * 1024 * 1024);
        assert_eq!(json["tape_budget_bytes"], 10 * 1024 * 1024);
        assert_eq!(json["percent_of_tape_budget"], 30.0);
        assert_eq!(json["above_a_tenth_of_a_cartridge"], true);
        assert!(largest_unit_json(None).is_null());
    }
}

/// `collection run --init` and `--move-to` (ADR-0012 item 210), the whole
/// run on a medium in memory: everything real but the drive. The tenants and
/// the escrow recipient are made as `init` and `tenant add` make them, the
/// collection's units registered by `collection sync`, staged by the real tar
/// and age, the destination initialized by the real `volume init` and written
/// by the real `volume write` over a [`MemStore`] (`MemDrive`, the
/// [`collection::batch::RunDrive`] seam), and moved by `volume write
/// --move-to`'s own step.
///
/// [`MemStore`]: crate::store::MemStore
#[cfg(test)]
mod run_tests {
    use super::*;
    use crate::cli::cartridge::CartridgeCommands;
    use crate::cli::location::LocationCommands;
    use crate::collection::batch::{RunConfirm, RunDrive};
    use crate::config::{CollectionConfig, LtoBackendConfig};
    use crate::store::MemStore;
    use crate::volume::write::{self, Initialized, WriteScope};
    use std::cell::RefCell;

    /// The tape's block size: small, so a slice is a few blocks.
    const BS: usize = 4096;
    /// A drive no device is at: every fact check that reads the hardware
    /// finds nothing, and the injected store is the medium.
    const DEVICE: &str = "/nonexistent/tapectl-run-init-nst";
    const DEVICE_SG: &str = "/nonexistent/tapectl-run-init-sg";
    /// The blank cartridge in the drive, registered by its sticker: no chip
    /// serial can be read from a medium in memory, so the init is told it
    /// (`--cartridge`), as span_proofs' are.
    const CARTRIDGE: &str = "RUN-STK";

    struct Home {
        conn: Connection,
        paths: TapectlPaths,
        config: Config,
        _tmp: tempfile::TempDir,
    }

    /// A home with the operator, tenant `media`, the escrow recipient, one
    /// drive, the collection `keep` of two units (`alpha`, `bravo`) synced,
    /// the cartridge registered and the location `vault`. `min_copies` is
    /// `[defaults]`'.
    fn home(min_copies: i32) -> Home {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        let staging = tmp.path().join("staging");
        let root = tmp.path().join("keep");
        std::fs::create_dir_all(&staging).unwrap();
        for unit in ["alpha", "bravo"] {
            std::fs::create_dir_all(root.join(unit)).unwrap();
            std::fs::write(root.join(unit).join("f.txt"), format!("{unit} content")).unwrap();
        }
        let root = root.canonicalize().unwrap();

        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config.defaults.min_copies = min_copies;
        config.backends.lto.push(LtoBackendConfig {
            name: "lto6run".into(),
            device_tape: DEVICE.into(),
            device_sg: DEVICE_SG.into(),
            generation: "LTO-6".into(),
            capacity_override: None,
            fill_ceiling: crate::config::DEFAULT_FILL_CEILING,
            enospc_buffer: "0".into(),
            post_warning_bytes: None,
        });
        let lib = CollectionConfig {
            name: "keep".into(),
            root: root.to_string_lossy().into_owned(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };
        config.collections.push(lib.clone());

        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "media", None, false).unwrap();
        crate::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();
        collection::sync::sync_collection(&conn, &lib, false, &[]).unwrap();
        crate::cli::cartridge::run(
            &conn,
            &config,
            &CartridgeCommands::Register {
                barcode: CARTRIDGE.into(),
                generation: "LTO-6".into(),
                capacity: None,
                serial: None,
                notes: None,
            },
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .unwrap();
        crate::cli::location::run(
            &conn,
            &LocationCommands::Add {
                name: "vault".into(),
                description: None,
                kind: "shelf".into(),
            },
            Globals::default(),
        )
        .unwrap();
        Home {
            conn,
            paths,
            config,
            _tmp: tmp,
        }
    }

    /// The drive: the cartridge in it, and each call the run made of it.
    struct MemDrive<'h> {
        home: &'h Home,
        medium: RefCell<MemStore>,
        calls: RefCell<Vec<String>>,
        /// The write fails, as an interrupted or refused one would.
        write_fails: bool,
    }

    impl<'h> MemDrive<'h> {
        fn new(home: &'h Home) -> Self {
            MemDrive {
                home,
                medium: RefCell::new(MemStore::new(BS)),
                calls: RefCell::new(Vec::new()),
                write_fails: false,
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl RunDrive for MemDrive<'_> {
        fn init(&self, label: &str) -> Result<Initialized> {
            self.calls.borrow_mut().push(format!("init {label}"));
            let mut medium = self.medium.borrow_mut();
            write::volume_init(
                &self.home.conn,
                &self.home.config,
                write::InitRequest {
                    label,
                    flags: write::WriteFlags::default(),
                    generation: None,
                    cartridge: write::CartridgeNaming {
                        cartridge: Some(CARTRIDGE),
                        barcode: None,
                    },
                },
                write::WriteDrive::over(DEVICE, BS, &mut *medium),
            )
        }

        fn write(&self, label: &str, full_confirm: bool, scope: WriteScope) -> Result<()> {
            self.calls.borrow_mut().push(format!(
                "write {label} full_confirm={full_confirm} moved_to={:?}",
                scope.moved_to
            ));
            if self.write_fails {
                return Err(TapectlError::Other("the drive refused the write".into()));
            }
            let mut medium = self.medium.borrow_mut();
            write::volume_write(
                &self.home.conn,
                &self.home.paths,
                &self.home.config,
                write::WriteRequest::new(
                    label,
                    write::WriteFlags {
                        force: false,
                        allow_missing_escrow: false,
                        prewrite_hash: false,
                        full_confirm,
                        assume_yes: true,
                    },
                )
                .scoped(scope),
                write::WriteDrive::over(DEVICE, BS, &mut *medium),
            )
        }
    }

    fn request<'a>(label: &'a str, init: bool, move_to: Option<&'a str>) -> RunRequest<'a> {
        RunRequest {
            collection: None,
            batch: 0,
            label,
            init,
            move_to,
            jobs: None,
            confirm: RunConfirm::Quick,
            policy_aware: false,
        }
    }

    fn run(h: &Home, drive: &MemDrive<'_>, req: &RunRequest<'_>, dry_run: bool) -> Result<i32> {
        cmd_run(
            &h.conn,
            &h.paths,
            &h.config,
            req,
            DEVICE,
            drive,
            Globals {
                dry_run,
                yes: true,
                ..Globals::default()
            },
        )
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        one(conn, sql)
    }

    /// `collection run --label RUN1 --init --move-to vault`, the only
    /// collection: the destination is initialized first (no volume carried
    /// the label, so planning against its capacity proves the order), the
    /// batch staged and written with the move in the write's intent, which a
    /// `volume resume` keeps (ADR-0012 item 215), and the sealed tape and its
    /// cartridge moved to the vault. One copy of a two-copy floor: the
    /// staging stays for the next.
    #[test]
    fn a_run_with_init_and_move_to_initializes_writes_and_moves_the_tape() {
        let h = home(2);
        let drive = MemDrive::new(&h);
        let code = run(&h, &drive, &request("RUN1", true, Some("vault")), false).unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            drive.calls(),
            [
                "init RUN1".to_string(),
                "write RUN1 full_confirm=false moved_to=Some(\"vault\")".to_string()
            ]
        );
        let c = &h.conn;
        assert_eq!(
            one::<String>(c, "SELECT status FROM volumes WHERE label = 'RUN1'"),
            "sealed"
        );
        assert_eq!(
            one::<String>(
                c,
                "SELECT l.name FROM volumes v JOIN locations l ON l.id = v.location_id
                  WHERE v.label = 'RUN1'"
            ),
            "vault",
            "the volume moved"
        );
        assert_eq!(
            one::<String>(
                c,
                "SELECT l.name FROM cartridges k JOIN locations l ON l.id = k.location_id
                  WHERE k.barcode = 'RUN-STK'"
            ),
            "vault",
            "its cartridge moved with it"
        );
        assert_eq!(
            count(
                c,
                "SELECT COUNT(*) FROM writes w JOIN volumes v ON v.id = w.volume_id
                  WHERE v.label = 'RUN1' AND w.status = 'completed'"
            ),
            2,
            "both units written"
        );
        assert_eq!(
            count(c, "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'"),
            2,
            "one copy of two: both kept"
        );
        let session_dir: String = one(
            c,
            "SELECT DISTINCT w.session_dir FROM writes w JOIN volumes v ON v.id = w.volume_id
              WHERE v.label = 'RUN1'",
        );
        let intent = crate::volume::session::WriteIntent::read(std::path::Path::new(&session_dir))
            .unwrap()
            .expect("the write recorded its intent");
        assert_eq!(intent.move_to.as_deref(), Some("vault"), "{intent:?}");
        assert!(!intent.full_confirm, "{intent:?}");
    }

    /// Without `--init` on a label no volume carries, the run says so with
    /// both ways on, before anything is staged or the drive touched
    /// (ADR-0012 item 220); `--init` given, the same label runs.
    #[test]
    fn a_run_on_a_label_not_initialized_names_init_and_touches_nothing() {
        let h = home(2);
        let drive = MemDrive::new(&h);
        let err = run(&h, &drive, &request("RUN1", false, None), false)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("volume not found: RUN1"), "{err}");
        assert!(err.contains("tapectl volume init RUN1"), "{err}");
        assert!(err.contains("or pass --init"), "{err}");
        assert!(drive.calls().is_empty());
        assert_eq!(count(&h.conn, "SELECT COUNT(*) FROM stage_sets"), 0);

        // With one copy of a two-copy floor, the staging stays.
        let code = run(&h, &drive, &request("RUN1", true, None), false).unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            drive.calls(),
            [
                "init RUN1".to_string(),
                "write RUN1 full_confirm=false moved_to=None".to_string()
            ]
        );
        assert_eq!(
            count(
                &h.conn,
                "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'"
            ),
            2
        );
    }

    /// What `--init` refuses before the cartridge is touched (no drive call,
    /// nothing staged, no volume made): a label a volume already has, a
    /// batch that does not exist, a `--move-to` no location has; and its dry
    /// run initializes nothing.
    #[test]
    fn init_refuses_before_the_cartridge_is_touched_and_its_dry_run_initializes_nothing() {
        let h = home(2);
        let drive = MemDrive::new(&h);
        let untouched = |drive: &MemDrive<'_>| {
            assert!(drive.calls().is_empty(), "{:?}", drive.calls());
            assert_eq!(count(&h.conn, "SELECT COUNT(*) FROM stage_sets"), 0);
            assert_eq!(count(&h.conn, "SELECT COUNT(*) FROM snapshots"), 0);
        };

        let mut past = request("RUN1", true, None);
        past.batch = 5;
        let err = run(&h, &drive, &past, false).unwrap_err().to_string();
        assert!(err.contains("batch 5 does not exist"), "{err}");
        assert!(err.ends_with("Nothing was initialized."), "{err}");
        untouched(&drive);

        let err = run(&h, &drive, &request("RUN1", true, Some("nowhere")), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"nowhere\" not found"), "{err}");
        untouched(&drive);

        assert_eq!(
            run(&h, &drive, &request("RUN1", true, Some("vault")), true).unwrap(),
            0
        );
        untouched(&drive);
        assert_eq!(count(&h.conn, "SELECT COUNT(*) FROM volumes"), 0);

        h.conn
            .execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES ('RUN1', 'lto', 'lto6run', 'LTO-6', 2500000000000, 'initialized')",
                [],
            )
            .unwrap();
        let err = run(&h, &drive, &request("RUN1", true, None), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("volume \"RUN1\" already exists (initialized)"),
            "{err}"
        );
        assert!(err.contains("without --init"), "{err}");
        untouched(&drive);
    }

    /// W8 (ADR-0012 item 347, Q25): the run writes every staged set
    /// (`StagedScope::Every`), so its release judges every unit the tape
    /// took, as `volume write` does through `post_seal`: a unit staged by
    /// hand outside the collection rides onto the tape, meets its one-copy
    /// floor there, and its staging is released with the batch's.
    #[test]
    fn a_run_releases_every_unit_the_tape_took_not_only_its_batch() {
        let h = home(1);
        let extra = h._tmp.path().join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(extra.join("f.txt"), "extra content").unwrap();
        crate::unit::init_unit(
            &h.conn,
            &h.paths,
            extra.to_str().unwrap(),
            "media",
            Some("extra"),
            &[],
            None,
        )
        .unwrap();
        let snap = crate::staging::snapshot_create_detailed(&h.conn, "extra", &h.config).unwrap();
        crate::staging::stage_create(&h.conn, &h.paths, &h.config, snap.snapshot_id, true).unwrap();

        let drive = MemDrive::new(&h);
        let code = run(&h, &drive, &request("RUN1", true, None), false).unwrap();
        assert_eq!(code, 0);
        let on_tape = |unit: &str| -> i64 {
            one(
                &h.conn,
                &format!(
                    "SELECT COUNT(*) FROM writes w JOIN volumes v ON v.id = w.volume_id
                       JOIN stage_sets ss ON ss.id = w.stage_set_id
                       JOIN snapshots sn ON sn.id = ss.snapshot_id
                       JOIN units u ON u.id = sn.unit_id
                      WHERE v.label = 'RUN1' AND w.status = 'completed' AND u.name = '{unit}'"
                ),
            )
        };
        assert_eq!(
            on_tape("extra"),
            1,
            "the hand-staged set rode onto the tape"
        );
        assert_eq!(
            count(
                &h.conn,
                "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'"
            ),
            0,
            "every unit the tape took met its one-copy floor and was released, \
             the hand-staged one included"
        );
    }

    /// U4 (ADR-0012 item 347, Q14): `--init` on a cartridge whose File 0 is
    /// EMPTY is refused as `volume init` refuses it, but `collection run`
    /// has no `--force`, so the refusal names the way on that parses:
    /// `volume init LABEL --force`, then the run without `--init`.
    #[test]
    fn an_init_refused_for_want_of_force_names_volume_init_force() {
        use clap::Parser;
        let h = home(2);
        let drive = MemDrive::new(&h);
        {
            let mut medium = drive.medium.borrow_mut();
            medium.files = vec![Vec::new()];
            medium.syncs = vec![false];
        }
        let err = run(&h, &drive, &request("RUN1", true, None), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("File 0 is EMPTY"), "{err}");
        assert!(!err.contains("re-run with --force"), "{err}");
        for line in [
            "tapectl volume init RUN1 --force",
            "tapectl collection run keep --label RUN1",
        ] {
            assert!(err.contains(&format!("`{line}`")), "{line}: {err}");
            crate::cli::Cli::try_parse_from(line.split(' '))
                .unwrap_or_else(|e| panic!("{line:?} does not parse: {e}"));
        }
        assert_eq!(
            count(&h.conn, "SELECT COUNT(*) FROM stage_sets"),
            0,
            "nothing staged"
        );
    }

    /// Finding U4 (round 2; ADR-0012 item 347 Q14): `--init` under
    /// `collection run` names no barcode and no cartridge, so a chip the
    /// catalog does not know takes the label as its first barcode, and when
    /// a cartridge already wears that barcode `volume init`'s refusal says
    /// `--barcode <sticker>`, or `--cartridge LABEL`, flags `collection run`
    /// does not have. Under the run each becomes the `volume init` line that
    /// takes it, then the run again without `--init`. The refusal is the real
    /// one (`binding::plan_first_barcode`), for a registered row with a chip
    /// serial of its own and for one hand-registered with none.
    #[test]
    fn an_init_refused_for_a_taken_barcode_names_volume_init_with_the_flag() {
        for serial in [Some("THEIRS0001"), None] {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity)
                 VALUES ('RUN1', 'LTO-6', ?1, 2500000000000)",
                rusqlite::params![serial],
            )
            .unwrap();
            let refusal = crate::volume::binding::plan_first_barcode(
                &conn,
                "RUN1",
                None,
                None,
                Some("MINE0001"),
                None,
            )
            .expect_err("the barcode the label gives is taken");
            assert!(
                refusal.to_string().contains("`--barcode <sticker>`"),
                "positive control, {serial:?}: {refusal}"
            );
            let err = init_refusal_under_run(refusal, "keep", "RUN1").to_string();
            let spans: Vec<&str> = err.split('`').skip(1).step_by(2).collect();
            assert!(
                spans.iter().all(|span| !span.starts_with("--")),
                "{serial:?}: no flag is named alone, as if `collection run` took it: {err}"
            );
            let mut expected = vec![
                "tapectl volume init RUN1 --barcode placeholder",
                "tapectl collection run keep --label RUN1",
            ];
            if serial.is_none() {
                expected.push("tapectl volume init RUN1 --cartridge RUN1");
            }
            crate::cli::remedy_commands::assert_names_parsing_commands(&err, &[], &expected);
        }

        // Negative case: only a flag that carries a value is a `volume init`
        // line. The unwitnessed-displacement refusal names `--cartridge`
        // alone ("re-run this init without `--cartridge`"), and `collection
        // run --init` reaches it (the drive reads a serial, the row has none,
        // and a live volume is mounted on it): that span is not a command and
        // the refusal passes unchanged.
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
             VALUES ('RUN1', 'LTO-6', 2500000000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('L6-SEALED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
            [],
        )
        .unwrap();
        let sealed = conn.last_insert_rowid();
        let bound = crate::volume::binding::lookup_cartridge(&conn, None, Some("RUN1")).unwrap();
        crate::volume::binding::bind_cartridge(
            &conn,
            sealed,
            bound.row.as_ref(),
            None,
            crate::media::Generation::Lto6,
            &crate::tape::mam::MamInfo::default(),
        )
        .unwrap();
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
            rusqlite::params![sealed],
        )
        .unwrap();
        let found = crate::volume::binding::lookup_cartridge(&conn, Some("MINE0001"), Some("RUN1"))
            .unwrap();
        let refusal = crate::volume::binding::refuse_unwitnessed_displacement(
            &conn,
            Some("MINE0001"),
            found.row.as_ref(),
        )
        .expect_err("a serial the row cannot match witnesses nothing");
        let text = refusal.to_string();
        assert!(
            text.contains("re-run this init without `--cartridge`"),
            "positive control: the refusal names the bare flag: {text}"
        );
        let err = init_refusal_under_run(refusal, "keep", "RUN1").to_string();
        assert_eq!(
            err, text,
            "a bare flag in backticks is no `volume init` line: the refusal passes unchanged"
        );
    }

    /// A run whose write stops after its init leaves the volume initialized
    /// (the run's error is the write's), and nothing is moved.
    #[test]
    fn a_run_that_stops_after_its_init_leaves_the_volume_initialized() {
        let h = home(2);
        let mut drive = MemDrive::new(&h);
        drive.write_fails = true;
        let err = run(&h, &drive, &request("RUN1", true, Some("vault")), false)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "the drive refused the write");
        assert_eq!(drive.calls().len(), 2);
        assert_eq!(
            one::<String>(&h.conn, "SELECT status FROM volumes WHERE label = 'RUN1'"),
            "initialized"
        );
        assert_eq!(
            count(
                &h.conn,
                "SELECT COUNT(*) FROM volumes WHERE label = 'RUN1' AND location_id IS NOT NULL
                   AND location_id = (SELECT id FROM locations WHERE name = 'vault')"
            ),
            0,
            "not moved"
        );
        assert_eq!(
            write::stopped_write(&h.conn, "RUN1").unwrap(),
            write::StoppedWrite::NothingOpen,
            "no write session is open: the volume is still a write target"
        );
        // Review 16 WP-5: the run staged its whole batch before the write
        // stopped, so nothing is pending and the run again has no batch to
        // stage. What it says names the write of what is staged, with the
        // run's flags, and that command parses.
        let again = run(&h, &drive, &request("RUN1", false, Some("vault")), false)
            .unwrap_err()
            .to_string();
        assert!(again.contains("batch 0 does not exist"), "{again}");
        crate::cli::remedy_commands::assert_names_parsing_commands(
            &again,
            &[],
            &["tapectl volume write RUN1 --move-to vault"],
        );
        // With --init on a label no volume has, the same, and --init with it.
        let fresh = run(&h, &drive, &request("RUN2", true, None), false)
            .unwrap_err()
            .to_string();
        assert!(fresh.contains("Nothing was initialized"), "{fresh}");
        crate::cli::remedy_commands::assert_names_parsing_commands(
            &fresh,
            &[],
            &["tapectl volume write RUN2 --init"],
        );
        assert_eq!(drive.calls().len(), 2, "neither re-run touched the drive");
    }

    /// Review 16 WP-5: what a run that initialized its volume and then
    /// stopped names next. While the batch is still pending, the run again
    /// without --init; once the batch is staged and nothing is pending, that
    /// run would find no batch, so the write of what is staged.
    #[test]
    fn a_stopped_run_names_the_write_once_its_batch_is_staged() {
        use write::StoppedWrite;
        let mut req = request("RUN1", true, Some("vault"));
        req.confirm = RunConfirm::FullEvery;
        let staged = left_initialized_next("keep", &req, StoppedWrite::NothingOpen, false, true);
        crate::cli::remedy_commands::assert_names_parsing_commands(
            &staged,
            &[],
            &["tapectl volume write RUN1 --full-confirm --move-to vault"],
        );
        assert!(!staged.contains("tapectl collection run"), "{staged}");
        for (pending, any_staged) in [(true, true), (true, false), (false, false)] {
            let next =
                left_initialized_next("keep", &req, StoppedWrite::NothingOpen, pending, any_staged);
            crate::cli::remedy_commands::assert_names_parsing_commands(
                &next,
                &[],
                &["tapectl collection run keep --label RUN1"],
            );
        }
        let open = left_initialized_next(
            "keep",
            &req,
            StoppedWrite::Open { sealed: false },
            false,
            true,
        );
        assert_eq!(open, "The error says what to run next.");
    }

    /// Review 16 S4: the plan of the run again walks the whole collection,
    /// so a stopped run asks for it only where its answer is read: nothing
    /// open on the volume, and sets waiting for a write. With nothing staged
    /// it is never asked.
    #[test]
    fn a_stopped_run_plans_again_only_when_the_answer_is_used() {
        let error = TapectlError::Other("the run stopped".into());
        let lib = |h: &Home| h.config.collections[0].clone();

        // Initialized, nothing staged: the run again is named unasked.
        let h = home(2);
        let drive = MemDrive::new(&h);
        let init = drive.init("RUN1").unwrap();
        let req = request("RUN1", true, None);
        let collection = lib(&h);
        let left = LeftInitialized {
            lib: &collection,
            req: &req,
            init: &init,
            error: &error,
        };
        let doc = run_left_initialized(
            &h.conn,
            &h.config,
            &left,
            || panic!("nothing is staged: the plan is not read"),
            true,
        );
        assert!(doc.is_some());

        // Its batch staged and the write stopped: asked, once.
        let h = home(2);
        let mut drive = MemDrive::new(&h);
        drive.write_fails = true;
        run(&h, &drive, &request("RUN1", true, None), false).unwrap_err();
        let init = Initialized {
            volume_id: one(&h.conn, "SELECT id FROM volumes WHERE label = 'RUN1'"),
            ..init
        };
        let collection = lib(&h);
        let left = LeftInitialized {
            lib: &collection,
            req: &req,
            init: &init,
            error: &error,
        };
        let asked = std::cell::Cell::new(0);
        run_left_initialized(
            &h.conn,
            &h.config,
            &left,
            || {
                asked.set(asked.get() + 1);
                false
            },
            false,
        );
        assert_eq!(asked.get(), 1);
    }

    /// The words a POSIX shell makes of a printed command line.
    fn shell_words(command: &str) -> Vec<String> {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\n' {command}"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Review 16 S5: a label or a location that is not one bare shell word is
    /// quoted in the commands a stopped run names, so the line pasted into a
    /// shell is the command meant: `--move-to mums house` would be a stray
    /// operand, and clap would refuse it.
    #[test]
    fn a_stopped_runs_commands_quote_a_location_of_two_words() {
        use clap::Parser;
        use write::StoppedWrite;
        let mut req = request("RUN1", true, Some("mums house"));
        req.confirm = RunConfirm::FullEvery;
        let command = write_of_what_is_staged(&req, true);
        assert_eq!(
            command,
            "tapectl volume write RUN1 --init --full-confirm --move-to 'mums house'"
        );
        let words = shell_words(&command);
        assert_eq!(words.last().map(String::as_str), Some("mums house"));
        let cli = crate::cli::Cli::try_parse_from(&words).expect("the pasted line parses");
        match cli.command {
            crate::cli::Commands::Volume {
                command: crate::cli::volume::VolumeCommands::Write { label, move_to, .. },
            } => {
                assert_eq!(label.as_deref(), Some("RUN1"));
                assert_eq!(move_to.as_deref(), Some("mums house"));
            }
            _ => panic!("not a volume write: {command}"),
        }
        // Positive control: bare, the same line is refused.
        let bare: Vec<&str> = "tapectl volume write RUN1 --init --move-to mums house"
            .split_whitespace()
            .collect();
        assert!(crate::cli::Cli::try_parse_from(&bare).is_err());

        let next = left_initialized_next("my keep", &req, StoppedWrite::NothingOpen, true, true);
        assert!(
            next.contains("`tapectl collection run 'my keep' --label RUN1`"),
            "{next}"
        );
    }

    /// Review 16 WP-5, followed to its end (S5): a run stages its batch and
    /// its write stops; the run again names the write of what is staged, and
    /// that command, parsed by the CLI and run with what it parsed to, seals
    /// the volume with both units. After it the sets are still `staged`
    /// (nothing released them) and owed no copy, so nothing "waits for its
    /// write": a further run names no write. Below the copy floor the same
    /// sets do wait, and the write of the next copy is named.
    #[test]
    fn the_write_a_stopped_run_names_is_run_and_then_nothing_waits() {
        use clap::Parser;
        for min_copies in [1, 2] {
            let h = home(min_copies);
            let mut drive = MemDrive::new(&h);
            drive.write_fails = true;
            run(&h, &drive, &request("RUN1", true, Some("vault")), false).unwrap_err();
            assert!(anything_owed_a_write(&h.conn, &h.config).unwrap());
            let again = run(&h, &drive, &request("RUN1", false, Some("vault")), false)
                .unwrap_err()
                .to_string();
            assert!(again.contains("waiting for their write"), "{again}");
            let named = crate::cli::remedy_commands::named_commands(&again, &[]);
            let command = named
                .iter()
                .find(|c| c.starts_with("tapectl volume write"))
                .expect(&again);

            // The command as printed, through the CLI's parser, to the
            // library's `volume write`.
            let cli = crate::cli::Cli::try_parse_from(shell_words(command)).unwrap();
            let crate::cli::Commands::Volume {
                command:
                    crate::cli::volume::VolumeCommands::Write {
                        label,
                        full_confirm,
                        move_to,
                        init,
                        ..
                    },
            } = cli.command
            else {
                panic!("not a volume write: {command}")
            };
            assert!(!init, "the volume exists: {command}");
            assert_eq!(move_to.as_deref(), Some("vault"));
            drive.write_fails = false;
            drive
                .write(
                    label.as_deref().unwrap(),
                    full_confirm,
                    WriteScope {
                        moved_to: move_to,
                        ..write::StagedScope::Every.into()
                    },
                )
                .expect("the write the run named goes through");
            assert_eq!(
                one::<String>(&h.conn, "SELECT status FROM volumes WHERE label = 'RUN1'"),
                "sealed"
            );
            assert_eq!(
                count(
                    &h.conn,
                    "SELECT COUNT(*) FROM writes w JOIN volumes v ON v.id = w.volume_id
                      WHERE v.label = 'RUN1' AND w.status = 'completed'"
                ),
                2,
                "both units are on the tape"
            );
            assert_eq!(
                count(
                    &h.conn,
                    "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'"
                ),
                2,
                "nothing released them"
            );

            let after = run(&h, &drive, &request("RUN2", true, None), false)
                .unwrap_err()
                .to_string();
            assert!(after.contains("batch 0 does not exist"), "{after}");
            let owed = anything_owed_a_write(&h.conn, &h.config).unwrap();
            assert_eq!(owed, min_copies == 2, "one copy of {min_copies}");
            assert_eq!(
                after.contains("waiting for their write"),
                owed,
                "min_copies={min_copies}: {after}"
            );
            assert_eq!(
                after.contains("`tapectl volume write RUN2 --init`"),
                owed,
                "min_copies={min_copies}: {after}"
            );
        }
    }
}
