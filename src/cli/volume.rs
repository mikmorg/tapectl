use clap::Subcommand;
use rusqlite::Connection;
use serde::Serialize;
use tabled::Tabled;

use crate::cli::{read_device, write_device, Globals};
use crate::config::{Config, TapectlPaths};
use crate::error::{Result, TapectlError};
use crate::staging::post_seal::{self, AfterSeal, MoveAfterWrite, StagingKeep, StagingRelease};
use crate::store::Tier;
use crate::tape::contact::Operation;
use crate::tape::contact_runner::ReadCheck;
use crate::volume::write::{self, Initialized};
use crate::volume::{recorded, recovery, verify};

pub(crate) mod import;
pub(crate) mod retire;
pub use import::volume_import;
pub use retire::{volume_retire, volume_unretire};

pub(crate) const DEFAULT_BLOCK_SIZE: usize = 512 * 1024; // 512 KB

/// `volume write --help`'s examples (ADR-0012 items 211 and 218): the one
/// copy loop first.
const WRITE_EXAMPLES: &str = "\
Examples:
  Make a copy on the loaded blank cartridge, read it all back, move it offsite:
    tapectl volume write L6-0003 --init --full-confirm --move-to offsite
  Write to a volume already initialised with volume init:
    tapectl volume write L6-0003 --full-confirm
  Write only what one location still needs, then move the tape there:
    tapectl volume write L6-0004 --init --full-confirm --for-location vault";

/// `volume verify --help`'s examples (ADR-0012 items 211 and 218).
const VERIFY_EXAMPLES: &str = "\
Examples:
  Read every file of a volume back (the periodic full verify):
    tapectl volume verify L6-0001
  Verify whatever tape is loaded, named by its File 0:
    tapectl volume verify
  Check only the seal and the front index:
    tapectl volume verify L6-0001 --quick";

#[derive(Subcommand, Debug)]
pub enum VolumeCommands {
    /// Initialize a new volume (write File 0 to tape)
    ///
    /// After the volume line, prints one line naming the medium the
    /// cartridge was taken for: its generation, the capacity stored on the
    /// volume (decimal) and what decided each, e.g. `medium: LTO-5, 1.50 TB
    /// (the cartridge chip's medium density code 0x58)`. An LTO-5 cartridge
    /// in an LTO-6 drive is seen to be LTO-5 here. `--json` carries the
    /// same facts as a `medium` object.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Init {
        /// Volume label (e.g., L6-0001)
        label: String,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// Overwrite a tape whose File 0 names a DIFFERENT volume or is EMPTY; never a SEALED one.
        ///
        /// Overwrite a cartridge whose File 0 already identifies a
        /// DIFFERENT volume (e.g. a mislabeled or stale tape), or is EMPTY
        /// (a filemark at the beginning of the tape). Refused by
        /// default — loading the wrong cartridge would
        /// otherwise silently overwrite it. An EMPTY or unreadable File 0
        /// needs no `--force` when the tape is PROVEN blank (ADR-0012
        /// 2026-10-15 item 57): the chip's lifetime totals read 0 MiB
        /// written, or this catalog's own `cartridge erase` verified it
        /// blank and nothing has been written since; init prints which
        /// proof it used. Never overrides a cartridge
        /// that is already SEALED (ADR-0003): this catalog's own sealed
        /// volume is a copy to eject, not a blank; a sealed tape this
        /// catalog does not hold, or holds retired, is erased first with
        /// `tapectl cartridge erase` (ADR-0012 item 216). Never degauss
        /// an LTO cartridge: that destroys its servo tracks. It also
        /// never overrides the drive/media compatibility refusal, which is
        /// a physical fact rather than a risk judgement (ADR-0010).
        #[arg(long)]
        force: bool,
        /// Declare the loaded medium's generation (e.g. LTO-6, LTO-7-M8).
        ///
        /// Normally unnecessary and normally ignored: ADR-0010 DETECTS the
        /// generation from the drive (MAM medium density code, else MAM
        /// format density code, else the st driver's density register), and
        /// a detected code is a fact about the tape that this flag cannot
        /// override — a `--generation` contradicting one is an error, not a
        /// hint. It is consulted only when no source reports a recognised code.
        #[arg(long)]
        generation: Option<String>,
        /// Bind this volume to an already-registered cartridge (barcode or chip serial).
        ///
        /// Bind this volume to an already-registered cartridge: its
        /// barcode, or the serial its chip reports.
        ///
        /// Normally unnecessary: `volume init` matches the loaded medium's
        /// chip serial to a registered cartridge, and registers the
        /// cartridge itself when nothing matches. Use this for a cartridge
        /// registered by hand before it was ever loaded, or on a drive that
        /// reports no chip serial, where it names the cartridge. A serial
        /// match wins over this flag, since the serial was read off the
        /// medium.
        #[arg(long, value_name = "CARTRIDGE")]
        cartridge: Option<String>,
        /// The barcode on the cartridge's sticker (default: the volume's label).
        ///
        /// The barcode on the cartridge's sticker, for a cartridge this init
        /// registers or one still wearing its chip serial as a placeholder
        /// barcode. Without it such a cartridge takes the volume's label as
        /// its barcode (ADR-0012 item 219), the usual practice: the same
        /// text on the sticker and on the tape. A cartridge that already has
        /// a barcode keeps it, and a different `--barcode` is refused
        /// (change a sticker with `tapectl cartridge relabel`). The chip
        /// serial stays the cartridge's identity either way.
        #[arg(long)]
        barcode: Option<String>,
    },

    /// Write staged data to volume
    ///
    /// Refuses any volume not left `initialized` by `volume init` — a
    /// sealed, retired, erased or quarantined volume is not a write target
    /// (ADR-0012); no flag overrides it.
    ///
    /// Once the volume is sealed and confirmed (after a quick confirm too,
    /// ADR-0012 2026-10-07 item 2), and moved if `--move-to` asked, each unit
    /// written is released from staging once it has reached its copy floor
    /// (the larger of its policy's `min_copies` and the sum of its
    /// `copies_at` targets, times the tape-only multiplier for a tape-only
    /// unit); a unit still short keeps its staging, and the output names it
    /// and how far short it is (ADR-0012 item 217, per unit). A release that
    /// fails is a warning and the exit status stays 0.
    /// `--keep-staging` never releases; `stage clean` does it later. The
    /// write ends with what the volume holds and the next copy's command, or
    /// that there is nothing to do.
    ///
    /// A further copy in one command (ADR-0012 2026-10-15 item 59):
    /// `tapectl volume write L6-0003 --init --full-confirm --move-to
    /// offsite` initialises the loaded cartridge, writes the volume, reads
    /// every file back, and moves the sealed volume (and its cartridge) to
    /// `offsite`. Each step keeps its own checks and the command stops at
    /// the first one that fails: an init that refuses writes nothing, and
    /// nothing moves unless the write sealed and confirmed.
    ///
    /// Every unit may have its slices on more than one tape (ADR-0012 items
    /// 288 and 289). The write lays out first the slices still owed of a span
    /// in progress, then the queue in order, to the drive's early warning,
    /// which ends the tape inside the last unit it takes (with the drive's
    /// `post_warning_bytes`; without it the plan ends at the last slice that
    /// fits the fill ceiling). The write names each unit the tape holds as a
    /// range of slices, the units it leaves for the next tape (still
    /// staged), and, once a range completes a copy across tapes, the tapes
    /// to keep together (item 134). A span continues only onto a cartridge
    /// of the generation it began on (item 86).
    ///
    /// Exit status (every command that writes a tape shares it):
    /// 0 = sealed and confirmed. 2 = an error with the medium untouched: nothing was
    /// written (or a usage error). 3 = the confirm was inconclusive: the
    /// tape is sealed, `volume resume` re-enters the confirm. 4 =
    /// interrupted part-way: `volume resume` continues. 5 = aborted (the
    /// hard end of the tape, a slice that changed): write the label again. 6 = the medium
    /// was proven bad and the volume quarantined. 75 = the catalog was busy.
    #[command(after_long_help = WRITE_EXAMPLES)]
    Write {
        /// Volume label.
        ///
        /// A write names its volume: the label ties the data to the volume
        /// `volume init` consented to (ADR-0003). Give it, or give `--loaded`
        /// instead
        #[arg(required_unless_present = "loaded")]
        label: Option<String>,
        /// Write the loaded tape, named by its File 0 (an initialized volume of this catalog).
        ///
        /// Write the loaded tape without naming it: File 0 is read (a
        /// `volume identify` contact) and the tape is written only when it
        /// is one of this catalog's volumes, `initialized` and with nothing
        /// written to it; the volume chosen is printed. Any other state, or
        /// a tape this catalog does not know, is refused naming it. The
        /// write that follows takes its usual File 0 consent check on its
        /// own handle. Cannot be combined with a label or `--init`
        #[arg(long, conflicts_with = "label")]
        loaded: bool,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// Overwrite a tape whose File 0 names a DIFFERENT volume or is EMPTY; never a SEALED one.
        ///
        /// See `volume init --force`: the same override, the same limits.
        ///
        /// With `--init` it goes to the init only: the write that follows is
        /// never forced, so a cartridge swapped in between the two is refused
        /// at the write's own File 0 check.
        #[arg(long)]
        force: bool,
        /// Initialise the loaded cartridge as this volume first, then write it.
        ///
        /// Initialise the loaded cartridge as this volume first
        /// (`volume init <label>`: the same function, the same File 0
        /// consent check and refusals, ADR-0003 and ADR-0012 item 57), then
        /// write it with the tape still loaded. An init that refuses writes
        /// nothing and exits 2. `--force` and `--barcode` are taken from
        /// `volume init`'s flags; when a cartridge needs `--generation` or
        /// `--cartridge`, run `volume init` yourself first. ADR-0012
        /// 2026-10-15 item 59.
        #[arg(long, requires = "label", conflicts_with = "loaded")]
        init: bool,
        /// With --init: the barcode on the cartridge's sticker (default: the volume's label).
        ///
        /// With `--init`: the barcode on the cartridge's sticker, as `volume
        /// init --barcode` takes it. Without it a cartridge being registered
        /// takes the volume's label (ADR-0012 item 219).
        #[arg(long, requires = "init")]
        barcode: Option<String>,
        /// Move the volume and its cartridge to this location once sealed and confirmed.
        ///
        /// Move the volume, with its cartridge, to this location once it is
        /// sealed and confirmed (`volume move <label> --to LOCATION`). The
        /// location is checked before anything is written. Nothing moves
        /// unless the write sealed and confirmed. A move that then fails is
        /// a warning naming the `volume move` command that finishes it; the
        /// copy stands and the exit status stays 0.
        #[arg(long, value_name = "LOCATION")]
        move_to: Option<String>,
        /// Seal slices that were staged before the escrow recipient existed (ADR-0005).
        ///
        /// Only reachable for tapes copied forward via
        /// `read-slices`/`compact-read`, since `stage create` refuses to stage
        /// without escrow; use it to migrate a dying pre-escrow cartridge,
        /// knowing the copy stays unrecoverable by the escrow key.
        #[arg(long)]
        allow_missing_escrow: bool,
        /// Full-hash every staged slice from disk before the tape moves (tri-layer L1).
        ///
        /// Off by default (ADR-0012, 2026-09-30): the write then checks each
        /// slice exists at its recorded size, and a slice that rotted in
        /// staging is caught while streaming (clean abort, tape left unsealed).
        /// This costs one extra full read of the batch.
        #[arg(long)]
        prewrite_hash: bool,
        /// Fill this volume to at most this fraction of its capacity (`0.99` or `99%`).
        ///
        /// Fill this volume to at most this fraction of its capacity, for
        /// this write only: `0.99` or `99%`. Overrides the drive's
        /// `fill_ceiling` (default 97%, ADR-0012). The pre-write check
        /// refuses a layout above the ceiling and names by how much.
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// After sealing, read every file back and hash it (the tape's first full verify).
        ///
        /// After sealing, read every file back and hash it against the
        /// front index (tri-layer L3, hours on a full cartridge). Off by
        /// default (ADR-0012, 2026-10-06): the confirm then reads the front
        /// index and the seal marker, and a passing one seals the volume
        /// with no full readback recorded — `audit` and `report
        /// verify-status` name it until `volume verify` runs one. A session
        /// in which the drive refused a write with Logical Block Protection
        /// armed confirms in full regardless, with or without this flag
        /// (ADR-0012 item 186).
        #[arg(long)]
        full_confirm: bool,
        /// Keep every staged slice after the write, even of units at their copy floor.
        ///
        /// Keep the staged slices after the write seals and confirms, even
        /// of the units that have reached their copy floor. Without this
        /// flag each such unit's staging is released then; release it later
        /// with `tapectl stage clean`.
        #[arg(long)]
        keep_staging: bool,
        /// Write only the staged sets still needed at this location, then move the tape there.
        ///
        /// Write only the staged sets that still have need at this location
        /// (ADR-0012 item 151): a copy target there unmet, or short of the
        /// copy floor with no copy there yet, or a span whose earlier range
        /// is on a tape there. The other staged sets stay staged and are
        /// named. Once sealed and confirmed the volume is moved there, as
        /// `--move-to LOCATION` does; a different `--move-to` is refused.
        /// Stage for it with `tapectl stage for-location`. Without this flag
        /// the write takes every staged set.
        #[arg(long, value_name = "LOCATION")]
        for_location: Option<String>,
        /// Keep each unit's staging until every per-location copy target is met.
        ///
        /// Release each unit's staging only once every per-location copy
        /// target of it is met, not at its copy floor (ADR-0012 item 154),
        /// so the next location's copy reuses these staged slices instead
        /// of staging again; a unit that spans cartridges keeps every slice
        /// until then. Use it when staging has room; the output names the
        /// locations that still need each unit.
        #[arg(long, conflicts_with = "keep_staging")]
        keep_staging_for_locations: bool,
    },

    /// Resume an interrupted write session.
    ///
    /// Reload the SAME cartridge first: the session continues from its frozen
    /// staging files rather than rebuilding them.
    ///
    /// An already-sealed tape is RE-CONFIRMED, not refused, when the tape
    /// itself proves it is this session's own: File 0's identity matches
    /// this volume, File 0's OWN recorded seal-marker pointer equals this
    /// session's layout, and a real seal marker parses at that position.
    /// The seal is never written a second time. This is the
    /// path `volume write` sends you down when it says "run `tapectl
    /// volume resume <label>` to retry the confirm readback".
    ///
    /// Everything else quarantines the volume: a File 0 whose identity does
    /// not match, one that is unreadable or unparseable, no recorded
    /// pointer, a pointer disagreeing with this session, or a position that
    /// does not parse as a seal marker. There is no --force: `volume write
    /// --force` overrides a wrong-cartridge finding before anything is
    /// written, which has no meaning for a tape this session has already
    /// partly written.
    ///
    /// An ABORTED session is adopted and re-confirmed the same way (never
    /// written, never re-sealed) only when its seal is recorded, its
    /// condition is ok, and a passing FULL verify is recorded after the
    /// abort (ADR-0012, 2026-09-23); otherwise resume names the first unmet
    /// condition and, where one exists, the command that resolves it.
    ///
    /// A write the CATALOG lost (it was restored from a backup taken after
    /// `volume init` and before the write) is adopted as sealed, reading
    /// only, once `catalog rebuild --from-volume` has attached it and a
    /// passing full verify is recorded after that rebuild — and only when
    /// File 0's uuid is this volume's, a seal marker binds the front index,
    /// and every slice hash in the front index is the one this catalog
    /// recorded when it staged that slice (ADR-0012, 2026-09-29 later).
    ///
    /// Refuses any volume whose CATALOG status is not `initialized` — a
    /// volume recorded sealed, retired or erased, or whose condition is
    /// quarantined, is not a write target (ADR-0012); no flag overrides it.
    /// That is a different question from whether the loaded TAPE carries a
    /// seal marker, which is what the re-confirm path above is about.
    ///
    /// Once the resumed volume is sealed and confirmed, staging is released
    /// or kept exactly as `volume write` does it (`--keep-staging` opts out),
    /// and the volume is moved as `volume write --move-to` moves it.
    ///
    /// The write that began the session recorded what it asked for once its
    /// tape is sealed: `--full-confirm`, `--move-to`, `--for-location`'s
    /// move, `--keep-staging` and `--keep-staging-for-locations`. A resume
    /// keeps all of it, and says so before it touches the drive; the flags
    /// given here add to it. A full confirm is never downgraded to a quick
    /// one, and a `--move-to` naming another place than the recorded one is
    /// refused naming both. A session written before tapectl 1.9.0 recorded
    /// nothing, and the resume does what its own flags say.
    ///
    /// Exit status: `volume write`'s (0 sealed and confirmed, 2 nothing
    /// written, 3 confirm inconclusive, 4 interrupted, 5 aborted, 6
    /// quarantined, 75 catalog busy). A resume refused before it changed
    /// the session exits 2 and leaves the session as it was.
    Resume {
        /// Volume label. Give it, or give `--loaded` instead
        #[arg(required_unless_present = "loaded")]
        label: Option<String>,
        /// Resume the loaded tape, named by its File 0.
        ///
        /// Resume the loaded tape without naming it: File 0 is read (a
        /// `volume identify` contact) and the tape is resumed only when it
        /// is one of this catalog's volumes with an interrupted write
        /// session, a re-confirmable aborted one, or a write the catalog
        /// lost; the volume chosen is printed. Any other state, or a tape
        /// this catalog does not know, is refused naming it. Cannot be
        /// combined with a label
        #[arg(long, conflicts_with = "label")]
        loaded: bool,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// Full-hash every staged slice while revalidating, as `volume write --prewrite-hash`.
        ///
        /// See `volume write --prewrite-hash`: the revalidation full-hashes
        /// every staged slice instead of size-checking it. The session's
        /// frozen generated files are re-hashed either way.
        #[arg(long)]
        prewrite_hash: bool,
        /// Read every file back after the seal, as `volume write --full-confirm`.
        ///
        /// See `volume write --full-confirm`: the confirm this resume
        /// runs (or re-enters) reads every file back. A full readback that
        /// was interrupted CONTINUES: the files it already read back clean
        /// are not read again, as long as the front index on the tape is
        /// the one they were checked against. Without this flag the resume
        /// runs the confirm the interrupted write asked for: the full
        /// readback when it had `--full-confirm`, else the quick confirm,
        /// which leaves the readback to `volume verify`. A session in which
        /// the drive refused a write with Logical Block Protection armed, in
        /// any run, confirms in full regardless (ADR-0012 item 186).
        #[arg(long)]
        full_confirm: bool,
        /// Keep every staged slice, as `volume write --keep-staging`.
        ///
        /// See `volume write --keep-staging`: the staged slices stay even
        /// when this resume completes the last copy the policy asks for.
        #[arg(long)]
        keep_staging: bool,
        /// Move the volume and its cartridge to this location once sealed and confirmed.
        ///
        /// Move the volume, with its cartridge, to this location once it is
        /// sealed and confirmed, as `volume write --move-to` does. The
        /// interrupted write's own `--move-to` or `--for-location` is kept
        /// without this flag; naming another place here is refused, naming
        /// both. The location is checked before the drive is touched.
        #[arg(long, value_name = "LOCATION")]
        move_to: Option<String>,
    },

    /// Abandon a volume's unfinished write session for good.
    ///
    /// The session becomes ABORTED. Use this when a `volume resume` reports a
    /// revalidation failure you know to be permanent (the staged data is really
    /// gone), or to clear a `planned` session that was killed before anything
    /// was written. Nothing can tell a transient cause from a permanent one but
    /// you, which is why resume never decides this on its own.
    ///
    /// The tape is never contacted (hence no --device): the cartridge is left
    /// exactly as the session left it, and the staged files stay until you
    /// release them: the abort prints the `tapectl stage clean --unit U
    /// --version V --force` of each set it leaves. The session becomes ABORTED:
    /// `volume resume` will not pick it up again unless its seal is recorded
    /// AND a clean full verify is recorded after the abort (ADR-0012,
    /// 2026-09-23), and a session aborted before its seal is never
    /// resumable. When the seal is recorded, keep staging if you intend to
    /// verify and resume: that re-confirm revalidates against the staged
    /// files, so releasing them forfeits it.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Abort {
        /// Volume label
        label: String,
        // No local `yes` field: consent comes from the GLOBAL `--yes`/`-y`
        // (issue #240). It used to be redeclared here as `#[arg(long)]`,
        // which shares clap's arg id with the global but NOT its `short` --
        // and the local declaration wins for this subcommand's parser, so
        // `tapectl volume abort L -y` died with "unexpected argument '-y'"
        // while `tapectl -y volume abort L` and `... --yes` both worked.
        // One declaration cannot drift from itself.
    },

    /// Verify volume contents via the keyless chain walk (seal -> front index -> content).
    ///
    /// Default tier is `--full` (integrity: hashes every content file);
    /// `--quick` opts down to navigable (seal binding + front index
    /// self-consistency only, no per-file content hashing).
    ///
    /// A full verify that was stopped part-way CONTINUES when run again:
    /// files the volume's latest readback (this command's or a write's
    /// `--full-confirm`) already read back clean are not read again, as
    /// long as the front index on the tape is the one they were checked
    /// against and no `cartridge erase` has begun on the cartridge since.
    ///
    /// A full verify that passes also records the volume's write figures
    /// (bytes written, data files, write dates) when the write that sealed
    /// it could not, from the front index it read and the catalog's own
    /// rows; figures already recorded are left as they are.
    ///
    /// Exit status: 0 = every checked file matched. 2 = the verify PROVED
    /// THE MEDIUM BAD: the volume is quarantined and no longer counts as a
    /// copy — write its content to another cartridge. 3 = inconclusive: a
    /// drive or transport failure, or an error before any verdict (no
    /// cartridge loaded, the wrong tape, an unknown label, a mistyped
    /// command line); the volume is untouched — check the drive and verify
    /// again.
    #[command(after_long_help = VERIFY_EXAMPLES)]
    Verify {
        /// Volume label.
        ///
        /// Without it the loaded tape names itself: File 0 is read (the read a
        /// verify makes at contact anyway) and the volume is found in this
        /// catalog by its uuid; the one chosen is printed. A label that is
        /// given is checked against File 0 as ever. A tape this catalog does
        /// not know is refused, naming what File 0 says
        label: Option<String>,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// Full chain walk: hash every content file against the front index (the default).
        ///
        /// Full integrity chain walk (default): hash every content file
        /// against the front index's ciphertext hashes.
        #[arg(long, conflicts_with = "quick")]
        full: bool,
        /// Quick chain walk: the seal binding and the front index only, no content hashing.
        ///
        /// Quick navigable-only chain walk: seal binding + front index
        /// self-consistency, no per-file content hashing.
        #[arg(long)]
        quick: bool,
    },

    /// Identify the loaded tape: print its File 0 and what this catalog makes of it.
    ///
    /// File 0 goes to stdout; what this catalog makes of the tape goes to
    /// stderr.
    ///
    /// With `--json`, one object: File 0's `label` and `uuid` (and its text
    /// as `file0`), the catalog's `status`, `condition` and `location` for
    /// that volume (null when it has none of that uuid), the `cartridge`
    /// (the chip `serial` read now, the catalog's `barcode` for it, and the
    /// identity File 0 records), the `sealed` facts the catalog records,
    /// and the `note` and `contradiction`. A tape that contradicts the
    /// catalog still exits non-zero.
    ///
    /// Exit status: 0 = File 0 read, and the catalog agrees or does not know the
    /// tape; 2 = the tape contradicts the catalog, or an error; 75 = the catalog
    /// was busy.
    Identify {
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
    },

    /// Move a volume to a location
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Move {
        /// Volume label
        label: String,
        /// Destination location name
        #[arg(long)]
        to: String,
    },

    /// Retire a volume (with impact analysis)
    ///
    /// Asks the ADR-0008 Tier-2 question when a version would be left below
    /// its policy or a unit would read as zero-copy; the global `--yes`
    /// answers it (without `--yes`, a non-interactive run is refused). It
    /// never waives the Tier-3 floor: a volume holding the last eligible
    /// copy of a live version is refused outright and no flag reaches it.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Retire {
        /// Volume label
        label: String,
    },

    /// Return a retired volume to service: the inverse of `volume retire`
    ///
    /// Takes back a `volume retire` while the volume's cartridge is not yet
    /// erased. The volume's status goes back to the one it had before the
    /// retirement (sealed, initialized or active), and a cartridge the
    /// retirement moved to pending_erase goes back to in_use, each with an
    /// audit row: what `volume retire` recorded, undone. No question is
    /// asked: returning a volume to service removes no copy.
    ///
    /// Refused, with nothing changed: a volume that is not retired; one whose
    /// cartridge was erased or marked erased (`cartridge erase`, `cartridge
    /// mark-erased`); one retired another way (`cartridge retire`, whose way
    /// back is `cartridge unretire`; `volume rewrite` and `volume
    /// compact-finish`, which retire a source once its data is on another
    /// volume; a catalog rebuilt from tape, which records no retirement); one
    /// on a retired_permanent cartridge; and, as `volume retire` is, a volume
    /// a write, resume or verify holds right now.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was
    /// busy, or a session holds the volume.
    Unretire {
        /// Volume label
        label: String,
    },

    /// Read encrypted slices from a volume into staging (then use `volume write` to write them)
    ///
    /// Reads the unit's slices off the loaded tape, checks each against its
    /// recorded hash, and records where it put them, so `volume write` can
    /// write them to another cartridge without the source directory. Every
    /// version of the unit on the volume is read except those marked
    /// reclaimable or purged; `--version` reads one version, whatever its
    /// state. The staging directory is checked for room before the first
    /// slice is read, and a read that does not finish removes what it wrote.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    ReadSlices {
        /// Unit name to read
        #[arg(value_name = "UNIT")]
        unit: String,
        /// Source volume label
        #[arg(long, value_name = "LABEL")]
        from: String,
        /// Read only this version of the unit (a reclaimable or purged version is read when named).
        ///
        /// Without it, every version on the volume except the reclaimable and
        /// purged ones is read.
        #[arg(long, value_name = "N")]
        version: Option<i64>,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
    },

    /// Read live encrypted slices from a volume to staging (compaction step 1)
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    CompactRead {
        /// Source volume label
        label: String,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
    },

    /// Write everything staged, compact-read's slices included (compaction step 2)
    ///
    /// It writes everything staged to the destination, as `volume write`
    /// does, not only the slices `compact-read` staged.
    ///
    /// Exit status: `volume write`'s (0 sealed and confirmed, 2 nothing
    /// written, 3 confirm inconclusive, 4 interrupted, 5 aborted, 6
    /// quarantined, 75 catalog busy).
    CompactWrite {
        /// Destination volume label
        #[arg(long = "to", value_name = "LABEL")]
        destination: String,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// See `volume write --allow-missing-escrow`.
        ///
        /// A compaction whose source volume predates the escrow recipient needs
        /// this to proceed.
        #[arg(long)]
        allow_missing_escrow: bool,
        /// See `volume write --prewrite-hash`.
        #[arg(long)]
        prewrite_hash: bool,
        /// See `volume write --fill-ceiling`: this write only.
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// See `volume write --full-confirm`.
        #[arg(long)]
        full_confirm: bool,
    },

    /// Show bin-packing plan for pending staged data
    ///
    /// It also shows the order one write of everything staged takes (owed
    /// runs of a span in progress, then the queue), the slices each plans,
    /// where each sits against the fill ceiling, and the units that would
    /// wait for the next tape. An estimate: the volume's own files are not
    /// counted.
    ///
    /// A plan needs no drive: the tapes are estimated for `--generation`, or
    /// the configured drive's own generation, and the drive is never opened
    /// or probed, so it need not be attached. With neither, the plan is
    /// shown without the estimate. `volume init` decides each cartridge's
    /// real capacity.
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Plan {
        /// Number of copies to plan.
        ///
        /// Default: the largest copy floor among the staged units (each unit's
        /// `min_copies`, or the sum of its `copies_at` targets when that is
        /// larger), which the plan names
        #[arg(long)]
        copies: Option<i64>,
        /// Estimate against this media generation rather than the drive's own.
        ///
        /// Estimate against this media generation rather than the drive's
        /// own (ADR-0010) — e.g. counting LTO-5 cartridges for an LTO-6
        /// drive. No cartridge need be loaded, and with no drive configured
        /// the estimate takes a drive's defaults (the 97% fill ceiling, the
        /// 50M reserve before the hard end); this is an estimate, and the
        /// authoritative figure is each volume's own `capacity_bytes` once
        /// `volume init` has detected the medium it is actually on.
        #[arg(long)]
        generation: Option<String>,
        /// Which configured drive to plan against, by its device path.
        ///
        /// Only needed when more than one `[[backends.lto]]` is configured —
        /// without it, planning errored outright on a multi-drive config rather
        /// than asking.
        #[arg(long)]
        device: Option<String>,
        /// Estimate at this fill ceiling (`0.99` or `99%`) instead of the drive's.
        ///
        /// Estimate at this fill ceiling instead of the drive's
        /// `fill_ceiling` (default 97%): `0.99` or `99%`.
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// List first the staged units a write would help (too few copies, a missing place).
        ///
        /// List first the staged units a write would help: those whose
        /// audit finds too few copies or a required location with no copy,
        /// each with what it falls short of. `volume write` writes every
        /// staged set either way; this orders the listing only.
        #[arg(long)]
        policy_aware: bool,
    },

    /// Retire source volume after compaction (compaction step 3)
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    CompactFinish {
        /// Source volume label to retire
        label: String,
        /// Waive the Tier-2 prompt (a version left below its policy); never a Tier-3 refusal.
        ///
        /// Waive the ADR-0008 Tier-2 prompt: proceed when the retirement
        /// leaves a live version below its policy but above zero. It
        /// defeats NEITHER Tier-3 refusal — a live slice with
        /// no copy on another volume, and the last eligible copy of a live
        /// version, each stop the retirement outright and no flag reaches
        /// them.
        #[arg(long)]
        force: bool,
    },

    /// Interactive compaction: read + write + finish in one flow
    ///
    /// One drive (`--device`) serves both the read and the write, so the
    /// flow PAUSES after step 1 for you to unload the source and load the
    /// destination — always, with or without `--to`. It therefore needs a
    /// terminal, and without one it refuses before reading anything. To
    /// compact unattended, run the steps separately: `volume compact-read
    /// <SOURCE>`, swap cartridges, `volume compact-write --to
    /// <DEST>`, then `volume compact-finish <SOURCE>`.
    ///
    /// Step 3 applies `compact-finish`'s ADR-0008 Tier-2 gate and may
    /// refuse non-interactively without `--force`. When it does, the
    /// destination tape is already written and sealed and nothing is lost:
    /// `volume compact-finish <SOURCE> --force` completes the flow without
    /// re-reading or re-writing anything.
    ///
    /// Exit status: `volume write`'s, for step 2's write (0 sealed and
    /// confirmed, 2 nothing written, 3 confirm inconclusive, 4 interrupted,
    /// 5 aborted, 6 quarantined, 75 catalog busy). A step 1 failure exits 2:
    /// step 1 writes nothing. Step 3 refused for consent (no terminal, no
    /// --yes) exits 0 with a warning naming `volume compact-finish --force`:
    /// the destination is sealed, confirmed and a full carry-forward. Step 3
    /// refused because content was not carried forward exits 2.
    Compact {
        /// Source volume label
        label: String,
        /// Destination volume label (already initialised).
        ///
        /// With it, the pause after step 1 only asks you to swap cartridges and
        /// press Enter; without it, that pause also asks for the label. It
        /// never skips the swap: the destination is written through the same
        /// drive the source was read from.
        #[arg(long)]
        to: Option<String>,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// See `volume write --allow-missing-escrow`.
        #[arg(long)]
        allow_missing_escrow: bool,
        /// See `volume write --prewrite-hash` (step 2's write).
        #[arg(long)]
        prewrite_hash: bool,
        /// See `volume write --fill-ceiling` (step 2's write).
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// See `volume write --full-confirm` (step 2's write).
        #[arg(long)]
        full_confirm: bool,
        /// Waive step 3's Tier-2 prompt, as `volume compact-finish --force`.
        ///
        /// See `volume compact-finish --force`: step 3's ADR-0008 Tier-2 gate.
        ///
        /// With this (or the global `--yes`) step 3 asks nothing; the cartridge
        /// swap after step 1 still waits for you.
        #[arg(long)]
        force: bool,
    },

    /// Compact a volume IN PLACE, on its own cartridge (stage, retire, erase, write back)
    ///
    /// Reads the live slices into staging, retires the volume, erases its
    /// cartridge and writes the slices back to the same cartridge as a new
    /// volume. One drive (`--device`), the source loaded. The space held by
    /// reclaimable and purged versions is freed without a second cartridge,
    /// even when the volume holds the only copy of a unit. In order:
    ///
    /// 1. Checks that need no tape: the source is sealed and trusted, `--label`
    ///    is free, the cartridge carries no other live volume, the drive can
    ///    write its generation, the live data fits one tape, and staging has
    ///    room for it. A consent the run could never be given is refused here,
    ///    before anything is read.
    ///
    /// 2. The live slices are read into staging (`compact-read`'s read), then
    ///    each is read back from the staging disk and matched against its
    ///    recorded hash. A mismatch refuses, the source untouched.
    ///
    /// 3. Consent. If every live slice has a copy on another sealed volume,
    ///    the usual Tier-2 prompt for a version left below its policy (a
    ///    terminal asks; the global `--yes` confirms in advance; no terminal and
    ///    no `--yes` refuses). If some live slice has NO copy anywhere else,
    ///    the retire family's zero floor is amended for this command alone: the
    ///    units and versions, the staging path and the window are shown, and the
    ///    source's label must be typed at a terminal, or given as
    ///    `--only-copy-on-staging LABEL` for an unattended run. `--yes` does not
    ///    give it. Every other way to retire a volume keeps its absolute floor.
    ///
    /// 4. The source is retired, its cartridge erased (`cartridge erase`'s
    ///    own checks), `NEW` initialised on it, the staged slices written with
    ///    the FULL confirm (every file read back), and only then is staging
    ///    released.
    ///
    /// From the erase until `NEW` passes that readback the staging disk may
    /// hold the ONLY copy of some units. That window is named in the events
    /// and the session log. If the command stops in it, the staged slices
    /// stay staged and nothing releases them (`stage clean --force`
    /// included); the error names the command that finishes the job:
    /// `volume rewrite --resume NEW`.
    ///
    /// `--dry-run` runs the checks of step 1 and shows the plan and the
    /// consent it would need, touching nothing.
    ///
    /// Exit status: `volume write`'s (0 sealed and confirmed, 2 refused with
    /// the tape untouched, 3 confirm inconclusive, 4 stopped after the tape
    /// was touched and resumable, 5 aborted, 6 quarantined, 75 catalog busy).
    Rewrite {
        /// Source volume label (not with --resume)
        #[arg(required_unless_present = "resume", conflicts_with = "resume")]
        source: Option<String>,
        /// The label of the NEW volume written on the same cartridge (not with --resume).
        #[arg(
            long,
            value_name = "NEW",
            required_unless_present = "resume",
            conflicts_with = "resume"
        )]
        label: Option<String>,
        /// Finish a rewrite that stopped, from wherever the catalog says it stopped.
        ///
        /// Finish the rewrite that was to write NEW and stopped: erase, init
        /// and write from wherever the catalog says it stopped, then lift
        /// the hold on the staged slices once NEW has passed a full readback
        #[arg(
            long,
            value_name = "NEW",
            conflicts_with_all = ["source", "label", "only_copy_on_staging", "with_staged"]
        )]
        resume: Option<String>,
        /// Consent to rewriting a volume that holds a unit's only copy: the SOURCE label.
        ///
        /// Consent, for an unattended run, to rewriting a volume that holds
        /// the only copy of some unit: the SOURCE volume's label, exactly. A
        /// different label refuses. `--yes` does not give this consent.
        #[arg(long, value_name = "SOURCE_LABEL", requires = "label")]
        only_copy_on_staging: Option<String>,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// See `volume write --allow-missing-escrow`.
        #[arg(long)]
        allow_missing_escrow: bool,
        /// See `volume write --prewrite-hash`.
        #[arg(long)]
        prewrite_hash: bool,
        /// See `volume write --fill-ceiling`: this command only.
        #[arg(long, value_parser = crate::config::parse_fill_ceiling)]
        fill_ceiling: Option<f64>,
        /// Write whatever else is staged beside the rewrite's slices.
        ///
        /// Without it the new volume carries the rewrite's slices and nothing
        /// else.
        #[arg(long)]
        with_staged: bool,
        /// Release nothing from staging after the full readback.
        #[arg(long)]
        keep_staging: bool,
    },

    /// Record and inspect WAREHOUSE DEPOSITS of sealed volumes (ADR-0006).
    ///
    /// tapectl does NOT move the bytes: an operator copies a sealed
    /// volume's bytes to cold cloud storage by the documented external
    /// procedure (rclone / aws-cli) and
    /// then RECORDS that copy here, so the catalog can reason about it.
    Deposit {
        #[command(subcommand)]
        command: DepositCommands,
    },

    /// List every volume, most recently written first.
    ///
    /// Catalog-only: never opens a drive. Every status is shown by default —
    /// ADR-0011: retired means unfit to WRITE, not unreadable ("a retired
    /// volume can still be restored from"), and the dangerous failure for an
    /// inventory is a tape you forgot you had. `--status` narrows; nothing is
    /// hidden without it.
    ///
    /// GENERATION and CAPACITY are what `volume init` decided for the volume
    /// (capacity decimal, as the box counts it); `--json` carries them as
    /// `media_type` and `capacity_bytes`.
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    List {
        /// Only volumes in this status (initialized, active, retired, erased, sealed).
        ///
        /// Every status is shown when omitted. A medium's CONDITION (e.g.
        /// quarantined) is its own fact now (ADR-0012, the 2026-09-17
        /// amendment) and is shown in its own column/line, not filterable here.
        #[arg(long)]
        status: Option<String>,
    },

    /// The dossier for one volume: capacity, cartridge, place, units, writes, verifies.
    ///
    /// Catalog-only: never opens a drive. Summarises the units carried (a
    /// cartridge can hold hundreds) by default; pass `--units` to list every
    /// one instead of the largest few.
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Info {
        /// Volume label
        label: String,
        /// List every unit carried by this volume instead of the summary
        #[arg(long)]
        units: bool,
    },

    /// Record a pre-existing volume in the catalog
    ///
    /// Writes a catalog row for a tape this catalog has never seen and
    /// never touches the drive. For a tape tapectl wrote, `catalog rebuild
    /// --from-volume` reads what is on it instead.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Import {
        /// Volume label
        #[arg(value_name = "LABEL")]
        label: String,
        /// Media generation (e.g., LTO-6, LTO-7, LTO-7-M8, LTO-8)
        #[arg(long)]
        generation: String,
        /// Capacity (e.g., "2500G").
        ///
        /// Decimal, as printed on the cartridge (K=10^3 ... T=10^12; ADR-0012)
        /// — not the binary unit `slice_size`/`enospc_buffer` use.
        ///
        /// Defaults to the generation table's native capacity for
        /// `--generation` when omitted (ADR-0010, decision 3).
        #[arg(long)]
        capacity: Option<String>,
        /// Which configured drive this volume belongs to, by its device path (ADR-0010).
        ///
        /// Only needed when more than one drive is configured; with one drive,
        /// or none, the behaviour is unchanged. Resolved leniently: this
        /// command only writes a catalog row and never touches the device, so a
        /// path no configured drive claims is not an error.
        #[arg(long)]
        device: Option<String>,
        /// Notes
        #[arg(long)]
        notes: Option<String>,
    },
}

/// `volume deposit` -- record and list warehouse copies (ADR-0006).
#[derive(Subcommand, Debug)]
pub enum DepositCommands {
    /// Record that a sealed volume's bytes now also exist at a warehouse.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Add {
        /// Volume label whose bytes were deposited
        label: String,
        /// Warehouse location name (must be a location of kind `warehouse`)
        #[arg(long)]
        to: String,
        /// The provider's receipt / object-version identifier, if it gave one.
        ///
        /// There is deliberately no checksum field: tapectl did not perform the
        /// copy, so a typed-in checksum would be a claim about a claim.
        #[arg(long)]
        receipt: Option<String>,
        /// Storage class the bytes were placed in (e.g. DEEP_ARCHIVE)
        #[arg(long)]
        storage_class: Option<String>,
        /// Free-text note
        #[arg(long)]
        notes: Option<String>,
    },
    /// List recorded deposits
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    List {
        /// Only deposits of this volume
        #[arg(long)]
        volume: Option<String>,
    },
    /// Un-record a deposit whose bytes are gone from the warehouse.
    ///
    /// ADR-0006 names the reason this must exist: "a warehouse copy dies
    /// weeks after payment stops". A lapsed bill or a provider lifecycle
    /// rule deletes the object without telling tapectl, and a deposit row
    /// that outlives its bytes keeps counting as a copy at exactly the
    /// gates that decide whether local data may be deleted.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Remove {
        /// Volume label whose deposit is gone
        label: String,
        /// Warehouse location the deposit was recorded at
        #[arg(long)]
        from: String,
    },
}

/// `volumes.status`'s CHECK constraint
/// (`src/db/migrations/032_drop_volume_status_full.sql`, which last rewrote
/// it and is the schema's current word on it: `full` left there, as `blank`
/// and `missing` left in 026 -- nothing ever wrote any of them; issue #362,
/// ADR-0012 amendment 2026-10-07 item 16). `quarantined` is deliberately
/// absent: ADR-0012's 2026-09-17 amendment ("the status column is the
/// operator's; a medium's condition is its own fact", issue #242) moved it to
/// `volumes.observed_condition` in 017 — it left this CHECK entirely, it was
/// not merely renamed within it. Pinned to the live schema by
/// `volume_statuses_equal_the_live_check`.
const VOLUME_STATUSES: &[&str] = &["initialized", "active", "retired", "erased", "sealed"];

/// `volume list --status` is a usage error when it names anything other
/// than one of `VOLUME_STATUSES` (issue #171, ADR-0012) — `volumes.status`
/// never had an `offsite` value (a volume's place has always been
/// `location_id`, since `007_warehouse_locations.sql`), so this needs no
/// ADR-0011 special case the way `cartridge list --status` does.
///
/// `quarantined` gets its own message rather than the bare "unknown value"
/// `validate_closed_set` would otherwise give it (issue #242): operators
/// have typed it here for a long time, and it is not simply unknown — it
/// moved to a different fact entirely.
fn validate_volume_status(value: &str) -> Result<()> {
    if value == "quarantined" {
        return Err(TapectlError::Other(
            "--status quarantined: \"quarantined\" is a medium condition now, not a status \
             (ADR-0012, the 2026-09-17 amendment) -- it moved to `volumes.observed_condition` \
             and cannot be used to filter `--status`. `volume list`/`volume info` show it in \
             their own CONDITION field/line alongside status."
                .to_string(),
        ));
    }
    crate::config::validate_closed_set("--status", value, VOLUME_STATUSES)
        .map_err(TapectlError::Other)
}

/// What [`clean_clear_message`] is told of the volume whose condition a
/// clean full verify just cleared: three facts, named at the call so none
/// can take another's place (review round 1 A14).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CleanClearFacts {
    /// `volumes.sealed_at` is set: the seal marker is on the tape.
    pub sealed_at_set: bool,
    /// `policy::coverage::counts_as_copy`'s answer for the volume.
    pub counts_as_copy: bool,
    /// `volume::session::resume_would_reconfirm`'s answer for the volume.
    pub resume_would_reconfirm: bool,
}

/// The three things a clean FULL verify's clearing of
/// `volumes.observed_condition` can honestly be told to the operator
/// (issue #280), chosen by `counts_as_copy` — the exact answer
/// `policy::coverage::counts_as_copy` gives for this volume, i.e. the same
/// predicate `audit`/`report copies`/every `min_copies` gate reads. Kept as
/// its own pure function (no `Connection`, no `VerifyReport`) so each of
/// the three outcomes can be pinned by its own test without a live
/// store/DB round trip through the whole `volume verify` command.
///
/// `clear_condition_on_clean_full_verify` (`src/volume/quarantine.rs`) only ever
/// writes `observed_condition`; `volumes.status` never moves here or there
/// — a medium observation never moves the operator's column (ADR-0012's
/// 2026-09-23 amendment rejected exactly that). So "counts as a copy again"
/// is only ever true in the one case this message was originally written
/// for (`counts_as_copy` true, which after a clean clear means `status =
/// 'sealed'`).
///
/// The remedy for a sealed-but-unconfirmed volume is `volume resume`, which
/// re-enters `confirm` on the recorded seal (the 2026-09-21 amendment for an
/// `interrupted` session; the 2026-09-23 amendment for an `aborted` one this
/// very verify may just have made adoptable). It is named ONLY when
/// `resume_would_reconfirm` — `volume::session::resume_would_reconfirm`,
/// the same admission `volume resume` itself applies — is true, because
/// naming it otherwise hands the operator a command that refuses.
pub(crate) fn clean_clear_message(
    label: &str,
    previous_condition: &str,
    status: &str,
    facts: CleanClearFacts,
) -> String {
    let CleanClearFacts {
        sealed_at_set,
        counts_as_copy,
        resume_would_reconfirm,
    } = facts;
    if counts_as_copy {
        format!(
            "volume \"{label}\" RETURNED TO SERVICE: a full verify read every file back and \
             found no mismatch, so its condition moves from \"{previous_condition}\" to \"ok\" \
             and it counts as a copy again (ADR-0012, 2026-09-18). Its status was never touched."
        )
    } else if status == "retired" {
        format!(
            "volume \"{label}\": a full verify read every file back and found no mismatch, so \
             its condition moves from \"{previous_condition}\" to \"ok\" — but it remains \
             RETIRED (`volumes.status = \"retired\"`), so it still counts as a copy for \
             nothing. That status was set deliberately, and a clean medium observation does \
             not undo it."
        )
    } else {
        // A plain `&str`, not `format!` — it interpolates nothing, and
        // `clippy::useless_format` is an error under `-D warnings`.
        //
        // "confirm PASSED", not "confirm completed": in this state confirm
        // did run to completion. It took `SealedPending::confirm`'s
        // `proves_medium_bad` branch, which is what recorded the quarantine
        // this verify has just cleared. What never happened is confirm
        // passing — the one branch that moves `writes` to `completed` and
        // `volumes.status` to `sealed`. Saying "completed" would read as if
        // confirm had crashed or never run, which is a different fault with
        // a different remedy.
        let sealed_note = if sealed_at_set {
            " The tape IS physically sealed, though: the seal marker and every byte are on \
             it, and this verify just read them all back. What is missing is the catalog's \
             record that the write session's confirm PASSED, which is the only thing that \
             sets \"sealed\"."
        } else {
            ""
        };
        let remedy = if resume_would_reconfirm {
            format!(
                " With this same cartridge loaded, run `tapectl volume resume {label}`: it \
                 re-enters the write session's confirm on the recorded seal — it never writes \
                 or re-seals the tape — and a passing confirm is what makes the volume count \
                 as a copy."
            )
        } else {
            String::new()
        };
        format!(
            "volume \"{label}\": a full verify read every file back and found no mismatch, so \
             its condition moves from \"{previous_condition}\" to \"ok\" — but it still does \
             NOT count as a copy: its status is \"{status}\", not \"sealed\".{sealed_note}{remedy}"
        )
    }
}

/// The `--json` twin of [`clean_clear_message`]'s branch selection (issue
/// #280): `returned_to_service` must never read `true` when the volume
/// does not currently count as a copy, exactly as the human message must
/// never claim RETURNED TO SERVICE in that case. `cleared` is
/// `report.cleared.is_some()` — this verify actually cleared the
/// condition — and `counts_as_copy` is `policy::coverage::counts_as_copy`'s
/// answer for this volume. Pulled out, like `clean_clear_message`, so this
/// one bit of `--json` semantics can be pinned by a test without a live
/// DB/store round trip.
fn returned_to_service_json(cleared: bool, counts_as_copy: bool) -> bool {
    cleared && counts_as_copy
}

/// `volume rewrite`'s `--json` document for a run that returned.
///
/// Review 16 WP-1 (ruled 2026-12-22): a `--resume` that found nothing left
/// to write and closed its record wrote no volume, so its `status` is
/// `closed_without_writing`, not `completed`, and `reason` (present only
/// then) is the library's sentence: where the copies are and what is left
/// to do with the cartridge. The exit code is 0 either way: the record is
/// closed and nothing is owed.
fn rewrite_done_json(report: &crate::volume::rewrite::RewriteReport) -> serde_json::Value {
    let mut base = serde_json::json!({
        "source": report.source,
        "destination": report.destination,
        "status": if report.closed_without_writing.is_some() {
            "closed_without_writing"
        } else {
            "completed"
        },
        "consent": report.consent.as_str(),
        "slices": report.slices,
        "bytes": report.bytes,
        "reclaimed_bytes": report.reclaimed_bytes,
        "resumed": report.resumed,
    });
    if let (Some(why), Some(obj)) = (&report.closed_without_writing, base.as_object_mut()) {
        obj.insert("reason".into(), why.as_str().into());
    }
    match &report.release {
        Some(release) => staging_release_json(base, release),
        None => base,
    }
}

/// What `volume rewrite` prints on stdout for a run that returned, before
/// the staging release's own lines. A `--resume` that closed its record
/// without writing (review 16 WP-1) says that and why: no volume was written,
/// so nothing is "complete", "sealed and fully read back" or "the copy of
/// record".
fn rewrite_done_lines(report: &crate::volume::rewrite::RewriteReport) -> Vec<String> {
    if let Some(why) = &report.closed_without_writing {
        return vec![
            format!(
                "volume rewrite \"{}\" -> \"{}\" closed without writing: nothing was written \
                 to \"{}\", and the rewrite's record is closed",
                report.source, report.destination, report.destination
            ),
            format!("  {why}"),
        ];
    }
    let mut lines = vec![format!(
        "volume rewrite \"{}\" -> \"{}\" complete: {}{}, sealed and fully read back{}",
        report.source,
        report.destination,
        crate::render::plural(report.slices as i64, "slice", "slices"),
        if report.bytes > 0 {
            format!(" ({})", crate::util::format_bytes_binary(report.bytes))
        } else {
            String::new()
        },
        if report.resumed { " (resumed)" } else { "" },
    )];
    if report.reclaimed_bytes > 0 {
        lines.push(format!(
            "  freed on the cartridge: {} (reclaimable and purged versions)",
            crate::util::format_bytes_binary(report.reclaimed_bytes)
        ));
    }
    lines.push(format!(
        "  \"{}\" is retired and erased; the window is closed — the new volume is the copy of \
         record",
        report.source
    ));
    lines
}

/// `base` with the release's keys added (issue #440), the names
/// `collection run --json` already uses where they mean the same thing.
/// Always present so a scripted consumer never branches on whether a key
/// exists: `staging_released` (true when no unit written kept its staging),
/// `stage_sets_released` and `bytes_freed` (whatever was released, a
/// partial release included), `units_released` (by name; additive, ADR-0012
/// item 217), `under_copied` (the units that kept their staging, each with
/// its `copy_floor`, empty unless one did), `keep_staging` and
/// `release_warning` (null unless the release failed).
pub(crate) fn staging_release_json(
    mut base: serde_json::Value,
    release: &StagingRelease,
) -> serde_json::Value {
    let (released, sets, bytes) = match release {
        StagingRelease::Released(c, _) => (true, c.sets_cleaned, c.bytes_freed),
        // #478: slices released while the whole-set release kept the rest;
        // item 217: and the units released beside the kept ones.
        StagingRelease::Retained {
            slices, cleaned, ..
        } => (
            false,
            cleaned.as_ref().map_or(0, |c| c.sets_cleaned) + slices.sets_cleaned,
            cleaned.as_ref().map_or(0, |c| c.bytes_freed) + slices.bytes_freed,
        ),
        _ => (false, 0, 0),
    };
    let units_released: Vec<&str> = match release {
        StagingRelease::Retained { released, .. } | StagingRelease::Released(_, released) => {
            released.iter().map(String::as_str).collect()
        }
        _ => Vec::new(),
    };
    let under: Vec<serde_json::Value> = match release {
        StagingRelease::Retained { units, .. } => units
            .iter()
            .map(|p| {
                serde_json::json!({
                    "unit": p.unit_name,
                    "copies": p.copies,
                    // OQ5: the copy floor, named for what it is.
                    "copy_floor": p.min_copies,
                    // #493, additive: with `--keep-staging-for-locations`,
                    // the per-location targets still unmet; empty otherwise.
                    "short_locations": p.short_at.iter().map(|l| serde_json::json!({
                        "location": l.location,
                        "copies": l.copies,
                        "target": l.target,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    let warning = match release {
        StagingRelease::Failed(w) => Some(w.as_str()),
        _ => None,
    };
    // #478, additive: the per-slice release of the sets that hold a range,
    // `[{"stage_set_id", "slices": [..]}]`, empty when none does.
    let per_set = |sets: &[(i64, Vec<i64>)]| -> serde_json::Value {
        sets.iter()
            .map(|(id, slices)| serde_json::json!({"stage_set_id": id, "slices": slices}))
            .collect::<Vec<_>>()
            .into()
    };
    let (slices_released, slices_short) = match release_slices(release) {
        Some(r) => (per_set(&r.slices_released), per_set(&r.slices_short)),
        None => (per_set(&[]), per_set(&[])),
    };
    if let Some(obj) = base.as_object_mut() {
        obj.insert("staging_released".into(), released.into());
        obj.insert("stage_sets_released".into(), sets.into());
        obj.insert("bytes_freed".into(), bytes.into());
        obj.insert("units_released".into(), units_released.into());
        obj.insert("under_copied".into(), under.into());
        obj.insert("slices_released".into(), slices_released);
        obj.insert("slices_short".into(), slices_short);
        obj.insert(
            "keep_staging".into(),
            matches!(release, StagingRelease::Kept).into(),
        );
        obj.insert("release_warning".into(), warning.into());
    }
    base
}

/// The report of a release that may have released slices one by one
/// (#478): the whole-set report (into which the per-slice one was absorbed)
/// or the per-slice report kept beside a retained staging.
fn release_slices(release: &StagingRelease) -> Option<&crate::staging::clean::CleanReport> {
    match release {
        StagingRelease::Released(r, _) => Some(r),
        StagingRelease::Retained { slices, .. } => Some(slices),
        _ => None,
    }
}

/// The lines naming a per-slice release (#478, ADR-0012 item 129), in
/// `stage clean`'s words: per stage set that holds a range, the slices
/// released (each has its copies) and the slices kept, short of copies,
/// which continue its span. Empty when no set holds a range.
fn slice_release_lines(r: &crate::staging::clean::CleanReport) -> Vec<String> {
    use crate::staging::clean::describe_slice_numbers;
    let released = r.slices_released.iter().map(|(id, slices)| {
        format!(
            "  stage set {id}: {} {} released, each now has its copies (the set spans \
             cartridges and is released slice by slice)",
            if slices.len() == 1 { "slice" } else { "slices" },
            describe_slice_numbers(slices)
        )
    });
    let short = r.slices_short.iter().map(|(id, slices)| {
        format!(
            "  stage set {id} kept in part: {} {} {} short of copies and {} its span; \
             `tapectl volume write <LABEL>` onto another cartridge of the same generation writes \
             {}",
            if slices.len() == 1 { "slice" } else { "slices" },
            describe_slice_numbers(slices),
            if slices.len() == 1 { "is" } else { "are" },
            if slices.len() == 1 {
                "continues"
            } else {
                "continue"
            },
            if slices.len() == 1 { "it" } else { "them" }
        )
    });
    released.chain(short).collect()
}

/// The warning for staged files a release could not remove (issue #108):
/// `staging_path` is nulled before the unlink, so no later `stage clean`
/// can find them, and these lines are the operator's only notice.
fn stranded_lines(label: &str, stranded: &[std::path::PathBuf]) -> Vec<String> {
    if stranded.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "warning: volume \"{label}\" is sealed and confirmed and counts as a copy, but {} \
         could NOT be removed and no later `stage clean` can find them. Remove by hand:",
        crate::render::plural(stranded.len() as i64, "staged file", "staged files")
    )];
    lines.extend(stranded.iter().map(|p| format!("  {}", p.display())));
    lines
}

/// The human lines for [`StagingRelease`], printed after the write's own
/// "write completed" line (which the gate greps and stays unchanged): what
/// goes to stdout, and the problems — a failed release, a file that could
/// not be unlinked — that go to stderr, as warnings. A release with no set
/// that holds a range says what it said in 1.6.0, word for word.
pub(crate) fn render_staging_release(
    label: &str,
    release: &StagingRelease,
) -> (Vec<String>, Vec<String>) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    match release {
        StagingRelease::Kept => out.push(
            "staging kept (--keep-staging); `tapectl stage clean` releases it when you want it \
             gone"
                .to_string(),
        ),
        StagingRelease::NothingWritten => {}
        StagingRelease::Retained {
            units,
            slices,
            released,
            cleaned,
            hold,
        } => {
            // ADR-0012 item 217: one block, per unit — the units released,
            // then the units kept, each with why.
            if !released.is_empty() {
                let (sets, bytes) = cleaned
                    .as_ref()
                    .map_or((0, 0), |c| (c.sets_cleaned, c.bytes_freed));
                out.push(format!(
                    "staging released for {} whose copies are met: {} ({}, {} freed)",
                    crate::render::plural(released.len() as i64, "unit", "units"),
                    released.join(", "),
                    crate::render::plural(sets as i64, "stage set", "stage sets"),
                    crate::util::format_bytes_binary(bytes),
                ));
            }
            let flag = if *hold == crate::staging::release::Hold::EveryLocation {
                " (--keep-staging-for-locations)"
            } else {
                ""
            };
            out.push(format!(
                "staging kept{flag} for {} still short of {}; the next copy reuses {} staged \
                 slices:",
                crate::render::plural(units.len() as i64, "unit", "units"),
                if units.len() == 1 {
                    "its policy"
                } else {
                    "their policy"
                },
                if units.len() == 1 { "its" } else { "their" },
            ));
            out.extend(units.iter().map(|p| format!("  {}", p.describe())));
            if let Some(c) = cleaned {
                for (id, labels) in &c.held_by_live_session {
                    out.push(format!(
                        "  stage set {id} kept: a live session is using it on {} {}",
                        if labels.len() == 1 {
                            "volume"
                        } else {
                            "volumes"
                        },
                        labels.join(", ")
                    ));
                }
                for (id, hold) in &c.held_by_pending_rewrite {
                    out.push(format!("  {}", hold.describe(*id)));
                }
                err.extend(stranded_lines(label, &c.stranded));
            }
            out.extend(slice_release_lines(slices));
            err.extend(stranded_lines(label, &slices.stranded));
        }
        StagingRelease::Released(r, _) => {
            if r.sets_cleaned == 0 && r.slices_released.is_empty() {
                out.push("staging: no stage set was eligible for release".to_string());
            } else if r.sets_cleaned == 0 {
                out.push(format!(
                    "staging released in part: {} freed, slice by slice",
                    crate::util::format_bytes_binary(r.bytes_freed),
                ));
            } else if r.slices_short.is_empty() {
                out.push(format!(
                    "staging released: {}, {} freed (every unit written has its policy's \
                     copies)",
                    crate::render::plural(r.sets_cleaned as i64, "stage set", "stage sets"),
                    crate::util::format_bytes_binary(r.bytes_freed),
                ));
            } else {
                out.push(format!(
                    "staging released: {}, {} freed; a unit that spans cartridges keeps the \
                     slices still short of copies",
                    crate::render::plural(r.sets_cleaned as i64, "stage set", "stage sets"),
                    crate::util::format_bytes_binary(r.bytes_freed),
                ));
            }
            for (id, labels) in &r.held_by_live_session {
                out.push(format!(
                    "  stage set {id} kept: a live session is using it on {} {}",
                    if labels.len() == 1 {
                        "volume"
                    } else {
                        "volumes"
                    },
                    labels.join(", ")
                ));
            }
            for (id, hold) in &r.held_by_pending_rewrite {
                out.push(format!("  {}", hold.describe(*id)));
            }
            out.extend(slice_release_lines(r));
            err.extend(stranded_lines(label, &r.stranded));
        }
        StagingRelease::Failed(warning) => {
            out.push("staging NOT released".to_string());
            err.push(warning.clone());
        }
    }
    (out, err)
}

/// Print [`render_staging_release`]'s lines.
pub(crate) fn print_staging_release(label: &str, release: &StagingRelease) {
    let (out, err) = render_staging_release(label, release);
    for line in out {
        println!("{line}");
    }
    for line in err {
        eprintln!("{line}");
    }
}

/// `volume identify`'s drive work, shared with `--loaded`: the no-medium
/// check, the MAM read, the read-only store, and the corroborated File 0
/// read, recorded as the `volume identify` contact it is. One definition so
/// the drive steps (and the guards that count them) stay one.
fn identify_loaded_tape(
    conn: &Connection,
    config: &Config,
    device: &str,
) -> Result<verify::Identified> {
    identify_loaded_tape_read(conn, config, device).map(|(id, _)| id)
}

/// [`identify_loaded_tape`], with the chip serial its MAM read gave (`None`
/// when no backend resolved or the chip did not answer), for `volume
/// identify --json` (ADR-0012 item 220). The same one read, not a second.
fn identify_loaded_tape_read(
    conn: &Connection,
    config: &Config,
    device: &str,
) -> Result<(verify::Identified, Option<String>)> {
    // Issue #166: refuse before the store is opened if this drive cannot
    // read the loaded medium. Proceeds silently with no configured backend
    // (ADR-0010's DR-path leniency).
    let check = ReadCheck::check(conn, config, Operation::VolumeIdentify, device)?;
    let mut drive = check.open(DEFAULT_BLOCK_SIZE)?;
    let chip_serial = drive
        .observed()
        .and_then(|(_, mam)| mam.serial.clone())
        .filter(|s| !s.is_empty());
    let (store, site) = drive.parts();
    // Corroborated (ADR-0012, issue #193) where there is a catalog row to
    // compare against; the bare `volume_identify` stays the DB-less File 0
    // reader the heir path mirrors.
    let id = verify::volume_identify_corroborated(conn, store, site)?;
    Ok((id, chip_serial))
}

/// `volume identify --json` (ADR-0012 item 220): ONE object — what File 0
/// says (`label`, `uuid`, and the text itself as `file0`), what the catalog
/// holds of it (`status`, `condition`, `location`, null when it has no
/// volume of that uuid), the cartridge (the chip serial read now, the
/// catalog's barcode for it, File 0's own identity claim), the `sealed`
/// facts the catalog records, and the `note`/`contradiction` the human form
/// prints on stderr. The tape's own account is never withheld: a
/// contradiction is in the object, and the exit status says it too.
/// The error `volume identify` ends with when the loaded tape contradicts
/// the catalog: exit 2, after the tape's own account was printed.
fn identify_contradiction() -> TapectlError {
    TapectlError::Other(
        "the loaded tape and the catalog disagree (above); the tape's own \
         identity is printed unchanged"
            .to_string(),
    )
}

/// `volume identify --json`'s one document ([`identify_json`]), or, when the
/// tape contradicts the catalog, the contradiction error carrying that
/// document, so `main` prints it once with `error` and `exit_code` beside its
/// keys (ADR-0012 items 212 and 220, finding U2).
fn identify_json_outcome(
    conn: &Connection,
    id: &verify::Identified,
    chip_serial: Option<&str>,
) -> Result<serde_json::Value> {
    let doc = identify_json(conn, id, chip_serial)?;
    match id.contradiction {
        None => Ok(doc),
        Some(_) => Err(TapectlError::with_json(doc, identify_contradiction())),
    }
}

fn identify_json(
    conn: &Connection,
    id: &verify::Identified,
    chip_serial: Option<&str>,
) -> Result<serde_json::Value> {
    use crate::volume::loaded::{locate, Located};
    use rusqlite::OptionalExtension;
    let file0 = crate::volume::binding::file0_facts_from_text(&id.text);
    let volume = match locate(conn, &file0)? {
        Located::Known(v) | Located::UnderAnotherLabel { volume: v, .. } => Some(v),
        Located::NoIdentity | Located::Unknown => None,
    };
    let (status, condition, location, sealed) = match &volume {
        None => (None, None, None, serde_json::Value::Null),
        Some(v) => {
            let (sealed_at, ended_after, location): (Option<String>, Option<i64>, Option<String>) =
                conn.query_row(
                    "SELECT v.sealed_at, v.ended_after, l.name FROM volumes v
                       LEFT JOIN locations l ON l.id = v.location_id
                      WHERE v.id = ?1",
                    [v.volume_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
            let sealed = match sealed_at {
                None => serde_json::Value::Null,
                Some(at) => {
                    let copy = recorded::copy_summary(conn, &v.label)?;
                    serde_json::json!({
                        "sealed_at": crate::render::json_time(&at),
                        "short": ended_after.is_some(),
                        "ended_after": ended_after,
                        "units": copy.units,
                        "slices": copy.slices,
                        "bytes": copy.bytes,
                        "counts_as_copy": crate::policy::coverage::counts_as_copy(conn, &v.label)?,
                    })
                }
            };
            (
                Some(v.status.clone()),
                Some(v.observed_condition.clone()),
                location,
                sealed,
            )
        }
    };
    // The catalog's barcode for the chip in the drive; with no chip serial,
    // the cartridge the catalog has this volume on.
    let barcode: Option<String> = match (chip_serial, &volume) {
        (Some(serial), _) => conn
            .query_row(
                "SELECT barcode FROM cartridges WHERE serial_number = ?1",
                [serial],
                |r| r.get(0),
            )
            .optional()?,
        (None, Some(v)) => conn
            .query_row(
                "SELECT c.barcode FROM cartridge_volumes cv
                   JOIN cartridges c ON c.id = cv.cartridge_id
                  WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
                [v.volume_id],
                |r| r.get(0),
            )
            .optional()?,
        (None, None) => None,
    };
    Ok(serde_json::json!({
        "label": file0.label,
        "uuid": file0.uuid,
        "catalog_label": volume.as_ref().map(|v| v.label.clone()),
        "status": status,
        "condition": condition,
        "location": location,
        "cartridge": {
            "serial": chip_serial,
            "barcode": barcode,
            "file0_serial": file0.media.as_ref().map(|m| m.cartridge_serial.clone()),
            "identity_source": file0
                .media
                .as_ref()
                .and_then(|m| m.cartridge_identity_source.clone()),
        },
        "sealed": sealed,
        "note": id.catalog_note,
        "contradiction": id.contradiction,
        "file0": id.text,
    }))
}

/// What a `--loaded` write command works on.
#[derive(Clone, Copy)]
enum LoadedFor {
    /// `volume write --loaded`: an initialized volume nothing is written to.
    Write,
    /// `volume resume --loaded`: a volume `volume resume` would pick up.
    Resume,
}

/// `--loaded` (issue #435): which volume of this catalog the loaded tape is,
/// and whether it is in the state this command works on. A `volume
/// identify` contact reads File 0; the volume is found by uuid; a state the
/// command does not work on is refused naming it. The label comes back, and
/// the command goes on exactly as if it had been typed — including the
/// write's own File 0 consent check on its own handle, which a tape swapped
/// in since this read fails (ADR-0003).
///
/// This is the one place a write-family command reads the tape before its
/// own contact, and the reason it is a recorded `volume identify` contact
/// rather than a private peek: it is that command, run for this purpose. A
/// tape the catalog contradicts (`Identified::contradiction`) is not chosen.
fn resolve_loaded_for(
    conn: &Connection,
    config: &Config,
    device: &str,
    wants: LoadedFor,
) -> Result<String> {
    use crate::volume::loaded;
    let id = identify_loaded_tape(conn, config, device)?;
    if let Some(why) = id.contradiction {
        return Err(TapectlError::Other(format!(
            "--loaded does not choose a tape the catalog contradicts. {why}"
        )));
    }
    let file0 = crate::volume::binding::file0_facts_from_text(&id.text);
    let volume = loaded::resolve(conn, &file0)?;
    let doing = match wants {
        LoadedFor::Write => {
            loaded::require_writable(conn, &volume)?;
            "writing"
        }
        LoadedFor::Resume => {
            loaded::require_resumable(conn, &volume)?;
            "resuming"
        }
    };
    loaded::announce(doing, &volume);
    Ok(volume.label)
}

/// `volume write --for-location X`'s selection, from the catalog alone
/// (#493, ADR-0012 items 150, 151 and 159): `x` checked (a warehouse is
/// refused, naming deposits, item 157), an explicit `--move-to` that is not
/// X refused, and the staged sets with need at X
/// ([`crate::for_location::staged_sets_for_location`]); none is a refusal
/// naming the staged sets left and why. Returns X, trimmed, with the
/// selection.
fn staged_for_location(
    conn: &Connection,
    config: &Config,
    x: &str,
    move_to: Option<&str>,
) -> Result<(String, crate::for_location::StagedForLocation)> {
    let x = x.trim();
    if let Some(to) = move_to {
        if to.trim() != x {
            return Err(TapectlError::Other(format!(
                "--move-to \"{}\" contradicts --for-location \"{x}\": a tape written for a \
                 location is moved there once it is sealed and confirmed (ADR-0012 items 150 \
                 and 151). Nothing was written.",
                to.trim()
            )));
        }
    }
    let staged = crate::for_location::staged_sets_for_location(conn, config, x)?;
    if staged.for_location.is_empty() {
        let left = if staged.not_for_location.is_empty() {
            "nothing is staged".to_string()
        } else {
            format!(
                "staged, but not for {x}: {}",
                not_for_location_list(&staged.not_for_location)
            )
        };
        return Err(TapectlError::Other(format!(
            "volume write --for-location {x}: no staged set has need at {x} ({left}). Nothing \
             was written and the drive was not touched. Stage what {x} needs with `tapectl \
             stage for-location {x} --volume <LABEL>`."
        )));
    }
    Ok((x.to_string(), staged))
}

/// `"a" v1 (no need at offsite), "b" v2 (...)`.
fn not_for_location_list(not: &[crate::for_location::NotForLocation]) -> String {
    not.iter()
        .map(|n| format!("\"{}\" v{} ({})", n.set.unit, n.set.version, n.why))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The staged sets a write for `x` leaves staged, named ("not for X"), or
/// `None` when it takes every staged set.
fn not_for_location_line(
    x: &str,
    staged: &crate::for_location::StagedForLocation,
) -> Option<String> {
    (!staged.not_for_location.is_empty()).then(|| {
        format!(
            "volume write --for-location {x}: {} not for {x} stay staged: {}",
            crate::render::plural(
                staged.not_for_location.len() as i64,
                "staged set",
                "staged sets"
            ),
            not_for_location_list(&staged.not_for_location)
        )
    })
}

/// `volume write --json` with `--for-location`'s additive keys (#493):
/// `for_location` (null without the flag) and `not_for_location`, the
/// staged sets left staged with why (empty without it).
fn for_location_json(
    mut base: serde_json::Value,
    for_x: Option<&(String, crate::for_location::StagedForLocation)>,
) -> serde_json::Value {
    let (x, not): (Option<&str>, Vec<serde_json::Value>) = match for_x {
        Some((x, staged)) => (
            Some(x.as_str()),
            staged
                .not_for_location
                .iter()
                .map(|n| {
                    serde_json::json!({
                        "unit": n.set.unit,
                        "version": n.set.version,
                        "stage_set_id": n.set.stage_set_id,
                        "why": n.why,
                    })
                })
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    if let Some(obj) = base.as_object_mut() {
        obj.insert("for_location".into(), x.into());
        obj.insert("not_for_location".into(), not.into());
    }
    base
}

/// Refuse a `--move-to` the real move would refuse for its DESTINATION,
/// before the tape is touched: a mistyped location found after hours of
/// writing is a warning about a copy that is already done, and one found
/// first costs nothing. Only the two facts about the destination are asked
/// (it exists; it is not a warehouse, which no physical cartridge can be
/// moved into); the mover itself, through [`post_seal::follow`], still decides the
/// move and reports whatever else it finds as a warning.
pub(crate) fn check_move_destination(conn: &Connection, location: &str) -> Result<()> {
    let name = location.trim();
    let (_, kind) = crate::location::find(conn, name).map_err(|e| match e {
        TapectlError::Other(refusal) => {
            TapectlError::Other(format!("--move-to {refusal}. Nothing was written."))
        }
        other => other,
    })?;
    if kind == "warehouse" {
        return Err(TapectlError::Other(format!(
            "--move-to \"{name}\" is a warehouse location, and a physical cartridge cannot be \
             moved into one. Nothing was written."
        )));
    }
    Ok(())
}

/// The human lines for [`MoveAfterWrite`], printed after the staging lines
/// so a warning — which carries the command that finishes the step — is the
/// last thing on the screen. The moved lines are `volume move`'s own.
pub(crate) fn print_move_after_write(label: &str, moved: &MoveAfterWrite) {
    match moved {
        MoveAfterWrite::NotAsked => {}
        MoveAfterWrite::Moved { to, outcome } if outcome.already_there => {
            println!(
                "volume \"{label}\" is already at \"{}\": nothing changed",
                to.trim()
            );
        }
        MoveAfterWrite::Moved { to, outcome } => {
            println!("volume \"{label}\" moved to \"{to}\"");
            if let Some(barcode) = &outcome.cartridge {
                println!("  cartridge \"{barcode}\" moved with it");
                let others: Vec<&str> = outcome
                    .volumes
                    .iter()
                    .filter(|l| l.as_str() != label)
                    .map(|l| l.as_str())
                    .collect();
                if !others.is_empty() {
                    println!(
                        "  {} on that cartridge moved too: {}",
                        crate::render::plural(others.len() as i64, "other volume", "other volumes"),
                        others.join(", ")
                    );
                }
            }
        }
        MoveAfterWrite::Failed { to, warning } => {
            println!("volume \"{label}\" NOT moved to \"{to}\"");
            eprintln!("{warning}");
        }
    }
}

/// The two library calls of a `volume write` that touch the drive, as a
/// seam: the arm's own logic — what runs after what, and what does not run
/// when a step stops — is then testable with no tape, as the write path's
/// own store adapter (`WriteDrive::over`) does for the library. Production is
/// [`DriveWriteSteps`].
trait WriteSteps {
    /// What the write refuses from the catalog and the disk alone, asked
    /// before `--init` initialises anything (issue #445).
    fn preflight(&self, label: &str) -> Result<()>;
    /// `volume init <label>`; returns the new volume's id and the decision
    /// about the medium that went onto its row (issue #482).
    fn init(&self, label: &str, force: bool) -> Result<Initialized>;
    /// `volume write <label>`; `Ok` only when sealed and confirmed.
    fn write(&self, label: &str, force: bool) -> Result<()>;
}

/// [`WriteSteps`] on the real drive.
struct DriveWriteSteps<'a> {
    conn: &'a Connection,
    paths: &'a TapectlPaths,
    config: &'a Config,
    device: &'a str,
    /// The write's flags, `force` false: [`WriteSteps::init`] and
    /// [`WriteSteps::write`] each set it per call.
    flags: write::WriteFlags,
    /// The staged sets the write takes: every one, or with `--for-location`
    /// those with need there (#493).
    scope: write::StagedScope,
    /// Where the tape is moved once it is sealed and confirmed: X for
    /// `--for-location X`, Y for `--move-to Y`, `None` for neither. The
    /// write's shared-place warning judges it (#493, ADR-0012 2026-10-07
    /// item 26); with `--init` too, since the write half is this one.
    moved_to: Option<String>,
    /// `--for-location X`'s X, for the session's write intent (ADR-0012
    /// item 215): `volume resume` keeps the move it asked for.
    for_location: Option<String>,
    /// What staging keeps once sealed and confirmed, for the session's
    /// write intent: the release itself is [`write_and_follow`]'s.
    keep: StagingKeep,
    /// `--barcode`, for the init `--init` runs (ADR-0012 item 219).
    barcode: Option<String>,
}

impl WriteSteps for DriveWriteSteps<'_> {
    fn preflight(&self, label: &str) -> Result<()> {
        write::write_catalog_preflight_in(
            self.conn,
            self.config,
            label,
            self.flags.allow_missing_escrow,
            &self.scope,
        )
    }

    fn init(&self, label: &str, force: bool) -> Result<Initialized> {
        write::volume_init(
            self.conn,
            self.config,
            write::InitRequest {
                label,
                flags: write::WriteFlags {
                    force,
                    ..self.flags
                },
                generation: None,
                cartridge: write::CartridgeNaming {
                    cartridge: None,
                    barcode: self.barcode.as_deref(),
                },
            },
            write::WriteDrive::device(self.device, DEFAULT_BLOCK_SIZE),
        )
    }

    fn write(&self, label: &str, force: bool) -> Result<()> {
        write::volume_write(
            self.conn,
            self.paths,
            self.config,
            write::WriteRequest {
                label,
                flags: write::WriteFlags {
                    force,
                    ..self.flags
                },
                scope: write::WriteScope {
                    staged: self.scope.clone(),
                    moved_to: self.moved_to.clone(),
                    for_location: self.for_location.clone(),
                    keep_staging: self.keep == StagingKeep::All,
                    keep_staging_for_locations: self.keep == StagingKeep::UntilEveryLocation,
                },
            },
            write::WriteDrive::device(self.device, DEFAULT_BLOCK_SIZE),
        )
    }
}

/// What the operator asked of one `volume write`.
struct WriteRequest<'a> {
    label: &'a str,
    /// The label came from the loaded tape (`--loaded`), not the command line.
    loaded: bool,
    init: bool,
    force: bool,
    move_to: Option<&'a str>,
    keep_staging: StagingKeep,
    /// `--json`: a write that fails after `--init` initialised the volume
    /// says so on stdout ([`left_initialized_json`]).
    json_output: bool,
    /// What this write asks for besides its label, as `volume write` takes
    /// it (`--full-confirm`, `--move-to X`, …; `session::WriteIntent::flags`):
    /// the next command after a stop names the write again with them (#544,
    /// ADR-0012 items 218 and 249).
    flags: Vec<String>,
}

/// What `volume init` prints (issue #482): the volume line it always
/// printed, then one line naming the medium it decided on and what decided
/// it, so an LTO-5 cartridge in an LTO-6 drive is seen to have been taken as
/// LTO-5 at init, not discovered later in `volume info`.
fn init_text(label: &str, init: &Initialized) -> String {
    format!(
        "volume \"{label}\" initialized (id={})\n{}",
        init.volume_id,
        init.medium.operator_line()
    )
}

/// `volume init --json`: the keys it always had, plus the additive `medium`
/// object (issue #482) -- the same facts as [`init_text`]'s second line, raw.
fn init_json(label: &str, init: &Initialized) -> serde_json::Value {
    serde_json::json!({
        "volume_id": init.volume_id,
        "label": label,
        "status": "initialized",
        "medium": init.medium.to_json(),
    })
}

/// What one `volume write` did, once the volume was sealed and confirmed.
#[derive(Debug)]
struct WriteDone {
    /// The volume was chosen from the loaded tape (`--loaded`).
    loaded: bool,
    /// The volume `--init` created and the medium it decided on, when it ran.
    initialized: Option<Initialized>,
    /// How the tape ended (#420): a short seal's `ended_after` and the units
    /// it cut, read from the catalog once the write returned `Ok`.
    ending: recorded::RecordedEnding,
    release: StagingRelease,
    moved: MoveAfterWrite,
    /// What the volume holds, for the summary after `write completed`
    /// (ADR-0012 item 216); `None` when the catalog could not say.
    summary: Option<recorded::CopySummary>,
    /// What the units the write was for still need, for the next command
    /// it ends with (item 216); `None` when the catalog could not say.
    next: Option<crate::policy::coverage::NextCopy>,
}

/// `volume write`, with its optional `--init` before and `--move-to` after
/// (issue #438, ADR-0012 2026-10-15 item 59).
///
/// Strictly in order, each step behind the previous one's `?`: with `--init`
/// the write's catalog-only pre-flight (issue #445), the init, the write, and
/// only once the write returned `Ok` — sealed AND confirmed; every other
/// outcome left through that `?` — the two post-write steps. A pre-flight
/// or an init that refuses returns before the write is attempted, so nothing
/// is written and the error exits by the write family's table (an
/// unclassified error: 2, or 75 for a busy catalog).
///
/// The pre-flight is what `volume write` would refuse from the catalog and
/// the disk alone — nothing staged, a staged slice missing, a tenant with no
/// key — asked before the cartridge is initialised, so such a refusal leaves
/// the tape untouched and no volume row. What only the contact can raise (the
/// quiet-host question, the capacity gate, a File 0 that changed since the
/// init) still comes after the init, and a write that refuses there exits by
/// the write family's table as it always did — 2 for a refusal before the
/// tape moved — though the volume IS initialised. Exit 2 does not say so;
/// the stderr line and `--json`'s `initialized: true`
/// ([`left_initialized_json`]) do, and are the contract for a script.
///
/// `--force` goes to the init only. The write that follows is never forced:
/// the init has just written File 0, so a force there could only matter if
/// the cartridge had been swapped in between, and that is exactly the case
/// the write's own File 0 check exists to refuse.
///
/// The move runs before the staging release ([`post_seal::follow`] owns
/// that order, for every caller): under
/// `--keep-staging-for-locations` the release waits for each unit's
/// per-location targets, and a tape written for a place counts there only
/// once it has been moved there (item 150), so judged before the move the
/// unit would read short at the very place this command sends it; and the
/// next command (item 216) judges the tape where it sits. A move that fails
/// leaves the tape where it was, and the release then judges it there: the
/// stricter answer. The printing keeps
/// the release lines before the move's, so the move's warning, which
/// carries the command that finishes it, comes last but for the next
/// command.
fn write_and_follow(
    conn: &Connection,
    config: &Config,
    steps: &dyn WriteSteps,
    req: &WriteRequest<'_>,
) -> Result<WriteDone> {
    let initialized = if req.init {
        // Issue #445: before the cartridge is touched.
        steps.preflight(req.label)?;
        let init = steps.init(req.label, req.force)?;
        // stderr, so `--json` keeps stdout to the one document. The write
        // below may stop; the operator is told what stands. How to go on is
        // said once, when it stops, chosen by the state it stopped in
        // ([`left_initialized_line`], ADR-0012 item 220): naming both ways
        // here was a second hint beside it.
        eprintln!(
            "volume \"{0}\" initialized (id={1}); writing it now. If the write does not \
             complete the volume stays initialized, and what to run next is said when it stops.",
            req.label, init.volume_id
        );
        // What the init decided about the medium (issue #482), where the
        // operator can see it before the hours of writing it commits them to.
        eprintln!("{}", init.medium.operator_line());
        Some(init)
    } else {
        None
    };
    let written = steps.write(req.label, req.force && !req.init);
    // #544: with no session left open, the hint names the write again with
    // this write's own flags (ADR-0012 items 218 and 249).
    let written =
        written.map_err(|e| crate::error::with_stopped_write_hint(e, conn, req.label, &req.flags));
    // Issue #445: a write that fails leaves the volume this command
    // initialised initialised, and says so before the error is printed.
    // Under `--json` the volume's document rides the error (one document on
    // stdout, `TapectlError::with_json`), never a second print.
    let written = match (written, &initialized) {
        (Err(e), Some(init)) => match report_left_initialized(conn, req, init, &e) {
            Some(doc) => Err(TapectlError::with_json(doc, e)),
            None => Err(e),
        },
        (written, _) => written,
    };
    written?;
    // Reached only when the write above returned `Ok` — sealed AND
    // confirmed. Issues #440 and #438. #420: how the tape ended, before the
    // release (which changes no `writes` row) and the move. A catalog that
    // cannot answer is an empty answer, never a failed write: the copy
    // stands (ADR-0012 2026-10-07 item 33).
    let ending = recorded::recorded_ending(conn, req.label).unwrap_or_default();
    // The move as asked (X under `--for-location X`, else `--move-to` as
    // typed), then the release: post_seal's order.
    let post_seal::Followed { moved, release } = post_seal::follow(
        conn,
        config,
        req.label,
        AfterSeal {
            move_to: req.move_to,
            keep: req.keep_staging,
        },
    );
    // ADR-0012 item 216: the summary and the next command, read after the
    // move and the release so the next command judges the tape where it
    // now sits. Best-effort: the copy stands whatever these read.
    let summary = recorded::copy_summary(conn, req.label).ok();
    let next = next_copy_after(conn, config, req.label);
    Ok(WriteDone {
        loaded: req.loaded,
        initialized,
        ending,
        release,
        moved,
        summary,
        next,
    })
}

/// What the units a write of `label` was for still need
/// ([`crate::policy::coverage::next_copy`] over
/// [`recorded::units_planned_onto`], the cut ones included): the next command a
/// copy ends with (ADR-0012 item 216). `None` when the catalog could not
/// say: the copy stands, and nothing is printed for it.
pub(crate) fn next_copy_after(
    conn: &Connection,
    config: &Config,
    label: &str,
) -> Option<crate::policy::coverage::NextCopy> {
    recorded::units_planned_onto(conn, label)
        .and_then(|ids| crate::policy::coverage::next_copy(conn, config, &ids))
        .ok()
}

/// The next copy's command (ADR-0012 item 216): a new cartridge, initialised,
/// written, read back in full and moved to the place policy is still short
/// of, or `<location>` when only a copy floor is short and no policy names
/// one. `None` when every unit is covered.
pub(crate) fn next_copy_command(next: &crate::policy::coverage::NextCopy) -> Option<String> {
    match next {
        crate::policy::coverage::NextCopy::Covered => None,
        crate::policy::coverage::NextCopy::Owed { location } => Some(format!(
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to {}",
            location
                .as_deref()
                .map(crate::unit::shell_word)
                .unwrap_or_else(|| "<location>".to_string())
        )),
    }
}

/// The line a copy ends with (ADR-0012 item 216): the next command, or that
/// there is nothing to do.
pub(crate) fn next_copy_line(next: &crate::policy::coverage::NextCopy) -> String {
    match next_copy_command(next) {
        Some(command) => format!("next: {command}"),
        None => "next: nothing to do; every unit written has its policy's copies".to_string(),
    }
}

/// What `volume write --init --json` prints on stdout when its write half
/// failed after the init half had initialised the volume (issue #445): the
/// exit code is the write's, and a refusal before the tape moved exits 2,
/// the code that elsewhere means "the medium untouched". `initialized` is
/// the key the success document already has; `volume_status` is what the
/// catalog holds now.
pub(crate) fn left_initialized_json(
    label: &str,
    init: &Initialized,
    error: &TapectlError,
) -> serde_json::Value {
    serde_json::json!({
        "label": label,
        "status": "failed",
        "initialized": true,
        "volume_id": init.volume_id,
        "volume_status": "initialized",
        "medium": init.medium.to_json(),
        "error": error.to_string(),
    })
}

/// A write that failed after `--init` initialised the volume: say so, on
/// stderr, and with `--json` on stdout (issue #445). The pre-write line told
/// the operator the volume would stay initialised; this one is the verdict,
/// printed after the write stopped and before the error itself
/// ([`left_initialized_line`]).
fn report_left_initialized(
    conn: &Connection,
    req: &WriteRequest<'_>,
    init: &Initialized,
    error: &TapectlError,
) -> Option<serde_json::Value> {
    eprintln!(
        "{}",
        left_initialized_line(conn, req.label, init.volume_id, &req.flags)
    );
    req.json_output
        .then(|| left_initialized_json(req.label, init, error))
}

/// [`report_left_initialized`]'s line: the volume stays initialised, and —
/// only when the error that follows does not — the next command, chosen by
/// what the catalog records of the volume now (ADR-0012 item 220), so the
/// two never disagree. With no session open (nothing was planned, or the
/// session aborted before its seal), `volume write` without `--init` (which
/// would be refused: the volume exists). A session left open is the error's
/// to name: its `volume resume` says what it will do. Anything else, the
/// error names its own way on.
pub(crate) fn left_initialized_line(
    conn: &Connection,
    label: &str,
    volume_id: i64,
    flags: &[String],
) -> String {
    let fact = format!(
        "volume \"{label}\" was initialized by this command (id={volume_id}) and stays \
         initialized, whatever the write that followed did: its exit code describes the write, \
         not the init."
    );
    let with = |words: &str| {
        let mut command = format!("tapectl volume write {words}");
        for flag in flags {
            command.push(' ');
            command.push_str(flag);
        }
        command
    };
    match write::stopped_write(conn, label) {
        // #544 part 4: the medium's end. Written again, the volume plans
        // the same files from the start of the same cartridge and meets the
        // same end; the units it was to write are still staged, for another.
        Ok(write::StoppedWrite::NothingOpen)
            if write::aborted_at_the_medium_end(conn, volume_id) =>
        {
            format!(
                "{fact} The write met the end of the medium before it could seal, so this \
                 cartridge cannot take it: written again, \"{label}\" would plan the same files \
                 and meet the same end. The units it was to write are still staged. Next: load \
                 another cartridge and run `{}`.",
                with("<NEW-LABEL> --init")
            )
        }
        // #544 part 1 (ADR-0012 items 218 and 249): the write again, with
        // what this one was given.
        Ok(write::StoppedWrite::NothingOpen) => format!(
            "{fact} Next: `{}` (without --init, which would be refused: the volume exists).",
            with(label)
        ),
        _ => format!("{fact} The error says what to run next."),
    }
}

/// `volume write --json`: the keys it always had, plus the staging release's
/// (issue #440) and — all additive — `initialized`, `moved_to`,
/// `move_warning`, `moved_cartridge` and `volumes_moved` (issue #438), and
/// `loaded` (issue #435). Always
/// present, so a scripted consumer never branches on whether a key exists:
/// `moved_to` and `move_warning` are null unless `--move-to` moved or failed.
fn write_done_json(label: &str, done: &WriteDone) -> serde_json::Value {
    let mut base = staging_release_json(
        serde_json::json!({
            "label": label,
            "status": "completed",
            "initialized": done.initialized.is_some(),
            // Null without `--init`, like `moved_to` without `--move-to`
            // (issue #482): what the init decided about the medium.
            "medium": done.initialized.as_ref().map(|i| i.medium.to_json()),
            "loaded": done.loaded,
            // #420, additive: how the tape ended. `"full"`, or `"short"`
            // with the `ended_after` its seal states.
            "ending": done.ending.kind(),
            "ended_after": done.ending.ended_after,
            // #478, additive: the units this tape holds as a range with
            // their slice runs, the staged units it did not take (planned
            // and not written, or left for the next tape: they stay staged
            // and wait for it), and the tapes that make up each whole copy
            // across tapes a range here completes (ADR-0012 items 134 and
            // 288).
            "range_units": done.ending.range_units,
            "deferred_units": done.ending.deferred_units,
            "keep_together": done.ending.keep_together,
            // ADR-0012 item 216, additive: what the volume holds (units,
            // slices, bytes, and the readback that passed, "full" or
            // "quick"), and the next copy's command (null when every unit
            // written is covered). Null when the catalog could not say.
            "summary": done.summary,
            "next_command": done.next.as_ref().and_then(next_copy_command),
        }),
        &done.release,
    );
    insert_move_json(&mut base, &done.moved);
    base
}

/// The keys that say how a tape ended, as `volume write --json` has them
/// (#420, #478): `ending`, `ended_after`, `range_units`, `deferred_units`
/// and `keep_together`. `volume resume --json` and `collection run --json`
/// carry the same (review 16 WP-9).
pub(crate) fn insert_ending_json(base: &mut serde_json::Value, ending: &recorded::RecordedEnding) {
    if let Some(obj) = base.as_object_mut() {
        obj.insert("ending".into(), ending.kind().into());
        obj.insert("ended_after".into(), ending.ended_after.into());
        obj.insert(
            "range_units".into(),
            serde_json::to_value(&ending.range_units).unwrap_or_default(),
        );
        obj.insert(
            "deferred_units".into(),
            serde_json::to_value(&ending.deferred_units).unwrap_or_default(),
        );
        obj.insert(
            "keep_together".into(),
            serde_json::to_value(&ending.keep_together).unwrap_or_default(),
        );
    }
}

/// The move keys `volume write --json` and `volume resume --json` share:
/// `moved_to`, `move_warning`, `moved_cartridge` and `volumes_moved`, null
/// or empty unless a move was asked for.
pub(crate) fn insert_move_json(base: &mut serde_json::Value, moved: &MoveAfterWrite) {
    let (moved_to, warning, cartridge, volumes): (
        Option<&str>,
        Option<&str>,
        Option<&str>,
        Vec<&str>,
    ) = match moved {
        MoveAfterWrite::NotAsked => (None, None, None, Vec::new()),
        MoveAfterWrite::Moved { to, outcome } => (
            Some(to.as_str()),
            None,
            outcome.cartridge.as_deref(),
            outcome.volumes.iter().map(String::as_str).collect(),
        ),
        MoveAfterWrite::Failed { warning, .. } => (None, Some(warning.as_str()), None, Vec::new()),
    };
    if let Some(obj) = base.as_object_mut() {
        obj.insert("moved_to".into(), moved_to.into());
        obj.insert("move_warning".into(), warning.into());
        obj.insert("moved_cartridge".into(), cartridge.into());
        obj.insert("volumes_moved".into(), volumes.into());
    }
}

/// What one `volume resume` did once the volume was sealed and confirmed.
#[derive(Debug)]
pub(crate) struct ResumeDone {
    /// What followed the seal: the resume's flags with what the interrupted
    /// write recorded (ADR-0012 item 215).
    pub(crate) post_seal: write::PostSeal,
    /// How the tape ended, as [`WriteDone`] has it (review 16 WP-9): read
    /// from the catalog before the release.
    pub(crate) ending: recorded::RecordedEnding,
    pub(crate) release: StagingRelease,
    pub(crate) moved: MoveAfterWrite,
    /// What the volume holds, and what its units still need, as
    /// [`WriteDone`] has them; `None` when the catalog could not say.
    pub(crate) summary: Option<recorded::CopySummary>,
    pub(crate) next: Option<crate::policy::coverage::NextCopy>,
}

/// What follows a resume that returned `Ok` — sealed and confirmed: the
/// move, then the staging release, by [`post_seal::follow`] exactly as
/// [`write_and_follow`] does them after a write (the release judges the tape
/// where it now sits), from what the resume decided to keep
/// ([`write::PostSeal`]). Neither step can fail the resume: the copy stands.
pub(crate) fn follow_resume(
    conn: &Connection,
    config: &Config,
    label: &str,
    post_seal: write::PostSeal,
) -> ResumeDone {
    // As `write_and_follow`: the ending before the release, the summary and
    // the next copy after the move. A catalog that cannot answer is an empty
    // answer, never a failed resume: the copy stands.
    let ending = recorded::recorded_ending(conn, label).unwrap_or_default();
    let post_seal::Followed { moved, release } =
        post_seal::follow(conn, config, label, AfterSeal::from(&post_seal));
    let summary = recorded::copy_summary(conn, label).ok();
    let next = next_copy_after(conn, config, label);
    ResumeDone {
        post_seal,
        ending,
        release,
        moved,
        summary,
        next,
    }
}

/// `volume resume --json`: the keys it always had, plus — additive — the
/// move keys `volume write --json` has and `kept_from_write`, the flags of
/// the interrupted write the resume kept (ADR-0012 item 215), as one string,
/// or null when it kept none. Review 16 WP-9, additive: how the tape ended
/// ([`insert_ending_json`]), `summary` and `next_command`, each as `volume
/// write --json` has it, so a script that resumed a write reads a short seal
/// the way it reads one after a write.
pub(crate) fn resume_done_json(label: &str, loaded: bool, done: &ResumeDone) -> serde_json::Value {
    let mut base = staging_release_json(
        serde_json::json!({
            "label": label,
            "status": "completed",
            "resumed": true,
            "loaded": loaded,
            "kept_from_write": done.post_seal.kept_flags(),
            "summary": done.summary,
            "next_command": done.next.as_ref().and_then(next_copy_command),
        }),
        &done.release,
    );
    insert_ending_json(&mut base, &done.ending);
    insert_move_json(&mut base, &done.moved);
    base
}

/// Run a volume subcommand. Returns the process exit code (issue #45/H10),
/// mirroring the `audit` convention (`src/cli/audit.rs`): 0=clean,
/// 1=warning, 2=violation. Every arm but `Verify` has no exit-code
/// semantics of its own and returns `EXIT_SUCCESS`; the caller (`main.rs`)
/// decides whether to actually call `std::process::exit`, exactly as it
/// does for `audit`.
pub fn run(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    command: &VolumeCommands,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        yes,
    } = globals;
    let mut exit_code = crate::error::EXIT_SUCCESS;
    match command {
        VolumeCommands::Init {
            label,
            device,
            force,
            generation,
            cartridge,
            barcode,
        } => {
            // Issue #241: a meaningful preview would have to open the
            // drive and read the MAM/density register to detect the
            // medium (ADR-0010) — most of the write path with none of its
            // safety. Checked before `write_device` so the refusal is not
            // itself a side effect.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume init",
                    "a real preview would have to open the drive and detect the loaded \
                     medium's generation (ADR-0010) to know what would be written.",
                ));
            }
            let device = write_device(config, device.as_deref())?;
            let init = write::volume_init(
                conn,
                config,
                write::InitRequest {
                    label,
                    flags: write::WriteFlags {
                        force: *force,
                        allow_missing_escrow: false,
                        prewrite_hash: false,
                        full_confirm: false,
                        assume_yes: false,
                    },
                    generation: generation.as_deref(),
                    cartridge: write::CartridgeNaming {
                        cartridge: cartridge.as_deref(),
                        barcode: barcode.as_deref(),
                    },
                },
                write::WriteDrive::device(&device, DEFAULT_BLOCK_SIZE),
            )?;
            if json_output {
                crate::render::print_json(&init_json(label, &init));
            } else {
                println!("{}", init_text(label, &init));
            }
        }

        VolumeCommands::Write {
            label,
            loaded,
            device,
            force,
            init,
            barcode,
            move_to,
            allow_missing_escrow,
            prewrite_hash,
            fill_ceiling,
            full_confirm,
            keep_staging,
            for_location,
            keep_staging_for_locations,
        } => {
            // Issue #241: a real preview would have to open the drive and
            // re-derive the whole layout (session build/validate/plan) —
            // most of the write path with none of its safety. Checked
            // before `write_device` so the refusal is not itself a side
            // effect. `volume plan` gives an estimate with no drive needed.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume write",
                    "a real preview would have to open the drive and re-derive the layout \
                     session (build/validate/plan) to know what would be written. \
                     `volume plan` estimates tapes needed with no drive required.",
                ));
            }
            // Issue #488: what the write-shaping knobs are, said before
            // anything else the write does — a `research` build's banner, or
            // in any other build one warning per `TAPECTL_EXP_*` variable it
            // ignores (nothing when none is set). Once per process on stderr
            // and once per session log: the write pool's own call adds
            // nothing after it.
            crate::research::announce();
            // #493 (ADR-0012 items 150 and 151): `--for-location X` writes
            // only the staged sets with need at X and moves the tape to X,
            // so a different `--move-to` contradicts it. Both are decided
            // from the catalog, before the tape is touched.
            let for_x = match for_location {
                Some(x) => Some(staged_for_location(conn, config, x, move_to.as_deref())?),
                None => None,
            };
            let move_to: Option<String> = match &for_x {
                Some((x, _)) => Some(x.clone()),
                None => move_to.clone(),
            };
            // Issue #438: a mistyped `--move-to` is refused before the tape
            // is touched, not found after the copy is done.
            if let Some(to) = &move_to {
                check_move_destination(conn, to)?;
            }
            let device = write_device(config, device.as_deref())?;
            // Issue #435: `--loaded` names the volume from the loaded tape's
            // File 0 — resolved here, before the write's own contact, and
            // refused unless the volume is one a write works on. `label` is
            // then the volume it chose, and the write goes on as typed.
            let from_loaded;
            let label: &str = match (label.as_deref(), *loaded) {
                (Some(label), false) => label,
                (None, true) => {
                    from_loaded = resolve_loaded_for(conn, config, &device, LoadedFor::Write)?;
                    &from_loaded
                }
                _ => {
                    return Err(TapectlError::Other(
                        "volume write takes a label or --loaded, not both and not neither".into(),
                    ))
                }
            };
            // Issue #391: `--fill-ceiling` for this write only.
            let config = &config.with_fill_ceiling(*fill_ceiling);
            let for_x_sets: Option<Vec<i64>> =
                for_x.as_ref().map(|(_, staged)| staged.stage_set_ids());
            if let Some((x, staged)) = &for_x {
                if let Some(line) = not_for_location_line(x, staged) {
                    eprintln!("{line}");
                }
            }
            let keep = if *keep_staging {
                StagingKeep::All
            } else if *keep_staging_for_locations {
                StagingKeep::UntilEveryLocation
            } else {
                StagingKeep::Release
            };
            let steps = DriveWriteSteps {
                conn,
                paths,
                config,
                device: &device,
                flags: write::WriteFlags {
                    force: false,
                    allow_missing_escrow: *allow_missing_escrow,
                    prewrite_hash: *prewrite_hash,
                    full_confirm: *full_confirm,
                    assume_yes: yes,
                },
                scope: match for_x_sets {
                    Some(ids) => write::StagedScope::ForLocation(ids),
                    None => write::StagedScope::Every,
                },
                // `move_to` is X under `--for-location X` (decided above).
                moved_to: move_to.as_deref().map(|to| to.trim().to_string()),
                for_location: for_x.as_ref().map(|(x, _)| x.clone()),
                keep,
                barcode: barcode.clone(),
            };
            let done = write_and_follow(
                conn,
                config,
                &steps,
                &WriteRequest {
                    label,
                    loaded: *loaded,
                    init: *init,
                    force: *force,
                    move_to: move_to.as_deref(),
                    keep_staging: keep,
                    json_output,
                    flags: crate::volume::session::WriteIntent {
                        full_confirm: *full_confirm,
                        move_to: steps.moved_to.clone(),
                        for_location: steps.for_location.clone(),
                        keep_staging: keep == StagingKeep::All,
                        keep_staging_for_locations: keep == StagingKeep::UntilEveryLocation,
                        allow_missing_escrow: *allow_missing_escrow,
                    }
                    .flags(),
                },
            )?;
            if json_output {
                crate::render::print_json(&for_location_json(
                    write_done_json(label, &done),
                    for_x.as_ref(),
                ));
            } else {
                // `write completed` word for word: the gate and fr414 route
                // on it. Then item 216's summary, the release and the move,
                // and the next command last.
                println!("volume \"{label}\" write completed");
                if let Some(summary) = &done.summary {
                    println!("{}", summary.line());
                }
                print_staging_release(label, &done.release);
                print_move_after_write(label, &done.moved);
                if let Some(next) = &done.next {
                    println!("{}", next_copy_line(next));
                }
            }
        }

        VolumeCommands::Resume {
            label,
            loaded,
            device,
            prewrite_hash,
            full_confirm,
            keep_staging,
            move_to,
        } => {
            // Issue #241: same reasoning as `volume write` — resuming
            // reopens the drive and revalidates the frozen staging files
            // against it before anything is known about what remains to
            // write.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume resume",
                    "a real preview would have to open the drive and revalidate the \
                     interrupted session's staged slices against it.",
                ));
            }
            // As for `volume write --move-to` (issue #438): a mistyped
            // location is refused before the drive is touched. A move the
            // interrupted write recorded is not checked here: a place
            // removed since is the move's warning once the copy stands.
            if let Some(to) = move_to {
                check_move_destination(conn, to)?;
            }
            let device = write_device(config, device.as_deref())?;
            // Issue #435: as for `volume write`, `--loaded` takes the
            // volume's name from the loaded tape's File 0, refusing unless
            // the volume is one `volume resume` would pick up.
            let from_loaded;
            let label: &str = match (label.as_deref(), *loaded) {
                (Some(label), false) => label,
                (None, true) => {
                    from_loaded = resolve_loaded_for(conn, config, &device, LoadedFor::Resume)?;
                    &from_loaded
                }
                _ => {
                    return Err(TapectlError::Other(
                        "volume resume takes a label or --loaded, not both and not neither".into(),
                    ))
                }
            };
            let post_seal = write::volume_resume(
                conn,
                paths,
                config,
                write::ResumeRequest {
                    label,
                    flags: write::WriteFlags {
                        force: false,
                        allow_missing_escrow: false,
                        prewrite_hash: *prewrite_hash,
                        full_confirm: *full_confirm,
                        // The global `--yes`: the quiet-host question, as
                        // `volume write` asks it (ADR-0012 item 346).
                        assume_yes: yes,
                    },
                    move_to: move_to.clone(),
                    keep_staging: *keep_staging,
                },
                write::WriteDrive::device(&device, DEFAULT_BLOCK_SIZE),
            )?;
            // As for `volume write`: only an `Ok` resume (sealed and
            // confirmed, whichever of its three routes) gets here. Issue #440.
            let done = follow_resume(conn, config, label, post_seal);
            if json_output {
                crate::render::print_json(&resume_done_json(label, *loaded, &done));
            } else {
                println!("volume \"{label}\" write resumed and completed");
                print_staging_release(label, &done.release);
                print_move_after_write(label, &done.moved);
                // The release block no longer names the next copy itself
                // (ADR-0012 item 216): the one next command, as after a write.
                if let Some(next) = next_copy_after(conn, config, label) {
                    println!("{}", next_copy_line(&next));
                }
            }
        }

        // `yes` here is `run`'s GLOBAL parameter -- `Abort` no longer
        // declares a local one (issue #240).
        //
        // The removed field was not a bug in itself: it shared clap's arg id
        // with the global, and `global = true` unifies matches by id, so
        // `--yes` typed in either position set both and `*yes` alone was
        // correct (that was issue #237, closed as not-reproducible after
        // testing the binary rather than reading the source). What it could
        // not share was the global's `short`, so `-y` was accepted before the
        // subcommand and rejected after it.
        //
        // Do NOT reintroduce a local field "for clarity". The sibling arms
        // `CompactFinish`/`Compact` do `*force || yes`, and that OR is
        // load-bearing there only because `force` is a genuinely different
        // arg id -- a resemblance that has already produced one false issue.
        VolumeCommands::Abort { label } => {
            // Issue #241: `volume_abort` (src/volume/write.rs) is outside
            // this fix's file scope, and its own ADR-0008 Tier-2 consent
            // prompt already IS the preview an operator would ask a dry
            // run for — it names exactly what a real run would change
            // before doing so. Refusing here is honest rather than
            // reimplementing that prompt as a second code path.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume abort",
                    "run it interactively (without --yes) to see the confirmation prompt, \
                     which already names every session row that would be marked aborted \
                     before anything changes.",
                ));
            }
            let outcome = write::volume_abort(conn, label, yes)?;
            if json_output {
                crate::render::print_json(&abort_json(label, &outcome.seal));
            } else {
                println!("{}", write::abort_done_message(label, &outcome));
            }
        }

        VolumeCommands::Verify {
            label,
            device,
            full: _,
            quick,
        } => {
            // Issue #241: not read-only the way it looks — a verify writes
            // a `verification_sessions` row and, on qualifying failures,
            // flips `observed_condition` to `quarantined` (ADR-0012,
            // 2026-09-17). The read IS the check; there is nothing left to
            // preview once the tape has not been read.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume verify",
                    "the verify IS the read — it records a verification_sessions row and \
                     can quarantine the medium's observed_condition, so there is nothing \
                     meaningful to preview without actually reading the tape.",
                ));
            }
            let tier = if *quick {
                Tier::Navigable
            } else {
                Tier::Integrity
            };
            let tier_name = if *quick { "quick" } else { "full" };
            let device = read_device(config, device.as_deref())?;
            // Issue #435: no label verifies the loaded tape, found by what
            // its File 0 says; `loaded` is then true and `label` is the
            // volume it chose. With a label this is `volume verify` as it
            // always was.
            let (label, loaded, report) = match label {
                Some(label) => {
                    let report = verify::volume_verify(
                        conn,
                        config,
                        label,
                        &device,
                        DEFAULT_BLOCK_SIZE,
                        tier,
                    )?;
                    (label.clone(), false, report)
                }
                None => {
                    let (found, report) = verify::volume_verify_loaded(
                        conn,
                        config,
                        &device,
                        DEFAULT_BLOCK_SIZE,
                        tier,
                    )?;
                    (found.label, true, report)
                }
            };
            let label = &label;
            // Issue #280: read ONCE, before either output branch, so the
            // human message and its `--json` twin can never derive "does
            // this volume count as a copy" two different ways.
            // `counts_as_copy` routes through `policy::coverage::eligible`
            // (issue #96's sole owner of every `volumes.status` predicate)
            // — never hand-write `status = 'sealed'` at this call site.
            let current_volume_status: String = conn
                .query_row(
                    "SELECT status FROM volumes WHERE label = ?1",
                    [label.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            let volume_sealed_at_set: bool = conn
                .query_row(
                    "SELECT sealed_at IS NOT NULL FROM volumes WHERE label = ?1",
                    [label.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            let volume_counts_as_copy =
                crate::policy::coverage::counts_as_copy(conn, label).unwrap_or(false);
            // Issue #280, ADR-0012's 2026-09-23 amendment: whether `volume
            // resume` would pick this volume up and re-confirm it NOW — read
            // after this verify's own row is recorded, since that row may be
            // the very evidence that makes an aborted session adoptable. The
            // one derivation `volume resume` itself uses (#96).
            let volume_resume_would_reconfirm: bool =
                crate::db::queries::volume_id(conn, label.as_str())
                    .ok()
                    .flatten()
                    .and_then(|id| crate::volume::session::resume_would_reconfirm(conn, id).ok())
                    .unwrap_or(false);
            // #582 (item 302): a clean full verify leaves the quarantine of a
            // row a rebuild recorded from an unreadable seal; said, not silent.
            let seal_unreadable_kept = report.failed == 0
                && report.cleared.is_none()
                && report.quarantine.is_none()
                && tier == Tier::Integrity
                && crate::volume::rebuild::seal_unreadable_pending(
                    conn,
                    crate::db::queries::volume_id(conn, label.as_str())
                        .ok()
                        .flatten()
                        .unwrap_or(0),
                )
                .unwrap_or(false);
            if json_output {
                // Issue #142: `failed: 3` without naming the three is the
                // difference between an operator who knows what to re-copy
                // and one who re-copies a whole tape. This array is the
                // FULL evidence, including the metadata-position mismatches
                // that `verification_results` cannot store a row for.
                let mismatches = verify_mismatches_json(&report);
                crate::render::print_json(&serde_json::json!({
                    "label": label,
                    // Issue #435, additive: whether the volume was found
                    // from the loaded tape's File 0 (no label given).
                    "loaded": loaded,
                    "tier": tier_name,
                    "checked": report.checked,
                    "passed": report.passed,
                    "failed": report.failed,
                    "mismatches": mismatches,
                    // Issue #234: `quarantined` is the headline answer;
                    // `quarantine` carries what the condition WAS,
                    // because a volume whose medium was already known
                    // bad is a different fact from one this verify took
                    // out of service. `null` on a clean verify and on a
                    // failed one that proved nothing about the medium.
                    "quarantined": report.quarantine.is_some(),
                    // Issue #268, additive: the inverse of `quarantined`.
                    // True only when this verify actually returned the
                    // volume to service, never on the ordinary clean
                    // verify of a healthy one. Issue #280 corrected the
                    // semantics without renaming the field: a clean
                    // clear on a `retired` or otherwise non-`sealed`
                    // volume no longer claims `true` here — that was
                    // the durability lie this field existed to avoid,
                    // just stated for the wrong half of the condition.
                    // `condition_changed` alone (which `cleared` below
                    // still carries unconditionally) is enough to tell
                    // a machine reader "the condition moved"; this
                    // field now also answers "and it counts".
                    "returned_to_service": returned_to_service_json(
                        report.cleared.is_some(),
                        volume_counts_as_copy,
                    ),
                    "seal_unreadable_quarantine_kept": seal_unreadable_kept,
                    "cleared": report.cleared.as_ref().map(|c| serde_json::json!({
                        "previous_condition": c.previous_condition,
                        "condition_changed": true,
                        // Issue #280: the same derived answer the human
                        // message gives, plus the status it is derived
                        // from, so a machine reader is never left to
                        // infer "does this count" from `status` and
                        // `eligible` on its own.
                        "counts_as_copy": volume_counts_as_copy,
                        "status": current_volume_status,
                        // Issue #280, additive: the same answer that
                        // decides whether the human message names
                        // `tapectl volume resume <label>`.
                        "resume_would_reconfirm": volume_resume_would_reconfirm,
                    })),
                    "quarantine": report.quarantine.as_ref().map(|q| {
                        // Issue #242: a verify no longer touches
                        // `status` at all -- `previous_status`/
                        // `status_changed` are kept (additive-JSON
                        // rule) but now honestly report a status that
                        // never moves; `previous_condition`/
                        // `condition_changed` are the new, accurate
                        // pair the ADR's amendment is actually about.
                        let current_status: String = conn
                            .query_row(
                                "SELECT status FROM volumes WHERE label = ?1",
                                [label.as_str()],
                                |r| r.get(0),
                            )
                            .unwrap_or_default();
                        serde_json::json!({
                            "previous_status": current_status,
                            "status_changed": false,
                            "previous_condition": q.previous_condition,
                            "condition_changed": q.condition_changed(),
                            "proof": q.proof.iter().map(|m| serde_json::json!({
                                "position": m.position,
                                "kind": m.kind.label(),
                            })).collect::<Vec<_>>(),
                        })
                    }),
                    "drive_health_note": report.drive_health_note,
                    // ADR-0012 2026-10-07 item 33 (#423), additive:
                    // `null` when this verify recorded nothing.
                    "figures": figures_json(report.figures.as_ref()),
                    // ADR-0012 item 218, additive: the last full
                    // readback before this verify (a write's full
                    // confirm or a full verify), and the command it ran
                    // under; `null` when none had passed.
                    "last_full_read": report.last_full_read.as_ref().map(|r| serde_json::json!({
                        "at": crate::render::json_time(&r.at),
                        "by": r.by,
                    })),
                }));
            } else {
                println!(
                    "verify {label} ({tier_name} tier): {} checked, {} passed, {} failed",
                    report.checked, report.passed, report.failed,
                );
                for line in verify_mismatch_lines(&report) {
                    println!("{line}");
                }
                // Issue #234 / ADR-0012's 2026-09-17 amendment: the
                // distinction must be visible. A clean verify says nothing
                // new; a failure always says which of the two it was.
                match (&report.quarantine, report.failed) {
                    (Some(q), _) => {
                        if q.condition_changed() {
                            println!(
                                "volume \"{label}\" QUARANTINED: {} of {} prove the \
                                 medium is bad. Its status is untouched (ADR-0012, 2026-09-17) — \
                                 only its condition changed, from \"{}\" to \"quarantined\" — but \
                                 it no longer counts as a copy, so `volume retire` will no longer \
                                 refuse it as the last one — salvage what still reads off it \
                                 first (`volume read-slices <UNIT> --from {label}`).",
                                q.proof.len(),
                                crate::render::plural(report.failed as i64, "failure", "failures"),
                                q.previous_condition,
                            );
                        } else {
                            println!(
                                "volume \"{label}\" was ALREADY quarantined; this verify \
                                 confirms it — {} of {} prove the medium is bad.",
                                q.proof.len(),
                                crate::render::plural(report.failed as i64, "failure", "failures"),
                            );
                        }
                    }
                    (None, failed) if failed > 0 => {
                        println!(
                            "volume \"{label}\" NOT quarantined: no failure here proves the \
                             medium is bad — these are read or transport failures, and \"we \
                             could not read it today\" is not \"the bytes are gone\". The \
                             volume's status is unchanged. Check the drive (cleaning, block \
                             size, cabling, the right tape loaded) and verify again."
                        );
                    }
                    // Issue #268: the clean-pass arm is no longer silent when
                    // this verify RETURNED the volume to service. That is a
                    // real change to the catalog -- the volume starts counting
                    // as a copy again -- and an operator who cleaned the drive
                    // and re-verified needs to be told it worked, in the same
                    // place they were told it failed.
                    //
                    // Issue #280: "counts as a copy again" is only true while
                    // `status = 'sealed'` -- `clear_condition_on_clean_full_
                    // verify` only ever touches `observed_condition`, so a
                    // `retired` volume (salvaged after quarantine, then
                    // deliberately retired) or one stuck `initialized` after
                    // a confirm that never reached the sealing UPDATE
                    // (`session.rs`'s `proves_medium_bad` arm) clears clean
                    // and STILL counts for nothing. `clean_clear_message`
                    // (below) is the single place that decides which of the
                    // three true statements to make, driven by
                    // `counts_as_copy` -- the same predicate `audit`/`report
                    // copies` read -- so this text can never claim more than
                    // the catalog would count.
                    (None, _) => {
                        if let Some(c) = &report.cleared {
                            println!(
                                "{}",
                                clean_clear_message(
                                    label,
                                    &c.previous_condition,
                                    &current_volume_status,
                                    CleanClearFacts {
                                        sealed_at_set: volume_sealed_at_set,
                                        counts_as_copy: volume_counts_as_copy,
                                        resume_would_reconfirm: volume_resume_would_reconfirm,
                                    },
                                )
                            );
                        }
                    }
                }
                if seal_unreadable_kept {
                    println!(
                        "note: volume \"{label}\" stays quarantined: a catalog rebuild could not \
                         read this tape's seal, so it may carry a SEALED volume, and no verify \
                         returns it to service or makes it writable. Run `tapectl catalog \
                         rebuild --from-volume` again; a rebuild that reads the seal finishes \
                         the record (ADR-0012 item 302)."
                    );
                }
                // ADR-0012 2026-10-07 item 33 (#423): what this verify
                // recorded of the figures the write left unrecorded.
                if let Some(figures) = &report.figures {
                    println!("{}", figures_message(label, figures));
                }
                // Issue #187: said out loud, not silently omitted.
                if let Some(note) = &report.drive_health_note {
                    println!("note: {note}");
                }
            }
            // issue #45/H10: a failing verify must not exit 0 — a
            // cron-scheduled integrity check that finds corruption but
            // reports success defeats the entire point of verifying.
            exit_code = verify_exit_code(&report);
        }

        VolumeCommands::Identify { device } => {
            let device = read_device(config, device.as_deref())?;
            let (id, chip_serial) = identify_loaded_tape_read(conn, config, &device)?;
            if json_output {
                // ADR-0012 item 220: one object, the note and any
                // contradiction in it; the exit status is unchanged. A
                // contradiction is an error carrying that object, so `main`
                // prints ONE document (item 212, finding U2).
                crate::render::print_json(&identify_json_outcome(
                    conn,
                    &id,
                    chip_serial.as_deref(),
                )?);
            } else {
                // The tape's own account FIRST, always — see `Identified`. A
                // contradiction is reported after it and through the exit
                // code, never by withholding the answer the operator asked
                // for.
                println!("{}", id.text);
                // Issue #435: what the catalog makes of the tape — which
                // volume it is, or that the catalog does not know it (a fact,
                // not an error). On stderr, so stdout stays File 0 for
                // anything parsing it. The note and the exit status below
                // come from ONE lookup (`Identified`, issue #443), so they
                // cannot disagree.
                if let Some(note) = &id.catalog_note {
                    eprintln!("{note}");
                }
            }
            if let Some(why) = id.contradiction {
                eprintln!("\nwarning: this tape contradicts the catalog.\n{why}");
                return Err(identify_contradiction());
            }
        }

        VolumeCommands::Move { label, to } => {
            // Issue #230: the global `--dry-run` reached this function and
            // this arm never read it, so a dry run committed the move.
            // `move_volume` honours it inside the one shared mover
            // (`crate::location::move_together`), which is also why
            // `cartridge move` needed no second gate of its own. The dry
            // branch prints the outcome that WOULD have been written; the
            // real branch below is byte-for-byte what it always was.
            //
            // Issue #461: a real move waits on no live session of the volume
            // it names. Refused without waiting (exit 75) when one holds the
            // volume's lock; a dry run changes nothing and takes no lock. A
            // label the catalog does not know is `move_volume`'s refusal.
            let _volume_lock = if dry_run {
                None
            } else {
                let id: Option<i64> = crate::db::queries::volume_id(conn, label)?;
                match id {
                    Some(id) => Some(crate::staging::lock::acquire_volume_to_change(
                        conn,
                        id,
                        label,
                        &format!("move volume \"{label}\" to \"{to}\""),
                    )?),
                    None => None,
                }
            };
            let outcome = crate::cli::location::move_volume(conn, label, to, dry_run)?;
            let others: Vec<&str> = outcome
                .volumes
                .iter()
                .filter(|l| l.as_str() != label)
                .map(|l| l.as_str())
                .collect();
            if json_output {
                // `cartridge`/`volumes_moved` are ADDITIVE (ADR-0011): the
                // move now carries the cartridge and any other volume on it,
                // and a consumer that only reads `label`/`location` sees
                // exactly what it saw before.
                let mut obj = serde_json::json!({
                    "label": label,
                    "location": to,
                    "cartridge": outcome.cartridge,
                    "volumes_moved": outcome.volumes,
                    "already_there": outcome.already_there,
                });
                if dry_run {
                    obj["dry_run"] = serde_json::json!(true);
                }
                crate::render::print_json(&obj);
            } else if outcome.already_there {
                println!(
                    "volume \"{label}\" is already at \"{}\": nothing changed",
                    to.trim()
                );
            } else if dry_run {
                println!(
                    "volume \"{label}\" would be moved to \"{to}\" (DRY RUN — no changes made)"
                );
                if let Some(barcode) = &outcome.cartridge {
                    println!("  cartridge \"{barcode}\" would move with it");
                    if !others.is_empty() {
                        println!(
                            "  {} on that cartridge would move too: {}",
                            crate::render::plural(
                                others.len() as i64,
                                "other volume",
                                "other volumes"
                            ),
                            others.join(", ")
                        );
                    }
                }
            } else {
                println!("volume \"{label}\" moved to \"{to}\"");
                if let Some(barcode) = &outcome.cartridge {
                    println!("  cartridge \"{barcode}\" moved with it");
                    if !others.is_empty() {
                        println!(
                            "  {} on that cartridge moved too: {}",
                            crate::render::plural(
                                others.len() as i64,
                                "other volume",
                                "other volumes"
                            ),
                            others.join(", ")
                        );
                    }
                }
            }
        }

        VolumeCommands::Retire { label } => {
            volume_retire(conn, config, label, globals)?;
        }

        VolumeCommands::Unretire { label } => {
            volume_unretire(conn, label, globals)?;
        }

        VolumeCommands::ReadSlices {
            from,
            unit,
            version,
            device,
        } => {
            // Issue #241: same reasoning as `volume compact-read` — a real
            // preview would have to open the drive and chain-walk the
            // volume to know what would be staged, which is the entire
            // operation.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume read-slices",
                    "a real preview would have to open the drive and chain-walk the source \
                     volume to know what would be read.",
                ));
            }
            // Review 15 #39: a typo is refused before the drive is reached.
            recovery::refuse_before_tape(conn, from, Some(unit))?;
            let device = read_device(config, device.as_deref())?;
            // Issue #166: same fact check as `Identify`, before the store
            // is opened.
            let check = ReadCheck::check(conn, config, Operation::VolumeReadSlices, &device)?;
            let mut drive = check.open(DEFAULT_BLOCK_SIZE)?;
            let (store, site) = drive.parts();
            let report = recovery::read_slices(conn, config, from, unit, *version, store, site)?;
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "from": from, "unit": unit,
                    "slices_read": report.slices_read,
                    "bytes_read": report.bytes_read,
                    // Issue #474: additive.
                    "versions": report.versions,
                }));
            } else {
                println!(
                    "read {} ({}) of \"{}\" {} from \"{}\" into staging",
                    crate::render::plural(report.slices_read as i64, "slice", "slices"),
                    crate::util::format_bytes_binary(report.bytes_read),
                    unit,
                    versions_phrase(&report.versions),
                    from,
                );
                // Issue #474: a blank cartridge must be `volume init`-ed
                // first, which `volume write --init` does with the tape
                // still loaded.
                println!(
                    "load the cartridge to copy to and run `tapectl volume write DEST --init \
                     --device {device}` (a cartridge already set up with `tapectl volume init \
                     DEST` takes `tapectl volume write DEST`)",
                );
            }
        }

        VolumeCommands::Plan {
            copies,
            generation,
            device,
            fill_ceiling,
            policy_aware,
        } => {
            // ADR-0012 item 214: a plan needs no drive. With none configured,
            // `--generation` stands in for one, and `--fill-ceiling` reaches
            // it too; the drive is resolved by its configuration alone below
            // and never opened.
            let config =
                &crate::config::planning_config(config, generation.as_deref(), device.as_deref())
                    .with_fill_ceiling(*fill_ceiling);
            // Show what staged data would be written
            let plan_rows = staged_plan_rows(conn, config, *policy_aware)?;
            let rows: Vec<(String, i64, Option<i64>, Option<i64>)> = plan_rows
                .iter()
                .map(|r| (r.unit.clone(), r.version, r.slices, r.size))
                .collect();
            let finding = |i: usize| plan_rows[i].finding.as_deref();
            // ADR-0012 item 220 (OQ26): by default, the copies the staged
            // units' policy asks for, not one.
            let planned = plan_copies(conn, config, &plan_rows, *copies)?;
            let copies = planned.copies;

            let total_bytes: i64 = rows.iter().map(|(_, _, _, s)| s.unwrap_or(0)).sum();
            let total_slices: i64 = rows.iter().map(|(_, _, n, _)| n.unwrap_or(0)).sum();
            // #478: the plan order of a write whose batch holds a unit that
            // may span; `None` (the output is 1.6.0's) when none may.
            let span = if rows.is_empty() {
                None
            } else {
                plan_span_preview(conn, config, generation.as_deref(), device.as_deref())
            };
            // The cross-volume index (#418 R4, `volume-format-v3.md` §1.5)
            // every envelope of a tape written from this will carry.
            let index = if rows.is_empty() {
                None
            } else {
                Some(planned_index_bytes(
                    conn,
                    config,
                    generation.as_deref(),
                    device.as_deref(),
                )?)
            };

            // The drive the tape estimate is made with (ADR-0012 item 214),
            // resolved before anything is printed so that a plan never prints
            // and then fails: `None` when there is neither a drive configured
            // nor `--generation`, and the plan is shown without an estimate.
            // A `--device` that names no configured drive, or several drives
            // and no `--device`, is the operator's to fix: an error.
            let estimate_with = if json_output || rows.is_empty() {
                None
            } else {
                match crate::config::resolve_planning_backend(config, device.as_deref()) {
                    Ok(backend) => Some(Ok(backend)),
                    Err(TapectlError::Config(why))
                        if device.is_none() && config.backends.lto.is_empty() =>
                    {
                        Some(Err(why))
                    }
                    Err(e) => return Err(e),
                }
            };

            // Issue #271: `--json` must be checked BEFORE the `is_empty`
            // branch, not after it -- the empty case used to fall into a
            // plain `println!("no staged data to plan")` regardless of
            // `json_output`, so `--json` on a fresh home emitted a bare
            // English sentence instead of JSON (issue #56's rule: every
            // `--json` mode's WHOLE stdout must parse). The document shape
            // below is the same one the populated case emits, just zeroed.
            if json_output {
                let units: Vec<serde_json::Value> = rows
                    .iter()
                    .enumerate()
                    .map(|(i, (name, ver, slices, size))| {
                        serde_json::json!({"unit": name, "version": ver, "slices": slices,
                                           "size": size, "finding": finding(i)})
                    })
                    .collect();
                crate::render::print_json(&serde_json::json!({
                    "copies": copies,
                    // ADR-0012 item 220, additive: where `copies` came
                    // from, "--copies" or "copy floor", and the unit whose
                    // floor it is (null unless "copy floor").
                    "copies_from": planned.from(),
                    "copy_floor_unit": planned.floor_of,
                    "total_slices": total_slices,
                    "total_bytes": total_bytes, "units": units,
                    "policy_aware": policy_aware,
                    // #418 R4: an estimate, see `planned_index_bytes`.
                    "index_bytes": index,
                    "index_bytes_on_tape": index.map(|n| 2 * n),
                    // #478, additive: null unless a staged unit may span.
                    "spanning": span.as_ref().map(plan_span_json),
                }));
            } else if rows.is_empty() {
                println!("no staged data to plan");
            } else {
                println!("volume write plan ({}):", planned.describe());
                for (i, (name, ver, slices, size)) in rows.iter().enumerate() {
                    println!(
                        "  {name} v{ver}: {}, {}{}",
                        crate::render::plural(slices.unwrap_or(0), "slice", "slices"),
                        crate::util::format_bytes_binary(size.unwrap_or(0)),
                        finding(i).map(|f| format!("  ({f})")).unwrap_or_default(),
                    );
                }
                println!(
                    "\ntotal: {}, {} x {copies} = {}",
                    crate::render::plural(total_slices, "slice", "slices"),
                    crate::util::format_bytes_binary(total_bytes),
                    crate::util::format_bytes_binary(total_bytes * copies),
                );
                // Estimate tapes needed from the configured LTO backend.
                // ADR-0010: the figure follows the GENERATION being
                // planned for (`--generation`, else the drive's own), not a
                // capacity declared on the drive. ADR-0012 item 214: the
                // drive by its configuration alone, never opened; with
                // neither a drive nor `--generation` there is no figure to
                // estimate with, and the plan above stands without one.
                match estimate_with {
                    None => {}
                    Some(Err(why)) => println!("estimated tapes: not estimated: {why}"),
                    Some(Ok(backend)) => {
                        let tape_cap =
                            backend.planning_capacity_bytes(generation.as_deref())? as i64;
                        let factor = backend.fill_ceiling;
                        let usable = backend.fill_budget_bytes(tape_cap as u64) as i64;
                        let tapes_needed = ((total_bytes * copies) + usable - 1) / usable;
                        println!(
                            "estimated tapes: {tapes_needed} (at the {}% fill ceiling)",
                            (factor * 100.0).round() as i64
                        );
                        // ADR-0012 item 113: only when the drive declares
                        // `post_warning_bytes`; every line above is unchanged.
                        let tape = backend.planning_tape_budget(generation.as_deref())?;
                        for line in plan_bound_lines(&tape) {
                            println!("{line}");
                        }
                    }
                }
                if let Some(span) = &span {
                    for line in plan_span_lines(span) {
                        println!("{line}");
                    }
                }
                if let Some(index) = index {
                    println!("{}", plan_index_line(index));
                }
            }
        }

        VolumeCommands::CompactRead { label, device } => {
            // Issue #241: a real preview would have to open the drive and
            // chain-walk the volume to know which slices are live — most
            // of this step's own work.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume compact-read",
                    "a real preview would have to open the drive and chain-walk the volume \
                     to know which slices are still live.",
                ));
            }
            // Review 15 #39: a typo is refused before the drive is reached.
            recovery::refuse_before_tape(conn, label, None)?;
            let device = read_device(config, device.as_deref())?;
            // Issue #166: same fact check as `Identify`, before the store
            // is opened.
            let check = ReadCheck::check(conn, config, Operation::VolumeCompactRead, &device)?;
            let mut drive = check.open(DEFAULT_BLOCK_SIZE)?;
            let (store, site) = drive.parts();
            let report = recovery::compact_read(conn, config, label, store, site)?;
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"label": label, "slices_read": report.slices_read, "bytes_read": report.bytes_read}),
                );
            } else {
                println!(
                    "compact-read \"{label}\": {} ({}) staged",
                    crate::render::plural(report.slices_read as i64, "live slice", "live slices"),
                    crate::util::format_bytes_binary(report.bytes_read),
                );
            }
        }

        VolumeCommands::CompactWrite {
            destination,
            device,
            allow_missing_escrow,
            prewrite_hash,
            fill_ceiling,
            full_confirm,
        } => {
            // Issue #241: same reasoning as `volume write` — a real
            // preview would have to open the drive and re-derive the
            // write-session layout for the staged compaction slices.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume compact-write",
                    "a real preview would have to open the drive and re-derive the write \
                     session layout for the staged compaction slices.",
                ));
            }
            let device = write_device(config, device.as_deref())?;
            // Issue #391: `--fill-ceiling` for this write only.
            let config = &config.with_fill_ceiling(*fill_ceiling);
            recovery::compact_write(
                conn,
                paths,
                config,
                destination,
                write::WriteFlags {
                    force: false,
                    allow_missing_escrow: *allow_missing_escrow,
                    prewrite_hash: *prewrite_hash,
                    full_confirm: *full_confirm,
                    assume_yes: yes,
                },
                write::WriteDrive::device(&device, DEFAULT_BLOCK_SIZE),
            )?;
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"destination": destination, "status": "completed"}),
                );
            } else {
                println!("compact-write to \"{destination}\" completed");
            }
        }

        VolumeCommands::CompactFinish { label, force } => {
            // Issue #241: `compact_finish` (src/volume/write.rs) is
            // outside this fix's file scope, and it already shows its
            // ADR-0008 Tier-2 coverage facts and asks consent before
            // mutating anything (see its own doc comment on gate
            // ordering) — that IS the preview a dry run would offer.
            // Refusing here is honest rather than a second, easily
            // divergent implementation of the same gate.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume compact-finish",
                    "when retiring the source would leave a unit below policy or at zero \
                     copies, this command already shows that impact and asks consent before \
                     mutating anything; run it interactively (without --force/--yes) to see it.",
                ));
            }
            // Review of r33, N3: the source's open marks, read before it is
            // given up, in both `--json` objects, as its three siblings'.
            let conflicts: Vec<serde_json::Value> =
                match crate::db::queries::volume_id(conn, label)? {
                    Some(id) => crate::volume::rebuild::version_conflicts_pending(conn, Some(id))?
                        .iter()
                        .map(|c| c.json())
                        .collect(),
                    None => Vec::new(),
                };
            let report =
                recovery::compact_finish(conn, config, label, *force || yes).map_err(|e| {
                    TapectlError::with_json(
                        serde_json::json!({ "version_conflicts": conflicts }),
                        e,
                    )
                })?;
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "label": label,
                    "status": "retired",
                    "affected_units": compact_finish_evidence_json(&report),
                    "version_conflicts": conflicts,
                }));
            } else {
                println!("compact-finish \"{label}\": volume retired");
                print_compact_finish_evidence(&report);
            }
        }

        VolumeCommands::Compact {
            label,
            to,
            device,
            allow_missing_escrow,
            prewrite_hash,
            fill_ceiling,
            full_confirm,
            force,
        } => {
            // Issue #241: the interactive 3-step flow opens the drive
            // twice (read, then write) and only its own step-3 prompt
            // (compact-finish) previews anything — refuse for the whole
            // command rather than half-honour it. `volume compact-read`
            // done for real, then `volume compact-finish --force`, is the
            // way to inspect each step without committing further.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "volume compact",
                    "this runs all three compaction steps, two of which open the drive to \
                     read then write; there is no cheap preview of the whole flow.",
                ));
            }
            // Interactive: run all 3 steps. Strict resolution (ADR-0010):
            // step 2 writes, so this needs a real backend even though step 1
            // only reads.
            let device = write_device(config, device.as_deref())?;
            // Issue #358: ONE drive serves both steps, so someone must swap
            // cartridges between them. With no terminal nobody can, and the
            // refusal comes now — before step 1's read, not after it.
            let to = refuse_unattended_compact(
                crate::cli::consent::stdin_is_terminal(),
                label,
                to.as_deref(),
            )?;
            // Issue #166: step 1 only reads, so it gets the same fact check
            // as every other read path, before its store is opened.
            //
            // `Operation::VolumeCompact`, not `VolumeCompactRead`: this is
            // step 1 of the interactive three-step command, and step 2 makes
            // a SECOND, separate contact through `volume_write` (the
            // read-only store must close first — the st driver refuses a
            // second concurrent open), which is physically what happens.
            // Review 15 #39: a typo is refused before the drive is reached
            // (after the no-terminal refusal, which needs no catalog).
            recovery::refuse_before_tape(conn, label, None)?;
            let check = ReadCheck::check(conn, config, Operation::VolumeCompact, &device)?;
            compact_say(
                json_output,
                &format!("=== Step 1: Reading live slices from \"{label}\" ==="),
            );
            // Scoped so the read-only store (and its device fd) closes
            // before step 2 opens the same device for writing — the st
            // driver refuses a second concurrent open (EBUSY).
            let report = {
                let mut drive = check.open(DEFAULT_BLOCK_SIZE)?;
                let (store, site) = drive.parts();
                recovery::compact_read(conn, config, label, store, site)?
            };
            compact_say(
                json_output,
                &format!(
                    "  Read {} ({})",
                    crate::render::plural(report.slices_read as i64, "slice", "slices"),
                    crate::util::format_bytes_binary(report.bytes_read),
                ),
            );

            // Issue #358: the swap. Step 1's store has closed; the source is
            // still in the drive. `--to` names the destination — it never
            // skips this pause.
            let dest_label = swap_to_destination(to.as_deref(), label, &device, json_output)?;
            let dest_label = dest_label.as_str();

            compact_say(
                json_output,
                &format!("=== Step 2: Writing compaction slices to \"{dest_label}\" ==="),
            );
            recovery::compact_write(
                conn,
                paths,
                // Issue #391: `--fill-ceiling` for step 2's write only.
                &config.with_fill_ceiling(*fill_ceiling),
                dest_label,
                write::WriteFlags {
                    force: false,
                    allow_missing_escrow: *allow_missing_escrow,
                    prewrite_hash: *prewrite_hash,
                    full_confirm: *full_confirm,
                    assume_yes: yes,
                },
                write::WriteDrive::device(&device, DEFAULT_BLOCK_SIZE),
            )?;
            compact_say(json_output, "  Write completed");

            compact_say(
                json_output,
                &format!("=== Step 3: Retiring source volume \"{label}\" ==="),
            );
            // Step 2 has already written and sealed the destination by now,
            // so a step-3 consent refusal must not read as "the compaction
            // failed" — it read as that in every earlier draft, and the
            // operator's rational response would have been to redo a
            // multi-hour write that had already succeeded.
            //
            // A PRE-FLIGHT gate was considered and rejected: before step 2
            // the destination holds nothing, so `retire_impacts` reports
            // ZERO other copies for every LIVE unit on the source (its only
            // copy IS the source, which is what compaction is about to fix).
            // Gating there would demand `--force` for ordinary compaction
            // and invert the gate's meaning. Only after step 2 does the
            // at-risk set narrow to units whose content was not carried
            // forward — exactly the issue #147 case that should gate.
            //
            // ADR-0012 2026-10-07 item 33 (and the CTO's ruling on its
            // question 2): a consent refusal of step 3 leaves a destination
            // that is sealed, confirmed and a full carry-forward, so the
            // command warns, naming `volume compact-finish --force`, and
            // exits 0. A Tier-3 refusal means content was NOT carried
            // forward — the copy does not stand in item 33's sense — so it
            // keeps its error and its non-zero exit
            // (`compact_step3_outcome`).
            match recovery::compact_finish(conn, config, label, *force || yes) {
                Ok(report) => {
                    compact_say(json_output, &format!("  Volume \"{label}\" retired"));
                    if json_output {
                        crate::render::print_json(&serde_json::json!({
                            "source": label,
                            "destination": dest_label,
                            "status": "completed",
                            "source_retired": true,
                            "affected_units": compact_finish_evidence_json(&report),
                        }));
                    } else {
                        print_compact_finish_evidence(&report);
                        println!("\ncompaction complete: {label} → {dest_label}");
                    }
                }
                Err(e) => {
                    let warning = compact_step3_outcome(label, dest_label, e)?;
                    eprintln!("{warning}");
                    if json_output {
                        crate::render::print_json(&serde_json::json!({
                            "source": label,
                            "destination": dest_label,
                            "status": "source_not_retired",
                            "source_retired": false,
                            "warning": warning,
                        }));
                    } else {
                        println!(
                            "\ncompaction written: {label} → {dest_label}; \"{label}\" is not retired"
                        );
                    }
                }
            }
        }

        VolumeCommands::Rewrite {
            source,
            label,
            resume,
            only_copy_on_staging,
            device,
            allow_missing_escrow,
            prewrite_hash,
            fill_ceiling,
            with_staged,
            keep_staging,
        } => {
            use crate::volume::rewrite;
            // A resume decides what to do from what the drive and the catalog
            // say when it runs: there is nothing to preview. First statement,
            // before any lookup (issue #241's rule for a refusal).
            if dry_run && resume.is_some() {
                return Err(crate::cli::refuse_dry_run(
                    "volume rewrite --resume",
                    "what it would do depends on what the drive and the catalog say \
                     when it runs; `tapectl stage list` shows the held slices.",
                ));
            }
            // Strict, as every write path: a rewrite erases and writes. Its
            // dry run plans from the catalog and opens no drive.
            let device = if dry_run {
                crate::cli::plan_device(config, device.as_deref())?
            } else {
                write_device(config, device.as_deref())?
            };
            // Issue #391: `--fill-ceiling` for this command only (the
            // capacity check and the write).
            let config = &config.with_fill_ceiling(*fill_ceiling);
            let opts = |source, destination| rewrite::RewriteOptions {
                source,
                destination,
                device: device.as_str(),
                only_copy_on_staging: only_copy_on_staging.as_deref(),
                // The global `--yes` answers the Tier-2 prompt and the
                // quiet-host question. It never reaches the typed consent.
                assume_yes: yes,
                with_staged: *with_staged,
                keep_staging: *keep_staging,
            };
            if dry_run {
                let (Some(src), Some(dest)) = (source.as_deref(), label.as_deref()) else {
                    return Err(TapectlError::Other(
                        "volume rewrite needs SOURCE and --label NEW, or --resume NEW".into(),
                    ));
                };
                let plan = rewrite::plan(conn, config, &opts(src, dest))?;
                if json_output {
                    crate::render::print_json(&plan.to_json(src, dest));
                } else {
                    for line in plan.describe(src, dest) {
                        println!("{line}");
                    }
                    println!("\n  DRY RUN — nothing read, nothing changed.");
                }
                return Ok(exit_code);
            }
            let steps = rewrite::DriveRewriteSteps {
                conn,
                paths,
                config,
                device: device.as_str(),
                allow_missing_escrow: *allow_missing_escrow,
                prewrite_hash: *prewrite_hash,
                assume_yes: yes,
                keep_staging: *keep_staging,
            };
            let report = match (resume.as_deref(), source.as_deref(), label.as_deref()) {
                (Some(dest), _, _) => rewrite::resume(conn, config, &steps, dest, *keep_staging)?,
                (None, Some(src), Some(dest)) => {
                    rewrite::rewrite(conn, config, &steps, &opts(src, dest))?
                }
                _ => {
                    return Err(TapectlError::Other(
                        "volume rewrite needs SOURCE and --label NEW, or --resume NEW".into(),
                    ))
                }
            };
            if json_output {
                crate::render::print_json(&rewrite_done_json(&report));
            } else {
                for line in rewrite_done_lines(&report) {
                    println!("{line}");
                }
                if let Some(release) = &report.release {
                    print_staging_release(&report.destination, release);
                }
            }
        }

        VolumeCommands::Deposit { command } => run_deposit(conn, command, globals)?,

        VolumeCommands::List { status } => {
            if let Some(s) = status {
                validate_volume_status(s)?;
            }
            let rows = volume_rows(conn, status.as_deref())?;
            if json_output {
                crate::render::print_json(&volume_rows_to_json(&rows));
            } else if rows.is_empty() {
                println!("no volumes");
            } else {
                println!(
                    "{}",
                    crate::render::tabled_table(&rows, crate::render::terminal_width())
                );
            }
        }

        VolumeCommands::Import {
            label,
            generation,
            capacity,
            device,
            notes,
        } => {
            volume_import(
                conn,
                config,
                label,
                generation,
                capacity.as_deref(),
                device.as_deref(),
                notes.as_deref(),
                globals,
            )?;
        }

        VolumeCommands::Info { label, units } => {
            let info = volume_info(conn, label, *units)?;
            if json_output {
                crate::render::print_json(&info);
            } else {
                print_volume_info(&info);
            }
        }
    }
    Ok(exit_code)
}

/// What `volume compact` does when step 3 — retiring `source` — fails
/// after step 2 sealed and confirmed `dest` (ADR-0012 2026-10-07 item 33,
/// and the CTO's ruling on its question 2):
///
/// - a **consent refusal** (no terminal and no `--yes`, or a "no" at the
///   prompt): `dest` is a full carry-forward and counts as a copy, so this
///   is `Ok(warning)` — printed, and the command exits 0. The warning names
///   `volume compact-finish <source> --force`, which finishes step 3
///   without re-reading or re-writing anything.
/// - anything else, notably `compact_finish`'s **Tier-3 refusals** (an
///   unprotected live slice; the last eligible copy of a live version):
///   after a successful compact-write either means content was NOT carried
///   forward, so the copy does not stand in item 33's sense. `Err(err)`,
///   unchanged: the same message and non-zero exit as before item 33.
///   Naming `--force` for an absolute floor is the confusion ADR-0008 warns
///   about, and neither refusal's text contains the consent substrings.
fn compact_step3_outcome(
    source: &str,
    dest: &str,
    err: crate::error::TapectlError,
) -> std::result::Result<String, crate::error::TapectlError> {
    let msg = err.to_string();
    let consent =
        msg.contains("refused: non-interactive session") || msg.contains("aborted, not confirmed");
    if !consent {
        return Err(err);
    }
    Ok(crate::error::unfinished_after_seal(
        dest,
        &format!("step 3, retiring the source \"{source}\","),
        &msg,
        Some(&format!("tapectl volume compact-finish {source} --force")),
    ))
}

/// `volume deposit` (ADR-0006, issue #73).
///
/// Two refusals, and only two. Both are validation of the recorded FACT,
/// not policy gates -- ADR-0004 keeps every coverage judgement advisory,
/// so nothing here warns, blocks, or grows a `--force`:
///
/// 1. The target location must be a `warehouse`. Recording a deposit at a
///    shelf would claim a copy exists in a place nothing was copied to,
///    and it would then be counted as one by every derivation.
/// 2. The volume must pass `coverage::eligible` (sealed AND
///    `observed_condition = 'ok'`). You cannot have deposited bytes that
///    were never sealed -- an unsealed volume's bytes are not final, so a
///    copy of them is a copy of nothing durable -- and a volume tapectl has
///    observed to be quarantined is not durable either, sealed or not
///    (issue #255): routed through `coverage::eligible` itself, not a
///    second hand-written `status`-only predicate (issue #96).
fn run_deposit(conn: &Connection, command: &DepositCommands, globals: Globals) -> Result<()> {
    use crate::error::TapectlError;
    use rusqlite::{params, OptionalExtension};
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;

    match command {
        DepositCommands::Add {
            label,
            to,
            receipt,
            storage_class,
            notes,
        } => {
            // Issue #255: the refusal is `coverage::eligible`'s answer
            // (both `status` AND `observed_condition`), asked through
            // `coverage::deposit_verdict` (the one verdict `volume move`'s
            // warehouse hint reads too; review round 1, T12), never a
            // hand-written status-only check: migration 017 moved
            // quarantine onto `observed_condition`, so a verify-quarantined
            // volume still reads `status = 'sealed'` (#96).
            let (vol_id, verdict) = crate::policy::coverage::deposit_verdict(
                conn,
                crate::policy::coverage::VolumeKey::Label(label),
            )
            .optional()?
            .ok_or_else(|| TapectlError::VolumeNotFound(label.clone()))?;

            // T8: trimmed as `volume move`'s destination is (#231), and only
            // "no row" is "not found"; any other error is the catalog's.
            let to = to.trim();
            let (loc_id, kind) = crate::location::find(conn, to)?;

            if kind != "warehouse" {
                return Err(TapectlError::Other(format!(
                    "location \"{to}\" is a {kind}, not a warehouse; a deposit records bytes \
                     copied to cold cloud storage. Create one with: \
                     tapectl location add <NAME> --kind warehouse"
                )));
            }
            match verdict {
                Ok(()) => {}
                Err(refusal @ crate::policy::coverage::DepositRefusal::NotSealed { .. }) => {
                    return Err(TapectlError::Other(format!(
                        "{reason}; only a sealed volume's bytes are final, so there is nothing \
                         durable to have deposited",
                        reason = refusal.reason(label)
                    )));
                }
                // Sealed, but `eligible` is still false: a prior verify or
                // write-time contact check quarantined this medium, so its
                // bytes are not eligible for a durable warehouse claim even
                // though the write itself completed and sealed.
                Err(refusal @ crate::policy::coverage::DepositRefusal::Untrusted { .. }) => {
                    return Err(TapectlError::Other(format!(
                        "{reason}, so there is nothing durable to have deposited. `--force` \
                         does not apply -- this is a fact the catalog recorded, not a risk \
                         judgement.",
                        reason = refusal.reason(label)
                    )));
                }
            }

            // Issue #241: both refusals above are facts about the request,
            // not the mutation, so they stay ahead of this return — a dry
            // run must still refuse what the real run would refuse.
            if dry_run {
                if json_output {
                    crate::render::print_json(&serde_json::json!({"volume": label, "location": to,
                                           "receipt": receipt, "storage_class": storage_class,
                                           "dry_run": true}));
                } else {
                    println!(
                        "would record a warehouse deposit of \"{label}\" at \"{to}\" \
                         (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }

            // A-4 (#613): the deposit and its audit row in one transaction.
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO volume_deposits (volume_id, location_id, receipt, storage_class, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![vol_id, loc_id, receipt, storage_class, notes],
            )?;
            let id = tx.last_insert_rowid();
            crate::db::events::log_created(&tx, "volume_deposit", id, label, None)?;
            tx.commit()?;

            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"id": id, "volume": label, "location": to,
                                       "receipt": receipt, "storage_class": storage_class}),
                );
            } else {
                println!(
                    "recorded warehouse deposit of \"{label}\" at \"{to}\" (id={id}) — \
                     never re-verified, and warehouse copies do not refresh"
                );
            }
        }

        DepositCommands::List { volume } => {
            // ADR-0012 item 357 (Q82): an unknown --volume is an error,
            // never "none recorded".
            if let Some(label) = volume {
                let known: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM volumes WHERE label = ?1)",
                    [label],
                    |r| r.get(0),
                )?;
                if !known {
                    return Err(crate::error::TapectlError::VolumeNotFound(label.clone()));
                }
            }
            let mut sql = String::from(
                "SELECT v.label, l.name, d.deposited_at, d.receipt, d.storage_class, d.notes
                 FROM volume_deposits d
                 JOIN volumes v ON v.id = d.volume_id
                 JOIN locations l ON l.id = d.location_id",
            );
            let mut binds: Vec<String> = Vec::new();
            if let Some(v) = volume {
                sql.push_str(" WHERE v.label = ?1");
                binds.push(v.clone());
            }
            sql.push_str(" ORDER BY v.label, l.name");
            let mut stmt = conn.prepare(&sql)?;
            let bind_refs: Vec<&dyn rusqlite::types::ToSql> = binds
                .iter()
                .map(|b| b as &dyn rusqlite::types::ToSql)
                .collect();
            let rows: Vec<serde_json::Value> = stmt
                .query_map(bind_refs.as_slice(), |row| {
                    Ok(serde_json::json!({
                        "volume": row.get::<_, String>(0)?,
                        "location": row.get::<_, String>(1)?,
                        "deposited_at": crate::render::json_time(&row.get::<_, String>(2)?),
                        "receipt": row.get::<_, Option<String>>(3)?,
                        "storage_class": row.get::<_, Option<String>>(4)?,
                        "notes": row.get::<_, Option<String>>(5)?,
                    }))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            if json_output {
                crate::render::print_json(&rows);
            } else if rows.is_empty() {
                println!("no warehouse deposits recorded");
            } else {
                for r in &rows {
                    println!(
                        "  {} at {} — deposited {}{}",
                        r["volume"].as_str().unwrap_or("?"),
                        r["location"].as_str().unwrap_or("?"),
                        crate::render::table_time(r["deposited_at"].as_str().unwrap_or("?")),
                        r["receipt"]
                            .as_str()
                            .map(|x| format!(", receipt {x}"))
                            .unwrap_or_default(),
                    );
                }
            }
        }

        DepositCommands::Remove { label, from } => {
            if dry_run {
                let exists: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM volume_deposits
                      WHERE volume_id = (SELECT id FROM volumes WHERE label = ?1)
                        AND location_id = (SELECT id FROM locations WHERE name = ?2))",
                    params![label, from],
                    |row| row.get(0),
                )?;
                // A dry run must still refuse what the real run would
                // refuse (no recorded deposit to remove).
                if !exists {
                    return Err(TapectlError::Other(format!(
                        "no recorded deposit of \"{label}\" at \"{from}\""
                    )));
                }
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"volume": label, "location": from, "dry_run": true}),
                    );
                } else {
                    println!(
                        "would remove the recorded deposit of \"{label}\" at \"{from}\" \
                         (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }
            // A-4 (#613): the delete and its audit row in one transaction.
            let tx = conn.unchecked_transaction()?;
            let deleted = tx.execute(
                "DELETE FROM volume_deposits
                  WHERE volume_id = (SELECT id FROM volumes WHERE label = ?1)
                    AND location_id = (SELECT id FROM locations WHERE name = ?2)",
                params![label, from],
            )?;
            if deleted == 0 {
                return Err(TapectlError::Other(format!(
                    "no recorded deposit of \"{label}\" at \"{from}\""
                )));
            }
            crate::db::events::log_event(
                &tx,
                "volume_deposit",
                0,
                Some(label),
                "deleted",
                None,
                None,
                None,
                Some(&format!("deposit at {from} un-recorded")),
                None,
            )?;
            tx.commit()?;

            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"volume": label, "location": from, "removed": deleted}),
                );
            } else {
                println!(
                    "removed the recorded deposit of \"{label}\" at \"{from}\"; \
                     it no longer counts as a copy"
                );
            }
        }
    }
    Ok(())
}

/// `volume compact`'s unattended refusal, taken BEFORE step 1 (issue #358),
/// and the `--to` check that belongs with it. Returns `--to`, trimmed.
///
/// `volume compact` has ONE `--device`: step 1 reads the source through it
/// and step 2 writes the destination through the same drive, so a person has
/// to unload one cartridge and load the other in between. With no terminal
/// there is nobody to do that or to say it is done, and ADR-0008's
/// non-hanging rule forbids waiting for them. Until #358 `--to` made the
/// command run straight through anyway — issue #146 had added it so
/// compaction could run from a script — and on its one drive step 2 then
/// wrote to the SOURCE tape still loaded, where File 0 refused it, after a
/// read that can take hours. Refusing here costs nothing: no drive has been
/// touched. The three separate steps are the unattended recipe, and the
/// refusal names them — `compact-read`, the swap, `compact-write`,
/// `compact-finish` — with the destination filled in when `--to` gave one.
///
/// An empty `--to` is refused here too, before step 1 rather than after it.
fn refuse_unattended_compact(
    is_tty: bool,
    source: &str,
    to: Option<&str>,
) -> Result<Option<String>> {
    let to = match to.map(str::trim) {
        Some("") => {
            return Err(TapectlError::Other(
                "--to was given an empty destination label".into(),
            ))
        }
        other => other.map(str::to_string),
    };
    if is_tty {
        return Ok(to);
    }
    let dest = to.as_deref().unwrap_or("<DEST>");
    Err(TapectlError::Other(format!(
        "volume compact refused: it reads \"{source}\" and writes the destination through \
         ONE drive, so someone has to swap cartridges between the two steps, and stdin is \
         not a terminal — there is nobody to do it or to say it is done. Nothing was read. \
         Run the three steps separately, which works unattended:\n    \
         tapectl volume compact-read {source}\n    \
         (unload \"{source}\", load the destination)\n    \
         tapectl volume compact-write --to {dest}\n    \
         tapectl volume compact-finish {source}"
    )))
}

/// One line of `volume compact`'s progress. Under `--json` it goes to stderr,
/// so stdout keeps to the one document (ADR-0012 item 212; finding U1), as
/// `collection run --init`'s interim line does; in text mode it is a
/// `println!` as before.
fn compact_say_to(
    json_output: bool,
    line: &str,
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
) {
    let _ = if json_output {
        writeln!(err, "{line}")
    } else {
        writeln!(out, "{line}")
    };
}

fn compact_say(json_output: bool, line: &str) {
    compact_say_to(
        json_output,
        line,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
}

/// The pause between `volume compact`'s step 1 and step 2: the operator
/// swaps cartridges, and the destination label is settled (issue #358).
///
/// **Always a pause, `--to` or not.** One `--device` serves both steps, so
/// the source is still in the drive when step 1 ends. With `--to` the
/// operator only confirms the swap (Enter); without it the one prompt is
/// both the swap and the label, as it always was (issue #146). An end of
/// input (Ctrl-D) is not a confirmed swap: nothing is written, and the
/// message says how to finish from the slices step 1 staged.
///
/// Never reads a non-terminal (ADR-0008's non-hanging rule; issue #146's
/// crux). `run` refuses that case before step 1 via
/// [`refuse_unattended_compact`], so this arm is the belt to its braces.
fn swap_to_destination(
    to: Option<&str>,
    source: &str,
    device: &str,
    json_output: bool,
) -> Result<String> {
    swap_to_destination_with(
        to,
        source,
        device,
        crate::cli::consent::stdin_is_terminal(),
        &mut |line| compact_say(json_output, line),
        || {
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            Ok(input)
        },
    )
}

/// [`swap_to_destination`] with the TTY answer and the read injected, so the
/// pause is provably taken and the non-interactive branch provably never
/// reads — the same testing discipline as `cli::consent::confirm_with`.
fn swap_to_destination_with(
    to: Option<&str>,
    source: &str,
    device: &str,
    is_tty: bool,
    say: &mut dyn FnMut(&str),
    read_answer: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let finish_later = |dest: &str| {
        format!(
            "the live slices of \"{source}\" are staged; to finish, load the destination and \
             run `tapectl volume compact-write --to {dest}`, then \
             `tapectl volume compact-finish {source}`"
        )
    };
    if !is_tty {
        return Err(TapectlError::Other(format!(
            "volume compact stopped before step 2: stdin is not a terminal, so nobody can swap \
             cartridges — {}",
            finish_later(to.unwrap_or("<DEST>"))
        )));
    }
    match to {
        Some(dest) => {
            say(&format!(
                "\nUnload \"{source}\" from {device} and load the destination \"{dest}\", then \
                 press Enter to write it (Ctrl-D stops here):"
            ));
            let answer = read_answer()?;
            if answer.is_empty() {
                return Err(TapectlError::Other(format!(
                    "volume compact stopped before step 2: no answer at the swap prompt — {}",
                    finish_later(dest)
                )));
            }
            Ok(dest.to_string())
        }
        None => {
            say(&format!(
                "\nUnload \"{source}\" from {device}, load the destination tape, and enter its \
                 volume label:"
            ));
            let input = read_answer()?;
            let label = input.trim();
            if label.is_empty() {
                return Err(TapectlError::Other(format!(
                    "no destination label provided — {}",
                    finish_later("<DEST>")
                )));
            }
            Ok(label.to_string())
        }
    }
}

/// ADR-0004 Tier 1: print the remaining-coverage evidence for every unit
/// `compact_finish` retired coverage for. Display-only, matching
/// `cli::volume::retire::print_retire_impact`'s evidence lines -- compaction
/// retires the source volume exactly like `volume retire` does.
fn print_compact_finish_evidence(report: &[recovery::CompactFinishReport]) {
    let now = chrono::Utc::now().naive_utc();
    for unit in report {
        if let Some(line) = crate::policy::evidence::describe(&unit.unit_name, &unit.evidence, now)
        {
            println!("  {line}");
        }
    }
}

/// JSON shape for `compact_finish`'s per-unit evidence, mirroring
/// `destructive::retire_impacts_json`'s `evidence`/`evidence_summary`
/// fields.
fn compact_finish_evidence_json(
    report: &[recovery::CompactFinishReport],
) -> Vec<serde_json::Value> {
    let now = chrono::Utc::now().naive_utc();
    report
        .iter()
        .map(|unit| {
            let evidence: Vec<serde_json::Value> = unit
                .evidence
                .iter()
                .map(crate::destructive::evidence_json)
                .collect();
            let evidence_summary =
                crate::policy::evidence::describe(&unit.unit_name, &unit.evidence, now);
            // `status`/`remaining_copies` are ADDITIVE (issue #147), and
            // named exactly as `destructive::retire_impacts_json` names the
            // same two facts — the shapes come from one derivation now, so
            // they should read alike.
            serde_json::json!({
                "unit": unit.unit_name,
                "status": unit.unit_status,
                "remaining_copies": unit.other_copies,
                "evidence": evidence,
                "evidence_summary": evidence_summary,
            })
        })
        .collect()
}

/// How an ERROR from `volume <command>` — anything `run` returns as `Err` —
/// maps to an exit code (issue #356, CTO ruling 2026-09-28).
///
/// `volume verify`'s exit status is a three-way contract (see
/// [`verify_exit_code`]) in which 2 means "the medium is proven bad and the
/// volume is quarantined". An error is never that: every one a verify stops
/// on — an unknown label, an empty drive, the wrong tape, a drive that
/// cannot read this generation, a front index that will not read, a store
/// error, `--dry-run` — happened before a verdict or instead of one, and
/// none of them touches the volume's condition. So a verify's errors exit
/// [`crate::error::EXIT_VERIFY_INCONCLUSIVE`], and 2 stays reachable only
/// through a quarantine. Every other volume subcommand keeps the ordinary
/// error code.
///
/// Decided from the parsed command, before it runs, so that `main` maps
/// every error the invocation can return — including the ones raised
/// before this module is reached (the database, the config) — and not only
/// those from the verify itself. A verify command line that does not parse
/// never gets this far; `main`'s `parse_error_exit_code` gives it 3 too.
pub fn error_contract(command: &VolumeCommands) -> crate::error::ErrorContract {
    match command {
        VolumeCommands::Verify { .. } => crate::error::ErrorContract::Verify,
        // ADR-0012, 2026-10-07 item 20 (issue #408): the write family's
        // one exit table. `compact` writes in its step 2.
        VolumeCommands::Write { .. }
        | VolumeCommands::Resume { .. }
        | VolumeCommands::CompactWrite { .. }
        | VolumeCommands::Compact { .. }
        | VolumeCommands::Rewrite { .. } => crate::error::ErrorContract::Write,
        _ => crate::error::ErrorContract::Ordinary,
    }
}

/// Decide the process exit code for `volume verify` from its report —
/// issue #45/H10 made a failing verify non-zero; issue #356 (CTO ruling,
/// 2026-09-28) split the failure in two, because its two outcomes have
/// opposite remedies (ADR-0012, the 2026-09-17 amendment):
///
/// - [`crate::error::EXIT_SUCCESS`] (0): every checked file matched.
/// - [`crate::error::EXIT_VERIFY_MEDIUM_BAD`] (2): at least one mismatch
///   PROVES THE MEDIUM BAD, so the volume's condition is — or, re-verified,
///   still is — `quarantined` and it no longer counts as a copy. Remedy:
///   another cartridge.
/// - [`crate::error::EXIT_VERIFY_INCONCLUSIVE`] (3): mismatches, none of
///   them medium evidence — a read or transport failure, "we could not read
///   it today", which is not "the bytes are gone". The volume is untouched.
///   Remedy: the drive, then verify again. Every ERROR a verify returns
///   exits 3 as well ([`error_contract`]).
///
/// Keyed on `report.quarantine`, the same field that drives the printed
/// summary and `--json`'s `quarantined`, so the exit code, the message and
/// the JSON can never disagree about which outcome this was. Until #356
/// both failures exited 2 and only `--json` told them apart; issue #234 had
/// declined a third code as "a CLI contract nobody asked for", and the
/// systemd timers' health ping and `first-run.sh` step 13 turned out to be
/// the ones asking.
fn verify_exit_code(report: &verify::VerifyReport) -> i32 {
    if report.quarantine.is_some() {
        crate::error::EXIT_VERIFY_MEDIUM_BAD
    } else if report.failed > 0 {
        crate::error::EXIT_VERIFY_INCONCLUSIVE
    } else {
        crate::error::EXIT_SUCCESS
    }
}

// ─────────────────────── `volume list` (issue #195) ───────────────────────

/// One row of `volume list`. `#[derive(Tabled, Serialize)]` per the C2b
/// discipline (`docs/design-errata.md`): the same struct backs the table and
/// `--json`, every table column is a JSON key, and the stored value is the
/// raw fact — `display_with` renders it for the table only.
#[derive(Tabled, Serialize)]
struct VolumeRow {
    #[tabled(rename = "LABEL")]
    label: String,
    #[tabled(rename = "STATUS")]
    status: String,
    /// `volumes.observed_condition` (ADR-0012's 2026-09-17 amendment, issue
    /// #242): "ok" or "quarantined". Since that amendment a quarantined
    /// volume can read `STATUS = "sealed"`, so this column carries the fact
    /// STATUS alone can no longer show.
    #[tabled(rename = "CONDITION")]
    condition: String,
    /// `volumes.media_type`: the generation `volume init` decided the
    /// medium is (ADR-0010, issue #482) -- the same key `volume info --json`
    /// uses for the column. Nullable in the schema (`None` for a row older
    /// than the column), rendered "—" in the table, `null` in `--json`.
    #[tabled(rename = "GENERATION", display_with = "display_generation")]
    media_type: Option<String>,
    /// `volumes.capacity_bytes`: the capacity `volume init` decided, once
    /// (ADR-0010 decision 3) -- raw bytes in `--json`, DECIMAL in the table
    /// (ADR-0012: cartridge capacities are decimal, data sizes binary).
    #[tabled(rename = "CAPACITY", display_with = "display_capacity")]
    capacity_bytes: i64,
    /// The cartridge this volume is bound to, by barcode
    /// (`cartridge_volumes`, ADR-0010). `None` for a volume `volume init`
    /// left unbound (no readable medium serial) — rendered "(unbound)",
    /// matching the vocabulary `volume/binding.rs` already uses for this
    /// state.
    #[tabled(rename = "CARTRIDGE", display_with = "display_cartridge")]
    cartridge: Option<String>,
    /// `volumes.location_id` is nullable and every imported volume has none
    /// (rule #3) — rendered "(not placed)", matching `cartridge.rs:315`'s
    /// wording for the same fact about a cartridge.
    #[tabled(rename = "LOCATION", display_with = "display_not_placed")]
    location: Option<String>,
    /// The worst (ADR-0012 per-version MIN) current coverage among the
    /// units this volume carries, via `policy::coverage::copy_count_expr` —
    /// never re-derived (rule #4). `None` when the volume carries no unit
    /// yet (e.g. freshly `initialized`), rendered "—": that is a different
    /// fact from a unit really having zero copies, which renders `0`.
    ///
    /// The header is "MIN COPIES", not "COPIES", deliberately. This is a
    /// fact about the least-covered UNIT on this tape, not about the tape:
    /// a volume is one physical object and "copies of a volume" is not a
    /// meaningful quantity. Under a bare "COPIES" header the cell reads as
    /// a property of the row it sits in — the exact failure #91 records,
    /// where a coverage string that was true beside its context asserted
    /// something false when read alone. The question this answers is "if I
    /// lose this tape, how thin does anything on it get".
    #[tabled(rename = "MIN COPIES", display_with = "display_copies")]
    copies: Option<i64>,
    /// This volume's own most recent PASSED FULL `verification_sessions`
    /// row (raw timestamp; `None` = never verified). A quick confirm or
    /// quick verify reads none of the volume's bytes and never counts
    /// (ADR-0012 2026-10-06 items 1 and 24); `volume info` lists every
    /// session with its type. Deliberately a fresh
    /// per-volume query rather than `policy::evidence` (see
    /// `remaining_coverage_evidence`'s doc): that module's queries are
    /// scoped to a UNIT's coverage across many volumes and would require a
    /// unit to correlate against, where this is a single volume's own
    /// verification history — a different question at a different
    /// granularity, so it is not "copying `audit.rs`'s trap," it is simply
    /// out of that module's scope.
    ///
    /// Rendered via `Self::display_verified` (not a plain field function)
    /// because the table cell also needs `copies`: a volume that has never
    /// carried any data renders "—" (verification is not yet a meaningful
    /// question), which must read as visibly different from "never" — a
    /// volume WITH data nobody has checked (rule #6).
    #[tabled(rename = "VERIFIED", display_with("Self::display_verified", self))]
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    verified: Option<String>,
}

impl VolumeRow {
    fn display_verified(&self) -> String {
        if self.copies.is_none() {
            "—".to_string()
        } else {
            crate::policy::evidence::compact_age(
                self.verified.as_deref(),
                chrono::Utc::now().naive_utc(),
            )
        }
    }
}

/// `(v2)` or `(v1, v2)`: the versions a `read-slices` run read (issue #474).
fn versions_phrase(versions: &[i64]) -> String {
    let named: Vec<String> = versions.iter().map(|v| format!("v{v}")).collect();
    format!("({})", named.join(", "))
}

fn display_generation(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "—".to_string())
}

fn display_capacity(bytes: &i64) -> String {
    crate::util::format_bytes_decimal(*bytes)
}

fn display_cartridge(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "(unbound)".to_string())
}

fn display_not_placed(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "(not placed)".to_string())
}

fn display_copies(v: &Option<i64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "—".to_string())
}

/// The pure half of [`display_verified`], taking `now` as a parameter so the
/// never-vs-aged rendering is deterministically testable (same split as
/// `policy::evidence::describe`). An unparseable stamp renders raw, matching
/// that module's honesty rule rather than silently reading as "never".
/// `volume list --json` shape (rule #7: raw values, the render functions are
/// table-only).
fn volume_rows_to_json(rows: &[VolumeRow]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap()
}

/// The query behind `volume list`, split out from the printing so the shape
/// is directly assertable in tests without capturing stdout (same pattern
/// as `cartridge_rows`/`report::copies_rows`).
///
/// Every status is returned by default (rule #2/#96) — the caller supplies
/// `status` only to narrow, and it is bound, never interpolated (issue
/// #110's precedent). `LEFT JOIN`s throughout: `cartridge_volumes`,
/// `cartridges` and `locations` are all optional facts about a volume (rules
/// #1/#3), so an unbound or unplaced volume must still appear rather than
/// vanish behind an inner join.
fn volume_rows(conn: &Connection, status: Option<&str>) -> Result<Vec<VolumeRow>> {
    let scope = crate::policy::coverage::CoverageQuery::current_unit("cu.id");
    let copy_expr = crate::policy::coverage::copy_count_expr(&scope);
    // "Copies" here is the WORST current coverage (ADR-0012: a unit is as
    // covered as its least-covered live version) among every unit this
    // volume carries ANY completed or range write for (#478: losing a tape
    // that holds a range thins its unit too) — not just its current
    // snapshot's writes, so a volume holding only a superseded version
    // still shows a real number rather than "—", which must mean "no data
    // at all" (a blank/initialized tape), a genuinely different fact.
    // `copy_count_expr` already folds the per-version MIN in per unit; the
    // outer `MIN` here takes the worst across the (possibly several) units
    // bin-packed onto this one volume.
    let mut sql = format!(
        "SELECT v.label, v.status, v.observed_condition, c.barcode, l.name,
                (SELECT MIN(per.copies) FROM (
                    SELECT DISTINCT cu.id, ({copy_expr}) AS copies
                    FROM writes cw2
                    JOIN stage_sets css2 ON css2.id = cw2.stage_set_id
                    JOIN snapshots cs2 ON cs2.id = css2.snapshot_id
                    JOIN units cu ON cu.id = cs2.unit_id
                    WHERE cw2.volume_id = v.id AND {holds_cw2}
                 ) per) AS copies,
                (SELECT MAX({dated}) FROM verification_sessions vs
                  WHERE vs.volume_id = v.id AND vs.outcome = 'passed'
                    AND vs.verify_type = 'full') AS last_verified,
                v.media_type, v.capacity_bytes
         FROM volumes v
         LEFT JOIN cartridge_volumes cv ON cv.volume_id = v.id
         LEFT JOIN cartridges c ON c.id = cv.cartridge_id
         LEFT JOIN locations l ON l.id = v.location_id",
        dated = crate::policy::evidence::full_readback_date("vs"),
        holds_cw2 = crate::policy::coverage::holds_slices("cw2")
    );
    if status.is_some() {
        sql.push_str(" WHERE v.status = ?1");
    }
    sql.push_str(" ORDER BY COALESCE(v.first_write, v.created_at) DESC, v.id DESC");

    let mut stmt = conn.prepare(&sql)?;
    let bound: Vec<&dyn rusqlite::types::ToSql> = match &status {
        Some(s) => vec![s],
        None => vec![],
    };
    let rows = stmt
        .query_map(bound.as_slice(), |row| {
            Ok(VolumeRow {
                label: row.get(0)?,
                status: row.get(1)?,
                condition: row.get(2)?,
                cartridge: row.get(3)?,
                location: row.get(4)?,
                copies: row.get(5)?,
                verified: row.get(6)?,
                media_type: row.get(7)?,
                capacity_bytes: row.get(8)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ─────────────────────── `volume info` (issue #195) ───────────────────────

/// One unit this volume carries, aggregated across every completed write of
/// it that landed on this volume (a unit can be written to the same volume
/// more than once, e.g. successive snapshots or a compaction destination).
#[derive(Debug, Clone, Serialize)]
struct UnitOnVolume {
    unit: String,
    tenant: String,
    /// The highest version of this unit carried by this volume.
    version: i64,
    bytes: i64,
}

/// One `writes` row: a record that a specific stage set was written to
/// this volume, regardless of outcome — `volume info` shows the write
/// history, not just the successes. Not a "receipt": that word means the
/// recipient list a stage set was encrypted to (CONTEXT.md, issue #361).
#[derive(Debug, Clone, Serialize)]
struct WriteRow {
    unit: String,
    version: i64,
    status: String,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    started_at: Option<String>,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    completed_at: Option<String>,
    num_slices: Option<i64>,
    bytes: Option<i64>,
}

/// One `verification_sessions` row. Every outcome is shown here (unlike
/// `VolumeRow::verified`, which is deliberately the latest PASSED full
/// session only) — a dossier's verification history is exactly the place a failed
/// or aborted attempt belongs.
#[derive(Debug, Clone, Serialize)]
struct VerificationRow {
    #[serde(serialize_with = "crate::render::json_time_ser")]
    started_at: String,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    completed_at: Option<String>,
    verify_type: String,
    outcome: String,
    slices_checked: i64,
    slices_passed: i64,
    slices_failed: i64,
}

/// One recorded warehouse deposit (ADR-0006) of this volume's bytes — its
/// own evidence class, never folded into a copy count (rule #5).
#[derive(Debug, Clone, Serialize)]
struct DepositRow {
    location: String,
    #[serde(serialize_with = "crate::render::json_time_ser")]
    deposited_at: String,
    receipt: Option<String>,
    storage_class: Option<String>,
    notes: Option<String>,
}

/// The dossier behind `volume info`. One struct backs both the plain-text
/// print and `--json` (rule #7): nothing is computed twice, so the two
/// renderings cannot drift apart.
///
/// Summarised by default (rule #8 / issue #195: the design probe models
/// ~280 units per cartridge) — `unit_count`/`unit_total_bytes`/`tenants`/
/// `largest_units` are always populated; `units` is `Some` only when
/// `--units` asked for the full list.
#[derive(Debug, Serialize)]
struct VolumeInfo {
    label: String,
    status: String,
    /// `volumes.observed_condition` (ADR-0012's 2026-09-17 amendment, issue
    /// #242): "ok" or "quarantined" — see `VolumeRow::condition`'s doc for
    /// why `status` alone can no longer show this fact.
    condition: String,
    backend_type: String,
    backend_name: String,
    media_type: Option<String>,
    capacity_bytes: i64,
    bytes_written: i64,
    location: Option<String>,
    cartridge_barcode: Option<String>,
    cartridge_serial: Option<String>,
    #[serde(serialize_with = "crate::render::json_time_ser")]
    created_at: String,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    first_write: Option<String>,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    last_write: Option<String>,
    /// When this volume's own seal was written (`volumes.sealed_at`,
    /// migration 018): set once by the write session's `seal()` and never
    /// cleared, so it is set on a volume whose confirm did not finish, or
    /// whose session was then aborted — the fact `volume resume`'s
    /// re-confirmation of an aborted session turns on (ADR-0012
    /// 2026-09-23), and that `scripts/first-run.sh` step 13 reads.
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    sealed_at: Option<String>,
    /// Whether the drive checked the write with Logical Block Protection
    /// (#388, migration 041, `volumes.write_lbp`; ADR-0012 items 161, 165):
    /// `"on"` when every run of the write session had it armed, `"off"` when
    /// none did, `"mixed"` when the runs differed. `None` when not recorded:
    /// written before tapectl 1.7.2, rebuilt from tape (which does not say),
    /// or nothing written yet — never "off".
    write_lbp: Option<String>,
    /// Why LBP did not run (`"off"`), or which run lacked it (`"mixed"`);
    /// `None` when `"on"` or not recorded.
    write_lbp_note: Option<String>,
    /// Where a short tape ended (#420, `volumes.ended_after`): its seal says
    /// the tape ends after this file. `None` on a full seal and on a volume
    /// not sealed.
    ended_after: Option<i64>,
    /// The units this volume holds as a range (#478, `writes.status =
    /// 'range'`), each with the run of its slices written here: not a copy
    /// on its own (ADR-0012 item 127). Empty when it holds none.
    range_units: Vec<recorded::RecordedRange>,
    notes: Option<String>,
    unit_count: i64,
    unit_total_bytes: i64,
    tenants: Vec<String>,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    units_first_seen: Option<String>,
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    units_last_seen: Option<String>,
    /// The largest few units by bytes carried (top 5), shown regardless of
    /// `--units` so the summary is never empty just because the full list
    /// was not requested.
    largest_units: Vec<UnitOnVolume>,
    /// Every unit carried, only when `--units` was passed.
    units: Option<Vec<UnitOnVolume>>,
    writes: Vec<WriteRow>,
    verifications: Vec<VerificationRow>,
    deposits: Vec<DepositRow>,
    /// Each recorded write's feed ratio, newest first (issue #439): native
    /// tape bytes per data byte sent, with the verdict it was judged by.
    /// Empty when the drive gave no reading, and an older write has none.
    feed_ratios: Vec<crate::cli::report::FeedRatioRow>,
    /// The phases of the most recent write, resume, verify or read session
    /// recorded against this volume (issue #386, migration 028). Human
    /// output only: `--json`'s shape is unchanged.
    #[serde(skip)]
    phase_timings: Vec<crate::db::phase_timings::PhaseRow>,
}

impl VolumeInfo {
    /// The Status line ([`render_status_line`]).
    fn status_line(&self) -> String {
        render_status_line(
            &self.status,
            self.sealed_at.as_deref(),
            self.writes.iter().map(|w| w.status.as_str()),
        )
    }

    /// The write-check line ([`render_write_check_line`]); a volume with
    /// neither a write nor a seal recorded has had nothing written yet.
    fn write_check_line(&self) -> String {
        render_write_check_line(
            self.write_lbp.as_deref(),
            self.write_lbp_note.as_deref(),
            self.first_write.is_some() || self.sealed_at.is_some(),
        )
    }
}

/// How many of a volume's largest units are named in the summary before
/// `--units` is needed to see the rest.
const VOLUME_INFO_SUMMARY_UNITS: usize = 5;

/// Gather the `volume info` dossier for `label`. Catalog-only (rule #1): no
/// tape device, no `Store`, no `media_detect` — every field comes from the
/// database as it was last recorded (rule #8 in the issue: "last known,
/// never live").
fn volume_info(conn: &Connection, label: &str, include_units: bool) -> Result<VolumeInfo> {
    use crate::error::TapectlError;

    #[allow(clippy::type_complexity)]
    let (
        vol_id,
        status,
        condition,
        backend_type,
        backend_name,
        media_type,
        capacity_bytes,
        bytes_written,
        created_at,
        first_write,
        last_write,
        notes,
        location,
        cartridge_barcode,
        cartridge_serial,
    ): (
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
        i64,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            // LEFT JOINs throughout: a freshly initialized volume has no
            // cartridge_volumes/location row yet, and it must still be
            // inspectable (mirrors `cartridge info`'s LEFT JOIN for the
            // same reason).
            // `first_write` is when the first write BEGAN (issue #392),
            // read from the writes themselves: a volume written before that
            // fix stored its first write's completion there instead.
            "SELECT v.id, v.status, v.observed_condition, v.backend_type, v.backend_name,
                    v.media_type, v.capacity_bytes, v.bytes_written, v.created_at,
                    COALESCE((SELECT MIN(w.started_at) FROM writes w WHERE w.volume_id = v.id),
                             v.first_write),
                    v.last_write, v.notes, l.name, c.barcode, c.serial_number
             FROM volumes v
             LEFT JOIN locations l ON l.id = v.location_id
             LEFT JOIN cartridge_volumes cv ON cv.volume_id = v.id
             LEFT JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE v.label = ?1",
            rusqlite::params![label],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                    row.get(14)?,
                ))
            },
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || TapectlError::VolumeNotFound(label.to_string()))
        })?;

    // The write check (#388) rides on this statement, so `volume info` sends
    // no more statements than it did (`tests/catalog_budget.rs`).
    let (sealed_at, ended_after, write_lbp, write_lbp_note): (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = conn.query_row(
        "SELECT sealed_at, ended_after, write_lbp, write_lbp_note FROM volumes WHERE id = ?1",
        rusqlite::params![vol_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let range_units = recorded::recorded_ranges(conn, label)?;

    // Units carried: one row per unit, aggregated across every completed
    // write of it that landed on THIS volume. Sorted largest-first so the
    // summary's "top few" is just this list's head.
    let mut units_stmt = conn.prepare(
        "SELECT u.name, t.name, MAX(s.version),
                COALESCE(SUM(ss.total_encrypted_size), 0),
                MIN(s.created_at), MAX(s.created_at)
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         JOIN tenants t ON t.id = u.tenant_id
         WHERE w.volume_id = ?1 AND w.status = 'completed'
         GROUP BY u.id
         ORDER BY 4 DESC, u.name",
    )?;
    #[allow(clippy::type_complexity)]
    let unit_rows: Vec<(String, String, i64, i64, Option<String>, Option<String>)> = units_stmt
        .query_map(rusqlite::params![vol_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let unit_count = unit_rows.len() as i64;
    let unit_total_bytes = unit_rows.iter().map(|(_, _, _, bytes, _, _)| bytes).sum();
    let mut tenants: Vec<String> = unit_rows
        .iter()
        .map(|(_, tenant, ..)| tenant.clone())
        .collect();
    tenants.sort();
    tenants.dedup();
    let units_first_seen = unit_rows
        .iter()
        .filter_map(|(_, _, _, _, first, _)| first.clone())
        .min();
    let units_last_seen = unit_rows
        .iter()
        .filter_map(|(_, _, _, _, _, last)| last.clone())
        .max();
    let all_units: Vec<UnitOnVolume> = unit_rows
        .into_iter()
        .map(|(unit, tenant, version, bytes, _, _)| UnitOnVolume {
            unit,
            tenant,
            version,
            bytes,
        })
        .collect();
    let largest_units: Vec<UnitOnVolume> = all_units
        .iter()
        .take(VOLUME_INFO_SUMMARY_UNITS)
        .cloned()
        .collect();
    let units = if include_units { Some(all_units) } else { None };

    // Writes: every write of this volume, whatever its outcome —
    // this is the history, not the coverage derivation.
    let mut writes_stmt = conn.prepare(
        "SELECT u.name, s.version, w.status, w.started_at, w.completed_at,
                ss.num_slices, ss.total_encrypted_size
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE w.volume_id = ?1
         ORDER BY w.completed_at DESC, w.id DESC",
    )?;
    let writes: Vec<WriteRow> = writes_stmt
        .query_map(rusqlite::params![vol_id], |row| {
            Ok(WriteRow {
                unit: row.get(0)?,
                version: row.get(1)?,
                status: row.get(2)?,
                started_at: row.get(3)?,
                completed_at: row.get(4)?,
                num_slices: row.get(5)?,
                bytes: row.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // Verification history: every session, every outcome (unlike
    // `VolumeRow::verified`, which is the latest PASSED full one only).
    // Newest recorded first, by id: a continued full readback is dated from
    // its oldest read (ADR-0012 2026-10-07 item 1), which can be older than
    // the interrupted sessions it continued, so `started_at` would sort the
    // one that concluded below them.
    let mut verify_stmt = conn.prepare(
        "SELECT started_at, completed_at, verify_type, outcome,
                slices_checked, slices_passed, slices_failed
         FROM verification_sessions
         WHERE volume_id = ?1
         ORDER BY id DESC",
    )?;
    let verifications: Vec<VerificationRow> = verify_stmt
        .query_map(rusqlite::params![vol_id], |row| {
            Ok(VerificationRow {
                started_at: row.get(0)?,
                completed_at: row.get(1)?,
                verify_type: row.get(2)?,
                outcome: row.get(3)?,
                slices_checked: row.get(4)?,
                slices_passed: row.get(5)?,
                slices_failed: row.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // Warehouse deposits (ADR-0006): their own evidence class, listed by
    // name, never folded into a copy count.
    let mut deposit_stmt = conn.prepare(
        "SELECT l.name, d.deposited_at, d.receipt, d.storage_class, d.notes
         FROM volume_deposits d
         JOIN locations l ON l.id = d.location_id
         WHERE d.volume_id = ?1
         ORDER BY d.deposited_at",
    )?;
    let deposits: Vec<DepositRow> = deposit_stmt
        .query_map(rusqlite::params![vol_id], |row| {
            Ok(DepositRow {
                location: row.get(0)?,
                deposited_at: row.get(1)?,
                receipt: row.get(2)?,
                storage_class: row.get(3)?,
                notes: row.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(VolumeInfo {
        label: label.to_string(),
        status,
        condition,
        backend_type,
        backend_name,
        media_type,
        capacity_bytes,
        bytes_written,
        location,
        cartridge_barcode,
        cartridge_serial,
        created_at,
        first_write,
        last_write,
        sealed_at,
        write_lbp,
        write_lbp_note,
        ended_after,
        range_units,
        notes,
        unit_count,
        unit_total_bytes,
        tenants,
        units_first_seen,
        units_last_seen,
        largest_units,
        units,
        writes,
        verifications,
        deposits,
        feed_ratios: crate::cli::report::feed_ratio_rows(conn, Some(label))?,
        phase_timings: crate::db::phase_timings::latest_for_volume(conn, vol_id)?,
    })
}

/// `volume info`'s write-history section, one line per `writes` row under
/// a "Writes:" heading — "Write receipts:" until issue #361 ("receipt"
/// means the recipient list a stage set was encrypted to). Rendered to a
/// string so both the empty and the populated heading are testable.
fn render_write_history(writes: &[WriteRow]) -> String {
    if writes.is_empty() {
        return "Writes: none\n".to_string();
    }
    let mut out = String::from("Writes:\n");
    for w in writes {
        out.push_str(&format!(
            "    {} v{}: {} ({})\n",
            w.unit,
            w.version,
            w.status,
            w.completed_at
                .as_deref()
                .map(crate::render::table_time)
                .unwrap_or_else(|| "not completed".to_string()),
        ));
    }
    out
}

/// `volume verify`'s line about the write figures it recorded (ADR-0012
/// 2026-10-07 item 33, issue #423), or withheld.
fn figures_message(label: &str, figures: &crate::volume::figures::Figures) -> String {
    use crate::volume::figures::Figures;
    match figures {
        Figures::Recorded(changes) => format!(
            "volume \"{label}\": recorded the write figures it was missing or had wrong: {}",
            changes.join("; ")
        ),
        Figures::Withheld(why) => format!(
            "volume \"{label}\": its write figures are missing or wrong, and were NOT recorded: \
             {why}. The verify itself passed."
        ),
    }
}

/// `volume verify --json`'s `figures` key: `{"recorded": [...]}`,
/// `{"withheld": "<why>"}`, or `null`.
fn figures_json(figures: Option<&crate::volume::figures::Figures>) -> serde_json::Value {
    use crate::volume::figures::Figures;
    match figures {
        None => serde_json::Value::Null,
        Some(Figures::Recorded(changes)) => serde_json::json!({ "recorded": changes }),
        Some(Figures::Withheld(why)) => serde_json::json!({ "withheld": why }),
    }
}

/// `volume info`'s two write-date lines (issue #392): when the first write
/// began and when the last one completed, each line saying which.
fn render_write_span(first_write: Option<&str>, last_write: Option<&str>) -> String {
    let first = first_write
        .map(|t| format!("{} (started)", crate::render::table_time(t)))
        .unwrap_or_else(|| "(never written)".to_string());
    let last = last_write
        .map(|t| format!("{} (completed)", crate::render::table_time(t)))
        .unwrap_or_else(|| "(never written)".to_string());
    format!("  First write: {first}\n  Last write:  {last}\n")
}

/// `volume info`'s Status line: the stored status, and, on an `initialized`
/// volume with a write session recorded, where that session stands (ADR-0012
/// item 220) — so a sealed tape whose confirm is still owed reads `initialized
/// — sealed, confirm pending`, never `initialized` beside a `Sealed:` time.
/// Derived from `volumes.sealed_at` and the `writes` rows `volume info`
/// already reads, so it sends no statement of its own; `volumes.status` and
/// `--json`'s `status` are the stored value, unchanged.
fn render_status_line<'s>(
    status: &str,
    sealed_at: Option<&str>,
    writes: impl IntoIterator<Item = &'s str>,
) -> String {
    match session_state(status, sealed_at.is_some(), writes) {
        Some(state) => format!("  Status:      {status} — {state}"),
        None => format!("  Status:      {status}"),
    }
}

/// Where an `initialized` volume's write session stands, from its seal and
/// its `writes` rows' statuses; `None` for any other status, and for an
/// `initialized` volume with nothing recorded to say.
fn session_state<'s>(
    status: &str,
    sealed: bool,
    writes: impl IntoIterator<Item = &'s str>,
) -> Option<&'static str> {
    if status != "initialized" {
        return None;
    }
    let statuses: Vec<&str> = writes.into_iter().collect();
    let has = |s: &str| statuses.contains(&s);
    let open = has("planned") || has("in_progress") || has("interrupted");
    Some(match (sealed, open) {
        (true, true) => "sealed, confirm pending",
        (true, false) if has("aborted") => "sealed, write session aborted",
        (false, _) if has("in_progress") => "write in progress, not sealed",
        (false, _) if has("interrupted") => "write interrupted, not sealed",
        (false, _) if has("planned") => "write planned, nothing on the tape yet",
        (false, false) if has("aborted") => "write aborted, not sealed",
        _ => return None,
    })
}

/// `volume info`'s seal line (issue #305): `volumes.sealed_at`, which `--json`
/// carried and the human output never printed — on a rebuilt volume it is
/// the seal marker's own date, the one thing the tape says about when its
/// write finished. A volume that recorded none says so.
fn render_sealed_line(sealed_at: Option<&str>) -> String {
    format!(
        "  Sealed:      {}",
        sealed_at
            .map(crate::render::table_time)
            .unwrap_or_else(|| "(no seal recorded)".to_string())
    )
}

/// `volume info`'s write-check line (#388; ADR-0012 items 161, 165): whether
/// the drive checked tapectl's CRC on every block of the write
/// (`volumes.write_lbp`, merged across the write session's runs), with the
/// reason when it did not. Not recorded (`None`) is never "off": the volume
/// was written before tapectl 1.7.2 used Logical Block Protection, or
/// rebuilt from tape, which does not say — or, with no write recorded
/// (`written` false), nothing has been written yet.
fn render_write_check_line(write_lbp: Option<&str>, note: Option<&str>, written: bool) -> String {
    let why = note.unwrap_or("no reason recorded");
    let check: String = match write_lbp {
        Some("on") => {
            "Logical Block Protection on every block (the drive checked tapectl's CRC)".into()
        }
        Some("off") => format!(
            "none (Logical Block Protection did not run: {why}); as strong as a write by \
             tapectl 1.7.1"
        ),
        Some("mixed") => format!("Logical Block Protection on part of the write ({why})"),
        Some(other) => format!("{other} ({why})"),
        None if written => WRITE_CHECK_NOT_RECORDED.into(),
        None => "none yet (no write recorded)".into(),
    };
    format!("  Write check: {check}")
}

/// [`render_write_check_line`]'s words for a volume written with no record
/// of the check.
const WRITE_CHECK_NOT_RECORDED: &str =
    "not recorded (written before tapectl 1.7.2, or rebuilt from tape, which does not say)";

/// `volume info`'s ending line (#490): on a tape that sealed short, where it
/// ended. `None` for any other volume. The units the plan listed and the seal
/// withdrew leave no row (ADR-0012 item 288); the ranges are the next line.
fn render_ending_line(ended_after: Option<i64>, whole_units: i64) -> Option<String> {
    let k = ended_after?;
    let none_whole = if whole_units == 0 {
        "; no unit is wholly on this tape"
    } else {
        ""
    };
    Some(format!(
        "  Ended short: after tape file {k}, at the drive's early warning{none_whole}"
    ))
}

/// `volume info`'s range line (#478): the units this volume holds as a
/// range, each with its run of slices. Not "Units carried", which counts
/// whole copies: a range is a copy only together with the tapes that hold
/// the unit's other slices (ADR-0012 item 127). `None` when it holds none.
fn render_range_line(ranges: &[recorded::RecordedRange]) -> Option<String> {
    (!ranges.is_empty()).then(|| {
        format!(
            "  Ranges:      {} (unbroken stretches of a unit's slices, each a copy only with the \
             tapes that hold the rest)",
            ranges
                .iter()
                .map(recorded::RecordedRange::describe)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// `volume info`'s verification-history section, one line per session.
/// Both ends of each verify are printed and named (issue #392): this showed
/// the start alone while `report verify-status` showed the completion, so
/// one verify read as two different times.
fn render_verification_history(verifications: &[VerificationRow]) -> String {
    if verifications.is_empty() {
        return "Verification history: never verified\n".to_string();
    }
    let mut out = String::from("Verification history:\n");
    for v in verifications {
        out.push_str(&format!(
            "    [{}] {}: started {}, completed {} ({}/{} tape files passed)\n",
            v.verify_type,
            // OQ19: a verdict word, coloured on a terminal only.
            crate::render::verdict(&v.outcome),
            crate::render::table_time(&v.started_at),
            v.completed_at
                .as_deref()
                .map(crate::render::table_time)
                .unwrap_or_else(|| "(not completed)".to_string()),
            v.slices_passed,
            v.slices_checked,
        ));
    }
    out
}

fn print_volume_info(info: &VolumeInfo) {
    println!("Volume: {}", info.label);
    println!("{}", info.status_line());
    // Issue #242: since a quarantined volume can read Status "sealed", the
    // condition is a separate, always-shown line rather than folded into
    // Status's text.
    println!("  Condition:   {}", info.condition);
    // ADR-0012 item 208: the CLI says "drive" (the JSON keeps its keys).
    println!(
        "  Drive:       {} ({})",
        info.backend_name, info.backend_type
    );
    println!(
        "  Media:       {}",
        info.media_type.as_deref().unwrap_or("(unknown)")
    );
    // Issue #204: `capacity_bytes` is decimal by ADR-0012 ruling and stored
    // decimal (the generation table's LTO-6 = 2_500_000_000_000) — dividing
    // it by 1024^3 and calling the result GB, as this line used to, was the
    // same class of wrong number `cartridge info` had (an ~7% understate),
    // not just a mislabeling. `format_capacity_progress` renders the
    // written side binary (a measured data size) and the capacity side
    // decimal (a marketed figure) from the shared, tested helper, so the
    // two cannot silently converge on one wrong unit again.
    println!(
        "  Capacity:    {}",
        crate::util::format_capacity_progress(info.bytes_written, info.capacity_bytes)
    );
    println!(
        "  Cartridge:   {}",
        info.cartridge_barcode.as_deref().unwrap_or("(unbound)")
    );
    if let Some(serial) = &info.cartridge_serial {
        println!("               serial {serial}");
    }
    println!(
        "  Location:    {}",
        info.location.as_deref().unwrap_or("(not placed)")
    );
    println!(
        "  Created:     {}",
        crate::render::table_time(&info.created_at)
    );
    print!(
        "{}",
        render_write_span(info.first_write.as_deref(), info.last_write.as_deref())
    );
    println!("{}", render_sealed_line(info.sealed_at.as_deref()));
    println!("{}", info.write_check_line());
    if let Some(ending) = render_ending_line(info.ended_after, info.unit_count) {
        println!("{ending}");
    }
    if let Some(ranges) = render_range_line(&info.range_units) {
        println!("{ranges}");
    }
    print!(
        "{}",
        crate::cli::report::render_feed_ratio_lines(&info.feed_ratios, info.last_write.is_some())
    );
    if let Some(notes) = &info.notes {
        println!("  Notes:       {notes}");
    }

    println!();
    if info.unit_count == 0 {
        println!("Units carried: none");
    } else {
        println!(
            "Units carried: {} ({} across {}{})",
            info.unit_count,
            crate::util::format_bytes_binary(info.unit_total_bytes),
            crate::render::plural(info.tenants.len() as i64, "tenant", "tenants"),
            match (&info.units_first_seen, &info.units_last_seen) {
                (Some(a), Some(b)) if a != b => format!(
                    ", {} .. {}",
                    crate::render::table_time(a),
                    crate::render::table_time(b)
                ),
                (Some(a), _) => format!(", {}", crate::render::table_time(a)),
                _ => String::new(),
            },
        );
        let shown = info.units.as_deref().unwrap_or(&info.largest_units);
        for u in shown {
            println!(
                "    {} v{} ({}) — {}",
                u.unit,
                u.version,
                u.tenant,
                crate::util::format_bytes_binary(u.bytes),
            );
        }
        if info.units.is_none() && info.unit_count as usize > shown.len() {
            println!(
                "    ... and {} more (use --units to list all of them)",
                info.unit_count as usize - shown.len()
            );
        }
    }

    println!();
    print!("{}", render_write_history(&info.writes));

    println!();
    print!("{}", render_verification_history(&info.verifications));

    println!();
    if info.deposits.is_empty() {
        println!("Warehouse deposits: none");
    } else {
        println!("Warehouse deposits:");
        for d in &info.deposits {
            println!(
                "    {} ({}){}",
                d.location,
                crate::render::table_time(&d.deposited_at),
                d.receipt
                    .as_deref()
                    .map(|r| format!(", receipt {r}"))
                    .unwrap_or_default(),
            );
        }
    }

    // Issue #386: where the last session's time went.
    if !info.phase_timings.is_empty() {
        println!();
        print!("{}", crate::db::phase_timings::render(&info.phase_timings));
    }
}

/// One `volume plan` row: a staged stage set, and — under `--policy-aware`
/// — what its unit falls short of, when it does.
#[derive(Debug)]
struct PlanRow {
    unit: String,
    version: i64,
    slices: Option<i64>,
    size: Option<i64>,
    finding: Option<String>,
}

/// How many copies `volume plan` and `collection plan` plan, and why
/// (ADR-0012 item 220, OQ26; item 347 Q26, finding U9).
pub(crate) struct PlanCopies {
    pub(crate) copies: i64,
    /// `--copies` was given, and is the number.
    given: bool,
    /// The planned unit whose copy floor is the number, the largest among
    /// them; `None` when `--copies` was given, or nothing is planned.
    pub(crate) floor_of: Option<String>,
}

impl PlanCopies {
    /// `copies_from` in `--json`.
    pub(crate) fn from(&self) -> &'static str {
        if self.given {
            "--copies"
        } else {
            "copy floor"
        }
    }

    /// The plan's heading, inside its parentheses: the number and what it
    /// is.
    fn describe(&self) -> String {
        self.describe_among("staged")
    }

    /// [`PlanCopies::describe`], the units planned called `kind` units
    /// ("staged" for `volume plan`, "planned" for `collection plan`).
    pub(crate) fn describe_among(&self, kind: &str) -> String {
        let n = crate::render::plural(self.copies, "copy", "copies");
        match (&self.floor_of, self.given) {
            (_, true) => format!("{n}, as --copies asks"),
            (Some(unit), false) => format!(
                "{n}: the copy floor of {unit}, the largest among the {kind} units; --copies \
                 plans another number"
            ),
            (None, false) => format!(
                "{n}: no {kind} unit's copy floor could be read (its policy does not resolve); \
                 --copies plans another number"
            ),
        }
    }
}

/// `volume plan`'s copies (ADR-0012 item 220, OQ26): `--copies` when given,
/// else the largest copy floor among the units of `rows` (the staged sets it
/// plans), through the one copy-floor rule (`coverage::copy_floor` of the
/// resolved policy's `copy_floor_base`, as `stage clean` retains by). A unit
/// whose policy does not resolve has no floor to give and is passed over
/// (`--policy-aware` names it); ties go to the unit listed first. With
/// nothing staged there is nothing to plan, and the number is 1.
fn plan_copies(
    conn: &Connection,
    config: &Config,
    rows: &[PlanRow],
    given: Option<i64>,
) -> Result<PlanCopies> {
    plan_copies_of(conn, config, rows.iter().map(|r| r.unit.as_str()), given)
}

/// [`plan_copies`] over the planned units named by `units`, in order:
/// `--copies` when given, else the largest copy floor among them (ties to
/// the first), 1 with none to read. `collection plan` asks it of its
/// batches' units (finding U9).
pub(crate) fn plan_copies_of<'a>(
    conn: &Connection,
    config: &Config,
    units: impl IntoIterator<Item = &'a str>,
    given: Option<i64>,
) -> Result<PlanCopies> {
    if let Some(copies) = given {
        return Ok(PlanCopies {
            copies,
            given: true,
            floor_of: None,
        });
    }
    let mut largest: Option<(i64, &str)> = None;
    let mut seen = std::collections::HashSet::new();
    for name in units {
        if !seen.insert(name) {
            continue;
        }
        let Some(unit) = crate::db::queries::get_unit_by_name(conn, name)? else {
            continue;
        };
        let resolved = match crate::policy::resolve(conn, config, &unit) {
            Ok(resolved) => resolved,
            Err(TapectlError::PolicyUnresolvable { .. }) => continue,
            Err(e) => return Err(e),
        };
        let floor =
            crate::policy::coverage::copy_floor(config, resolved.copy_floor_base(), &unit.status);
        if largest.is_none_or(|(most, _)| floor > most) {
            largest = Some((floor, name));
        }
    }
    Ok(match largest {
        Some((copies, unit)) => PlanCopies {
            copies,
            given: false,
            floor_of: Some(unit.to_string()),
        },
        None => PlanCopies {
            copies: 1,
            given: false,
            floor_of: None,
        },
    })
}

/// `volume plan`'s rows: every `'staged'` stage set, largest first. With
/// `policy_aware` (ADR-0012 2026-10-07 item 26, issue #144), the rows whose
/// unit falls short of its policy on the audit's own terms
/// (`coverage::Shortfall`: too few copies, a required location with no
/// copy) come first, each carrying the shortfall, and the rest after, the
/// size order kept within each group; a unit whose policy cannot be
/// resolved is in the first group, the error its finding. It orders a
/// listing: `volume write` selects every staged set regardless
/// (`find_staged_data`), so here there is no selection for the flag to
/// change.
/// `volume plan`'s line about the cross-volume index (#418 R4): the index is
/// in every envelope, and every envelope is on the tape twice (§1.3), so about
/// twice its plaintext size, counted by the capacity gate with every other
/// file. Said to be an estimate, with why (see [`planned_index_bytes`]).
fn plan_index_line(index: i64) -> String {
    format!(
        "cross-volume index: about {} per tape, {} on it with the envelope backups \
         (an estimate: all of the above on one tape, as the catalog stands now)",
        crate::util::format_bytes_binary(index),
        crate::util::format_bytes_binary(2 * index),
    )
}

/// The size, in bytes, of the cross-volume index (`volume-format-v3.md`
/// §1.5) that a write of everything now staged would put in each copy of the
/// envelopes, before tar and age overhead: the real generator, run into a sink
/// ([`crate::volume::index::measure`]), so every listed version's paths are
/// read once but nothing is written to disk.
///
/// **An estimate**, three ways: there is no volume yet, so this tape's row is
/// written with a typical label, uuid and serial; every staged set is counted
/// as if it were on one tape (`volume write` would put them on as many as the
/// plan says); and the index is as of this moment, growing with the archive.
fn planned_index_bytes(
    conn: &Connection,
    config: &Config,
    generation: Option<&str>,
    device: Option<&str>,
) -> Result<i64> {
    let stage_sets: Vec<i64> = conn
        .prepare("SELECT id FROM stage_sets WHERE status = 'staged' ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    // The medium it would be written to names the generation File 0 says;
    // fall back to a typical figure when no drive is configured to ask.
    let generation = generation
        .map(str::to_string)
        .or_else(|| {
            // By configuration alone (ADR-0012 item 214): nothing is opened.
            crate::config::resolve_planning_backend(config, device)
                .ok()
                .map(|b| b.generation.clone())
        })
        .unwrap_or_else(|| "LTO-6".to_string());
    let measured = crate::volume::index::measure(
        conn,
        &crate::policy::coverage::IndexThisTape {
            label: "L6-0000",
            uuid: "00000000-0000-0000-0000-000000000000",
            cartridge_serial: "00000000",
            generation: &generation,
        },
        &stage_sets,
    )?;
    Ok(measured.total_bytes() as i64)
}

/// `volume verify`'s line per mismatch, with its classification (issue
/// #234): without it the operator has to know which kind names are
/// quarantine-grade to read the summary below them. The classification is
/// the verdict's own ([`verify::VerifyReport::proves_medium_bad`]): on a
/// verify whose seal and catalog disagree about where the tape ended (#420)
/// every line says "not medium evidence", as the verify quarantined nothing.
fn verify_mismatch_lines(report: &verify::VerifyReport) -> Vec<String> {
    report
        .mismatches
        .iter()
        .map(|m| {
            let verdict = if report.proves_medium_bad(m) {
                "proves the medium is bad"
            } else {
                "not medium evidence"
            };
            format!(
                "    position {}: {} ({verdict}) — expected {}, found {}",
                m.position,
                m.kind.label(),
                m.expected,
                m.actual
            )
        })
        .collect()
}

/// `volume verify --json`'s `mismatches` array: the FULL evidence (issue
/// #142), including the metadata-position mismatches `verification_results`
/// cannot store a row for, and per mismatch which side of ADR-0012's line it
/// falls on (issue #234), so a script can tell "this tape is bad" from "this
/// drive could not read it" without a kind allow-list of its own that would
/// drift — by the verdict's own classification, so `proves_medium_bad` is
/// false throughout when the seal and the catalog disagree about where the
/// tape ended (#420).
fn verify_mismatches_json(report: &verify::VerifyReport) -> Vec<serde_json::Value> {
    report
        .mismatches
        .iter()
        .map(|m| {
            serde_json::json!({
                "position": m.position,
                "kind": m.kind.label(),
                "expected": m.expected,
                "actual": m.actual,
                "proves_medium_bad": report.proves_medium_bad(m),
            })
        })
        .collect()
}

/// `volume plan`'s line for the plan bound (ADR-0012 items 113, 288 and
/// 289): none when the drive declares no `post_warning_bytes` (the plan stops
/// at the fill ceiling, at the last slice that fits); otherwise how far a
/// write may plan past the ceiling. The units a write plans there are the
/// plan order's below ([`plan_span_lines`]).
fn plan_bound_lines(tape: &crate::config::TapeBudget) -> Vec<String> {
    let Some(bound) = tape.plan_bound_bytes else {
        return Vec::new();
    };
    let dec = |b: u64| crate::util::format_bytes_decimal(i64::try_from(b).unwrap_or(i64::MAX));
    vec![format!(
        "past the fill ceiling: a write may plan up to {} ({bound} bytes), the cartridge's \
         nominal capacity, because the drive declares post_warning_bytes (ADR-0012 items 113 \
         and 289); the set that carries the plan past the ceiling is planned to its end, the \
         tape may end inside it, and the rest of it continues on the next cartridge",
        dec(bound)
    )]
}

/// The plan order `volume plan` shows when a staged unit may span (#478,
/// `layout-session.md` "The plan order"), against the planned generation's
/// tape budget: `None` when no staged set may span (the output is then
/// 1.6.0's) or there is neither a drive configured nor `--generation` to
/// plan against; `Err` carries the refusal a write of the batch would raise
/// from the catalog. The drive is resolved by its configuration alone and
/// never opened (ADR-0012 item 214).
fn plan_span_preview(
    conn: &Connection,
    config: &Config,
    generation: Option<&str>,
    device: Option<&str>,
) -> Option<std::result::Result<write::PlanPreview, String>> {
    let backend = crate::config::resolve_planning_backend(config, device).ok()?;
    let tape = backend.planning_tape_budget(generation).ok()?;
    match write::plan_preview(
        conn,
        config,
        tape.bytes,
        tape.plan_bound_bytes,
        DEFAULT_BLOCK_SIZE as u64,
    ) {
        Ok(preview) => preview.map(Ok),
        Err(e) => Some(Err(e.to_string())),
    }
}

/// One unit of a [`write::PlanPreview`]: its name, what it is to the plan,
/// the slices one tape plans of it, and where the plan puts it.
fn plan_span_unit(preview: &write::PlanPreview, i: usize) -> (String, &'static str, i64, i64) {
    use crate::volume::layout_model::PlanClass;
    let u = &preview.units[i];
    let first = u.slices.first().map_or(0, |s| s.slice_number);
    let last = u.slices.last().map_or(0, |s| s.slice_number);
    let class = match preview.classes[i] {
        PlanClass::Owed => "owed run",
        PlanClass::Queued => "queued",
    };
    (
        format!("{} v{}", u.unit_name, u.snapshot_version),
        class,
        first,
        last,
    )
}

/// What a placement means, in `volume plan`'s words.
fn placed_words(placed: crate::volume::layout_model::Placed) -> &'static str {
    use crate::volume::layout_model::Placed;
    match placed {
        Placed::Committed => "under the fill ceiling",
        Placed::PastCeiling => "past the fill ceiling; the tape may end inside it",
        Placed::Tail => {
            "the last of the plan: to its end past the cartridge's nominal capacity, or, on a \
             drive with no post_warning_bytes, up to the fill ceiling; the rest of it \
             continues on the next cartridge"
        }
        Placed::Deferred => "waits for the next tape",
    }
}

/// `volume plan`'s lines for the plan of a write (#478; ADR-0012 items 288
/// and 289): the units in the order one write of everything staged takes
/// them, each with the slices it plans and where the plan puts it, and the
/// units that wait for the next tape. An estimate, as the tape count above
/// it is.
fn plan_span_lines(span: &std::result::Result<write::PlanPreview, String>) -> Vec<String> {
    let preview = match span {
        Ok(preview) => preview,
        Err(refusal) => {
            return vec![format!(
                "plan order: a write of everything staged would refuse: {refusal}"
            )]
        }
    };
    let mut lines = vec![
        "plan order: one write of everything staged plans these, in this order (an estimate: \
         each unit's slices block-padded, the volume's own files not counted; every unit \
         continues on the next cartridge where the drive's early warning ends the tape, \
         ADR-0012 items 288 and 289):"
            .to_string(),
    ];
    for &i in &preview.placement.order {
        let (name, class, first, last) = plan_span_unit(preview, i);
        lines.push(format!(
            "  {name}: {class}, {}, {}",
            write::slice_range(first, last),
            placed_words(preview.placement.placed[i])
        ));
    }
    let deferred = preview.placement.deferred();
    if !deferred.is_empty() {
        lines.push(format!(
            "  waits for the next tape (not on this one, still staged): {}",
            deferred
                .iter()
                .map(|&i| plan_span_unit(preview, i).0)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
}

/// `volume plan --json`'s `spanning` object (#478): `{"units": [{"unit",
/// "version", "class", "first_slice", "last_slice", "placed"}], "deferred":
/// [..]}` in the plan's order, or `{"refusal": ".."}`.
fn plan_span_json(span: &std::result::Result<write::PlanPreview, String>) -> serde_json::Value {
    use crate::volume::layout_model::Placed;
    let preview = match span {
        Ok(preview) => preview,
        Err(refusal) => return serde_json::json!({ "refusal": refusal }),
    };
    let unit = |i: usize| {
        let u = &preview.units[i];
        let (_, class, first, last) = plan_span_unit(preview, i);
        serde_json::json!({
            "unit": u.unit_name,
            "version": u.snapshot_version,
            "class": class,
            "first_slice": first,
            "last_slice": last,
            "placed": match preview.placement.placed[i] {
                Placed::Committed => "committed",
                Placed::PastCeiling => "past_ceiling",
                Placed::Tail => "tail",
                Placed::Deferred => "deferred",
            },
        })
    };
    serde_json::json!({
        "units": preview.placement.order.iter().map(|&i| unit(i)).collect::<Vec<_>>(),
        "deferred": preview.placement.deferred().into_iter().map(unit).collect::<Vec<_>>(),
    })
}

fn staged_plan_rows(
    conn: &Connection,
    config: &Config,
    policy_aware: bool,
) -> Result<Vec<PlanRow>> {
    let mut stmt = conn.prepare(
        "SELECT u.name, s.version, ss.num_slices, ss.total_encrypted_size
         FROM stage_sets ss
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE ss.status = 'staged'
         ORDER BY ss.total_encrypted_size DESC",
    )?;
    let mut rows: Vec<PlanRow> = stmt
        .query_map([], |row| {
            Ok(PlanRow {
                unit: row.get(0)?,
                version: row.get(1)?,
                slices: row.get(2)?,
                size: row.get(3)?,
                finding: None,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if policy_aware {
        for row in &mut rows {
            if let Some(unit) = crate::db::queries::get_unit_by_name(conn, &row.unit)? {
                // One unit's unresolvable policy (a bad `[policy]` value,
                // say) is that row's finding, as `audit` reports it — not
                // an abort of the whole listing.
                match crate::policy::coverage::unit_shortfall(conn, config, &unit) {
                    Ok(short) => {
                        if short.any() {
                            row.finding = Some(short.describe());
                        }
                    }
                    Err(e @ crate::error::TapectlError::PolicyUnresolvable { .. }) => {
                        row.finding = Some(format!("policy unresolvable: {e}"));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        // Stable: the size order holds within each group.
        rows.sort_by_key(|r| r.finding.is_none());
    }
    Ok(rows)
}

/// `volume abort --json`: one object. An unsealed volume the catalog no
/// longer holds as a write target (retired, quarantined, erased) also says
/// `writable: false`, since `seal_recorded: false` alone reads as "write it
/// again" (review10 A8, ADR-0012 item 360 Q99); no other outcome carries it.
fn abort_json(label: &str, seal: &write::AbortSeal) -> serde_json::Value {
    let mut v = serde_json::json!({
        "label": label,
        "status": "aborted",
        "seal_recorded": seal.seal_recorded(),
        "reconfirmable": *seal == write::AbortSeal::SealedReconfirmable,
    });
    if matches!(seal, write::AbortSeal::UnsealedNotWritable { .. }) {
        v["writable"] = serde_json::Value::Bool(false);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node that exists and is no tape drive, for a test that runs a
    /// command's real arm and wants the drive never reached, or reached and
    /// failing: its ioctls are refused and no chip is read through it. A
    /// path that does not exist is a drive that is off, which every arm
    /// refuses before anything else (review 17 U1,
    /// `tests/no_drive_answers.rs`), so it no longer serves.
    const NOT_A_DRIVE: &str = "/dev/null";

    /// Review 16 WP-1: a `volume rewrite --resume` that found nothing left to
    /// write and closed its record wrote no volume. It does not print
    /// "complete", "sealed and fully read back", "erased" or "copy of
    /// record", and its `--json` status is not `completed`; it says the
    /// library's reason. A rewrite that did write keeps its words.
    #[test]
    fn a_rewrite_resume_that_closed_its_record_does_not_claim_a_written_volume() {
        use crate::volume::rewrite::{Consent, RewriteReport};
        let report = |closed: Option<&str>| RewriteReport {
            source: "L6-0001".into(),
            destination: "L6-0002".into(),
            consent: Consent::CopiesElsewhere,
            slices: 1,
            bytes: 0,
            reclaimed_bytes: 0,
            resumed: true,
            release: None,
            closed_without_writing: closed.map(str::to_string),
        };
        let why = "the staged slices of the rewrite of \"L6-0001\" were released because every \
                   one has a fully read back copy on volume(s) L6-0009, so there is nothing to \
                   write to \"L6-0002\" and the record is closed";
        let closed = report(Some(why));
        let text = rewrite_done_lines(&closed).join("\n");
        for false_claim in [
            "complete",
            "sealed and fully read back",
            "copy of record",
            "is retired and erased",
        ] {
            assert!(!text.contains(false_claim), "{false_claim:?} in: {text}");
        }
        assert!(text.contains("closed without writing"), "{text}");
        assert!(text.contains(why), "{text}");
        assert!(
            text.contains("L6-0001") && text.contains("L6-0002"),
            "{text}"
        );
        let json = rewrite_done_json(&closed);
        assert_eq!(json["status"], "closed_without_writing", "{json}");
        assert_eq!(json["reason"], why, "{json}");
        assert_eq!(json["source"], "L6-0001");
        assert_eq!(json["destination"], "L6-0002");
        assert_eq!(json["resumed"], true);

        // Positive control: the rewrite that wrote its destination.
        let done = report(None);
        let text = rewrite_done_lines(&done).join("\n");
        assert!(
            text.contains("complete: 1 slice, sealed and fully read back (resumed)"),
            "{text}"
        );
        assert!(
            text.contains("the new volume is the copy of record"),
            "{text}"
        );
        let json = rewrite_done_json(&done);
        assert_eq!(json["status"], "completed", "{json}");
        assert!(json.get("reason").is_none(), "{json}");
    }

    /// review10 A8 (item 360 Q99): `writable: false` only on the one outcome
    /// whose volume cannot be written again; the others keep their four keys.
    #[test]
    fn abort_json_says_writable_false_only_for_an_unwritable_unsealed_volume() {
        use crate::volume::write::AbortSeal;
        for held_as in ["retired", "quarantined", "erased"] {
            let v = abort_json(
                "L6-0001",
                &AbortSeal::UnsealedNotWritable {
                    held_as: held_as.into(),
                },
            );
            assert_eq!(v["writable"], false, "{held_as}: {v}");
            assert_eq!(v["seal_recorded"], false, "{v}");
            assert_eq!(v["reconfirmable"], false, "{v}");
        }
        // Positive control: every other outcome has no such key.
        for seal in [
            AbortSeal::Unsealed,
            AbortSeal::SealedReconfirmable,
            AbortSeal::SealedNotReconfirmable {
                status: "sealed".into(),
            },
        ] {
            let v = abort_json("L6-0001", &seal);
            assert!(v.get("writable").is_none(), "{seal:?}: {v}");
            assert_eq!(v["status"], "aborted", "{v}");
        }
    }

    /// ADR-0012 item 220: `volume identify --json` is one object carrying
    /// File 0's identity, the catalog's status, the cartridge's serial and
    /// barcode and the sealed facts; a tape the catalog does not know has
    /// nulls there, never a missing key.
    #[test]
    fn identify_json_is_one_object_with_the_catalogs_view() {
        let conn = crate::db::open_memory().unwrap();
        let file0 = crate::volume::layout::generate_file0(&crate::volume::layout::File0Params {
            label: "L6-0001",
            uuid: "uuid-1",
            media_type: "LTO-6",
            tapectl_version: "1.9.0",
            nominal_capacity: 1,
            mam_capacity: 0,
            total_files: 8,
            mam_manufacturer: "",
            mam_serial: "EW7VWMVKF6",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-11-04T00:00:00Z",
            cartridge_identity_source: Some("mam"),
        });
        let id = verify::Identified {
            text: file0.clone(),
            contradiction: None,
            catalog_note: Some("catalog: this tape is volume \"L6-0001\" (status sealed)".into()),
        };
        // Not in the catalog: the tape's own account, nulls for the rest.
        let v = identify_json(&conn, &id, Some("EW7VWMVKF6")).unwrap();
        assert_eq!(v["label"], "L6-0001");
        assert_eq!(v["uuid"], "uuid-1");
        assert!(v["status"].is_null() && v["sealed"].is_null(), "{v}");
        assert_eq!(v["cartridge"]["serial"], "EW7VWMVKF6");
        assert!(v["cartridge"]["barcode"].is_null(), "{v}");
        assert_eq!(v["cartridge"]["file0_serial"], "EW7VWMVKF6");
        assert_eq!(v["cartridge"]["identity_source"], "mam");
        assert_eq!(v["file0"], file0.as_str());

        conn.execute_batch(
            "INSERT INTO locations (name) VALUES ('offsite');
             INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                  capacity_bytes, status, sealed_at, location_id)
             VALUES ('L6-0001', 'uuid-1', 'lto', 'lto6', 'LTO-6', 2500000000000, 'sealed',
                     '2026-11-04 01:02:03', (SELECT id FROM locations WHERE name = 'offsite'));
             INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number)
             VALUES ('L6-0001', 'LTO-6', 2500000000000, 'EW7VWMVKF6');",
        )
        .unwrap();
        let v = identify_json(&conn, &id, Some("EW7VWMVKF6")).unwrap();
        assert_eq!(v["status"], "sealed", "{v}");
        assert_eq!(v["condition"], "ok", "{v}");
        assert_eq!(v["location"], "offsite", "{v}");
        assert_eq!(v["catalog_label"], "L6-0001");
        assert_eq!(v["cartridge"]["barcode"], "L6-0001");
        assert_eq!(v["sealed"]["sealed_at"], "2026-11-04T01:02:03Z", "{v}");
        assert_eq!(v["sealed"]["short"], false);
        assert_eq!(v["sealed"]["units"], 0);
        assert_eq!(v["note"], id.catalog_note.as_deref().unwrap());
        assert!(v["contradiction"].is_null());
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "cartridge",
                "catalog_label",
                "condition",
                "contradiction",
                "file0",
                "label",
                "location",
                "note",
                "sealed",
                "status",
                "uuid"
            ]
        );
    }

    /// U2 (ADR-0012 items 212 and 347): `volume identify --json` on a tape
    /// that contradicts the catalog is ONE document. The contradiction error
    /// carries the identify object, so `main` merges `error` and `exit_code`
    /// into it rather than printing a second document; the exit code is the
    /// contradiction's own. Positive control: no contradiction, no error.
    #[test]
    fn identify_json_with_a_contradiction_is_one_document() {
        let conn = crate::db::open_memory().unwrap();
        let id = verify::Identified {
            text: "[volume]\nlabel = \"L6-0001\"\n".into(),
            contradiction: Some("File 0 names another volume".into()),
            catalog_note: None,
        };
        let err = anyhow::Error::from(identify_json_outcome(&conn, &id, None).unwrap_err());
        let payload = crate::error::json_payload(&err)
            .expect("the contradiction carries the identify document: one document on stdout");
        assert_eq!(payload["contradiction"], "File 0 names another volume");
        assert_eq!(payload["file0"], id.text.as_str());
        let doc = crate::error::json_error_document(
            &format!("{err:#}"),
            crate::error::EXIT_ERROR,
            Some(payload),
        );
        assert_eq!(doc["contradiction"], "File 0 names another volume");
        assert_eq!(doc["exit_code"], crate::error::EXIT_ERROR);
        assert!(doc["error"]
            .as_str()
            .unwrap()
            .contains("the loaded tape and the catalog disagree"));

        let quiet = verify::Identified {
            contradiction: None,
            ..id
        };
        let doc = identify_json_outcome(&conn, &quiet, None).unwrap();
        assert!(doc["contradiction"].is_null(), "{doc}");
    }

    /// #420 (`volume-format-v3.md` §6 step 3): when the seal and the catalog
    /// disagree about where the tape ended, the verify is inconclusive, so
    /// no line says "proves the medium is bad" and `--json` says
    /// `proves_medium_bad: false` for every mismatch — even a content hash
    /// mismatch, which the walk compared under the catalog's ending.
    /// Positive control: the same hash mismatch alone proves it.
    #[test]
    fn a_verify_whose_ending_disagrees_calls_no_mismatch_medium_evidence() {
        use crate::store::{Mismatch, MismatchKind};
        let hash = Mismatch {
            position: 9,
            kind: MismatchKind::ContentHashMismatch,
            expected: "aa".into(),
            actual: "bb".into(),
        };
        let ending = Mismatch {
            position: 10,
            kind: MismatchKind::EndedAfterDisagrees,
            expected: "9".into(),
            actual: "11".into(),
        };

        let alone = verify::VerifyReport {
            mismatches: vec![hash.clone()],
            ..Default::default()
        };
        assert!(!alone.ending_disagrees());
        let lines = verify_mismatch_lines(&alone);
        assert_eq!(
            lines,
            ["    position 9: content_hash_mismatch (proves the medium is bad) — expected aa, found bb"]
        );
        assert_eq!(verify_mismatches_json(&alone)[0]["proves_medium_bad"], true);

        let disagreeing = verify::VerifyReport {
            mismatches: vec![hash, ending],
            ..Default::default()
        };
        assert!(disagreeing.ending_disagrees());
        let lines = verify_mismatch_lines(&disagreeing);
        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert!(line.contains("(not medium evidence)"), "{line}");
        }
        assert!(lines[1].contains("ended_after_disagrees"), "{}", lines[1]);
        for m in verify_mismatches_json(&disagreeing) {
            assert_eq!(m["proves_medium_bad"], false, "{m}");
        }
    }

    /// ADR-0012 item 113: `volume plan` says how far a write may plan past
    /// the fill ceiling, and which units one write would plan past it, in
    /// the order a write takes them — and says nothing at all without
    /// `post_warning_bytes`, so its output is as before 1.6.0.
    #[test]
    fn the_plan_names_the_bound_only_with_a_plan_bound() {
        let bs = DEFAULT_BLOCK_SIZE as u64;
        let tape = crate::config::TapeBudget::new("one LTO-6 tape".into(), 10 * bs, 0.5, 0, false);
        assert!(plan_bound_lines(&tape).is_empty(), "no bound, no lines");

        let lines = plan_bound_lines(&tape.with_plan_bound(Some(10 * bs)));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("past the fill ceiling: a write may plan up to "));
        assert!(
            lines[0].contains(&format!("({} bytes)", 10 * bs)),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("continues on the next cartridge"),
            "{}",
            lines[0]
        );
    }

    /// #418 R4: `volume plan` names the index's size, twice it for the
    /// envelope backups, and calls it an estimate.
    #[test]
    fn the_plan_line_for_the_index_doubles_it_for_the_backups_and_says_estimate() {
        let line = plan_index_line(3 * 1024 * 1024);
        assert!(
            line.starts_with("cross-volume index: about 3.0 MiB per tape"),
            "{line}"
        );
        assert!(
            line.contains("6.0 MiB on it with the envelope backups"),
            "{line}"
        );
        assert!(line.contains("an estimate"), "{line}");
    }

    /// #478 (`layout-session.md` "Spanning"): what the CLI shows of a span.
    mod spanning {
        use super::*;
        use crate::volume::build::{BuildSlice, BuildUnit, UnitSpan};
        use crate::volume::layout_model::{Placed, Placement, PlanClass};
        use crate::volume::recorded::{CopyTape, KeepTogether, RecordedEnding, RecordedRange};

        fn unit(name: &str, slices: std::ops::RangeInclusive<i64>) -> BuildUnit {
            BuildUnit {
                stage_set_id: 1,
                snapshot_id: 1,
                unit_name: name.into(),
                unit_uuid: name.into(),
                tenant_id: 1,
                tar_version: None,
                stream_bytes: 0,
                compression: None,
                snapshot_version: 1,
                slices: slices
                    .map(|n| BuildSlice {
                        continues: false,
                        slice_id: n,
                        slice_number: n,
                        size_bytes: 1,
                        encrypted_bytes: 1,
                        sha256_plain: String::new(),
                        sha256_encrypted: String::new(),
                        staging_path: std::path::PathBuf::new(),
                    })
                    .collect(),
                span: Some(UnitSpan { slices: Vec::new() }),
            }
        }

        /// `volume plan` names the order one write of everything staged
        /// takes when a unit may span: the owed run first, the whole units,
        /// the unit that may span last, each with the slices it plans and
        /// where it sits, and the units that wait; `--json` carries the same.
        #[test]
        fn the_plan_shows_the_placement_of_a_span() {
            let preview = write::PlanPreview {
                units: vec![
                    unit("old", 4..=6),
                    unit("a", 1..=1),
                    unit("c", 1..=1),
                    unit("big", 1..=9),
                ],
                classes: vec![
                    PlanClass::Owed,
                    PlanClass::Queued,
                    PlanClass::Queued,
                    PlanClass::Queued,
                ],
                placement: Placement {
                    order: vec![0, 1, 3],
                    placed: vec![
                        Placed::Committed,
                        Placed::Committed,
                        Placed::Deferred,
                        Placed::Tail,
                    ],
                    tail_room: None,
                },
            };
            let span = Ok(preview);
            assert_eq!(
                plan_span_lines(&span)[1..],
                [
                    "  old v1: owed run, slices 4-6, under the fill ceiling",
                    "  a v1: queued, slice 1, under the fill ceiling",
                    "  big v1: queued, slices 1-9, the last of the plan: to its end past the \
                     cartridge's nominal capacity, or, on a drive with no post_warning_bytes, up \
                     to the fill ceiling; the rest of it continues on the next cartridge",
                    "  waits for the next tape (not on this one, still staged): c v1",
                ]
            );
            assert!(plan_span_lines(&span)[0].starts_with("plan order: one write of everything"));
            let json = plan_span_json(&span);
            assert_eq!(json["units"][0]["class"], "owed run");
            assert_eq!(json["units"][0]["first_slice"], 4);
            assert_eq!(json["units"][2]["placed"], "tail");
            assert_eq!(json["deferred"][0]["unit"], "c");

            let refused: std::result::Result<write::PlanPreview, String> =
                Err("refusing to write: ...".into());
            assert_eq!(
                plan_span_lines(&refused),
                ["plan order: a write of everything staged would refuse: refusing to write: ..."]
            );
            assert_eq!(
                plan_span_json(&refused)["refusal"],
                "refusing to write: ..."
            );
        }

        /// `volume write --json` carries the units the tape holds as a range,
        /// the units that wait for the next tape and the tapes to keep
        /// together (item 134); all three are empty arrays on a write with
        /// no span, beside the keys it always had.
        #[test]
        fn the_write_json_names_ranges_deferred_units_and_tapes_to_keep_together() {
            let done = |ending| WriteDone {
                loaded: false,
                initialized: None,
                ending,
                release: StagingRelease::NothingWritten,
                moved: MoveAfterWrite::NotAsked,
                summary: None,
                next: None,
            };
            let span = done(RecordedEnding {
                ended_after: None,
                range_units: vec![RecordedRange {
                    unit: "b".into(),
                    version: 1,
                    first_slice: 3,
                    last_slice: 3,
                }],
                deferred_units: vec!["c".into()],
                keep_together: vec![KeepTogether {
                    unit: "b".into(),
                    version: 1,
                    tapes: vec![
                        CopyTape {
                            label: "SP-1".into(),
                            first_slice: 1,
                            last_slice: 2,
                        },
                        CopyTape {
                            label: "SP-3".into(),
                            first_slice: 3,
                            last_slice: 3,
                        },
                    ],
                }],
            });
            let json = write_done_json("SP-3", &span);
            assert_eq!(json["ending"], "full");
            assert_eq!(
                json["range_units"],
                serde_json::json!([{"unit": "b", "version": 1, "first_slice": 3, "last_slice": 3}])
            );
            assert_eq!(json["deferred_units"], serde_json::json!(["c"]));
            assert_eq!(
                json["keep_together"],
                serde_json::json!([{"unit": "b", "version": 1, "tapes": [
                    {"label": "SP-1", "first_slice": 1, "last_slice": 2},
                    {"label": "SP-3", "first_slice": 3, "last_slice": 3},
                ]}])
            );

            let whole = write_done_json("W-1", &done(RecordedEnding::default()));
            for key in [
                "range_units",
                "deferred_units",
                "keep_together",
                "slices_released",
            ] {
                assert_eq!(whole[key], serde_json::json!([]), "{key}: {whole}");
            }
        }

        /// A volume that holds a range shows it in `volume info`, on a line
        /// of its own, never among the units carried whole; and `volume
        /// list` counts its unit's copies, so the tape does not read as
        /// holding no data.
        #[test]
        fn info_and_list_show_a_range_the_volume_holds() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
                 INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, ended_after)
                     VALUES ('L6-R1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 9);
                 INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     SELECT 'b', 'b', id, 'mtime_size', 1, 'active' FROM tenants WHERE name = 't';
                 INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     SELECT id, 1, 'full', 'staged', '/x' FROM units WHERE name = 'b';
                 INSERT INTO stage_sets (snapshot_id, status, slice_size, total_encrypted_size)
                     SELECT id, 'staged', 524288, 30 FROM snapshots;
                 INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           encrypted_bytes, sha256_plain, sha256_encrypted)
                     SELECT ss.id, n.n, 10, 10, 'p' || n.n, 'e' || n.n
                     FROM stage_sets ss, (SELECT 1 AS n UNION SELECT 2 UNION SELECT 3) n;
                 INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT ss.id, ss.snapshot_id, v.id, 'range' FROM stage_sets ss, volumes v;
                 INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                     SELECT w.id, sl.id, CAST(7 + sl.slice_number AS TEXT),
                            CASE WHEN sl.slice_number <= 2 THEN 'written' ELSE 'pending' END
                     FROM writes w JOIN stage_slices sl ON sl.stage_set_id = w.stage_set_id;",
            )
            .unwrap();

            let info = volume_info(&conn, "L6-R1", false).unwrap();
            assert_eq!(info.unit_count, 0, "a range is not a unit carried whole");
            assert_eq!(
                render_range_line(&info.range_units).unwrap(),
                "  Ranges:      \"b\" v1 (slices 1-2) (unbroken stretches of a unit's slices, \
                 each a copy only with the tapes that hold the rest)"
            );
            assert_eq!(
                info.range_units,
                [RecordedRange {
                    unit: "b".into(),
                    version: 1,
                    first_slice: 1,
                    last_slice: 2,
                }]
            );
            assert_eq!(render_range_line(&[]), None);

            let rows = volume_rows(&conn, None).unwrap();
            let row = rows.iter().find(|r| r.label == "L6-R1").unwrap();
            assert_eq!(row.copies, Some(0), "its unit is short, not absent");
        }
    }

    /// Issue #440: what `volume write` and `volume resume` do about staging
    /// once the copy is sealed and confirmed. The write itself needs a tape
    /// drive, so these drive the release step on a catalog that looks as it
    /// does right after one (the seam `collection::batch::release_if_covered`
    /// uses for the same reason), and pin the wiring around it by source.
    mod staging_release_after_write {
        use super::*;
        use crate::staging::release::fixtures::*;
        use crate::staging::release::CopyProgress;

        /// The release a write or a resume makes once sealed, with no move:
        /// [`post_seal::follow`]'s, as these tests have always called it.
        fn release_staging_after_write(
            conn: &Connection,
            config: &Config,
            label: &str,
            keep: impl Into<StagingKeep>,
        ) -> StagingRelease {
            post_seal::follow(conn, config, label, AfterSeal::keeping(keep)).release
        }

        /// `alpha` v1, `copies` completed writes, staged on disk; the first
        /// copy's volume label is the one "just written".
        fn written(copies: i64) -> (Connection, tempfile::TempDir, Staged) {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), copies);
            (conn, dir, s)
        }

        /// Released at the floor: the write that brought the unit to its
        /// second copy frees the staging, and says how much.
        #[test]
        fn released_when_the_write_brings_every_unit_to_min_copies() {
            let (conn, dir, s) = written(2);
            let config = config(dir.path(), 2);

            let release = release_staging_after_write(&conn, &config, &s.volumes[1], false);

            match &release {
                StagingRelease::Released(r, _) => {
                    assert_eq!(r.sets_cleaned, 1);
                    assert!(r.bytes_freed > 0);
                }
                other => panic!("expected a release at the floor: {other:?}"),
            }
            assert!(!s.file.exists());
            assert_eq!(stage_set_status(&conn, s.stage_set_id), "cleaned");
            let json = staging_release_json(serde_json::json!({"label": "x"}), &release);
            assert_eq!(json["staging_released"], true);
            assert_eq!(json["stage_sets_released"], 1);
            // Review 15 B2-3: the units released are named on a full
            // release too, as `collection run --json` names them.
            assert_eq!(json["units_released"], serde_json::json!(["testlib/alpha"]));
            assert_eq!(json["under_copied"], serde_json::json!([]));
            assert_eq!(json["keep_staging"], false);
            assert!(json["release_warning"].is_null());
        }

        /// Kept below it, naming the unit and the shortfall in the words the
        /// operator reads; the same facts are in `--json`.
        #[test]
        fn kept_below_min_copies_with_the_reason() {
            let (conn, dir, s) = written(1);
            let config = config(dir.path(), 2);

            let release = release_staging_after_write(&conn, &config, &s.volumes[0], false);

            let StagingRelease::Retained { units, .. } = &release else {
                panic!("one copy of two must keep the staging: {release:?}");
            };
            assert_eq!(
                units.iter().map(CopyProgress::describe).collect::<Vec<_>>(),
                ["unit testlib/alpha has 1 copy, needs 2"]
            );
            assert!(s.file.exists(), "the next copy reuses these bytes");
            assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");
            let json = staging_release_json(serde_json::json!({"label": "x"}), &release);
            assert_eq!(json["staging_released"], false);
            assert_eq!(
                json["under_copied"],
                serde_json::json!([{
                    "unit": "testlib/alpha", "copies": 1, "copy_floor": 2, "short_locations": []
                }])
            );
            assert_eq!(json["units_released"], serde_json::json!([]));
        }

        /// ADR-0012 item 216: a copy ends with the real next command — a
        /// new label with `--init`, a full readback, and the place policy is
        /// still short of — or says there is nothing to do. Read after the
        /// release from the catalog: one unit of the write short of its
        /// offsite target names offsite; covered, nothing.
        #[test]
        fn a_copy_ends_with_the_next_command_naming_the_short_location() {
            use crate::policy::coverage::NextCopy;
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), 2);
            conn.execute_batch(
                "INSERT INTO locations (name, kind) VALUES ('home', 'shelf');
                 INSERT INTO locations (name, kind) VALUES ('offsite', 'shelf');",
            )
            .unwrap();
            let t = tenant(&conn);
            let alpha = unit(&conn, t, "testlib/alpha");
            conn.execute(
                "UPDATE units SET copies_at_frozen = '{\"home\":1,\"offsite\":1}' WHERE id = ?1",
                rusqlite::params![alpha],
            )
            .unwrap();
            let a = staged_version(&conn, alpha, 1, "current", dir.path(), 0);
            add_write(&conn, &a, "V-1", "sealed", "completed");
            conn.execute(
                "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'home')",
                [],
            )
            .unwrap();

            let next = next_copy_after(&conn, &config, "V-1").expect("the catalog answers");
            assert_eq!(
                next,
                NextCopy::Owed {
                    location: Some("offsite".into())
                }
            );
            assert_eq!(
                next_copy_line(&next),
                "next: tapectl volume write <NEW-LABEL> --init --full-confirm --move-to offsite"
            );
            assert_eq!(
                next_copy_line(&NextCopy::Owed { location: None }),
                "next: tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>"
            );

            add_write(&conn, &a, "V-2", "sealed", "completed");
            conn.execute(
                "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'offsite')
                  WHERE label = 'V-2'",
                [],
            )
            .unwrap();
            let next = next_copy_after(&conn, &config, "V-2").unwrap();
            assert_eq!(next, NextCopy::Covered);
            assert_eq!(next_copy_command(&next), None);
            assert_eq!(
                next_copy_line(&next),
                "next: nothing to do; every unit written has its policy's copies"
            );
        }

        /// Review round 9 W3 (ADR-0012 item 359): a location name with a
        /// space is one shell word in the printed command.
        #[test]
        fn the_next_copy_command_quotes_a_location_name_with_spaces() {
            use crate::policy::coverage::NextCopy;
            assert_eq!(
                next_copy_command(&NextCopy::Owed {
                    location: Some("safe at home".into())
                })
                .unwrap(),
                "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to 'safe at home'"
            );
        }

        /// ADR-0012 item 216, the wiring: `volume write` prints `write
        /// completed` word for word, then the summary, the release, the
        /// move, and the next command last; `collection run` ends with the
        /// same summary and next command where it said "swap in the next
        /// cartridge". By source, as the order pins above.
        #[test]
        fn a_copy_ends_with_its_summary_and_then_the_next_command() {
            const SRC: &str = include_str!("volume.rs");
            let run_body = &SRC[SRC.find("pub fn run(").unwrap()..];
            let start = run_body.find("VolumeCommands::Write {\n").unwrap();
            let arm = &run_body[start
                ..start
                    + run_body[start..]
                        .find("VolumeCommands::Resume {\n")
                        .unwrap()];
            let at = |needle: &str| {
                arm.find(needle)
                    .unwrap_or_else(|| panic!("the Write arm no longer has {needle}"))
            };
            let order = [
                at("println!(\"volume \\\"{label}\\\" write completed\");"),
                at("summary.line()"),
                at("print_staging_release(label, &done.release);"),
                at("print_move_after_write(label, &done.moved);"),
                at("next_copy_line(next)"),
            ];
            assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");

            let collection = include_str!("collection.rs");
            let collection = crate::source_walk::production_text(collection);
            let ending = &collection[collection.find("fn cmd_run(").unwrap()..];
            assert!(
                ending.contains("summary.line()")
                    && ending.contains("crate::cli::volume::next_copy_line(next)")
                    && !ending.contains("swap in the next cartridge and run"),
                "collection run ends as volume write does"
            );
        }

        /// ADR-0012 item 217: one write, two units, one covered and one
        /// short. The covered one is released and named, the short one kept
        /// with why, in one block; `--json` says the same. Undone (all or
        /// nothing), alpha's file would still be on disk and no line would
        /// name it released.
        #[test]
        fn the_covered_unit_is_released_beside_the_short_one_and_both_are_named() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), 2);
            let t = tenant(&conn);
            let alpha = unit(&conn, t, "testlib/alpha");
            let beta = unit(&conn, t, "testlib/beta");
            let a = staged_version(&conn, alpha, 1, "current", dir.path(), 0);
            let b = staged_version(&conn, beta, 1, "current", dir.path(), 0);
            add_write(&conn, &a, "V-0", "sealed", "completed");
            add_write(&conn, &a, "V-NEW", "sealed", "completed");
            add_write(&conn, &b, "V-NEW", "sealed", "completed");

            let release = release_staging_after_write(&conn, &config, "V-NEW", false);

            assert!(!a.file.exists() && b.file.exists(), "{release:?}");
            let (out, err) = render_staging_release("V-NEW", &release);
            assert!(err.is_empty(), "{err:?}");
            assert_eq!(out.len(), 3, "{out:#?}");
            assert!(
                out[0].starts_with(
                    "staging released for 1 unit whose copies are met: testlib/alpha (1 stage \
                     set, "
                ),
                "{out:#?}"
            );
            assert_eq!(
                out[1],
                "staging kept for 1 unit still short of its policy; the next copy reuses its \
                 staged slices:"
            );
            assert_eq!(out[2], "  unit testlib/beta has 1 copy, needs 2");
            let json = staging_release_json(serde_json::json!({"label": "x"}), &release);
            assert_eq!(json["staging_released"], false, "a unit kept its staging");
            assert_eq!(json["units_released"], serde_json::json!(["testlib/alpha"]));
            assert_eq!(json["stage_sets_released"], 1);
            assert!(json["bytes_freed"].as_i64().unwrap() > 0);
            assert_eq!(json["under_copied"][0]["unit"], "testlib/beta");
        }

        /// `--keep-staging`: covered, and kept anyway. The positive control
        /// is the same catalog released without the flag.
        #[test]
        fn keep_staging_opts_out_even_when_every_unit_is_covered() {
            let (conn, dir, s) = written(2);
            let config = config(dir.path(), 2);

            let release = release_staging_after_write(&conn, &config, &s.volumes[1], true);

            assert!(matches!(release, StagingRelease::Kept), "{release:?}");
            assert!(s.file.exists(), "--keep-staging releases nothing");
            assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");
            let json = staging_release_json(serde_json::json!({"label": "x"}), &release);
            assert_eq!(json["keep_staging"], true);
            assert_eq!(json["staging_released"], false);

            // Positive control: without the flag this catalog DOES release.
            let again = release_staging_after_write(&conn, &config, &s.volumes[1], false);
            assert!(matches!(again, StagingRelease::Released(..)), "{again:?}");
            assert!(!s.file.exists());
        }

        /// A release that errors after the copy stands is a warning: the
        /// step and the command that finishes it are named, nothing is
        /// released, and nothing here can change the write's exit status.
        #[test]
        fn a_failed_release_is_a_warning_naming_staging_clean() {
            let (conn, dir, s) = written(2);
            let config = config(dir.path(), 2);
            // The catalog fails the release's own reads, after the gate.
            conn.execute_batch("DROP TABLE stage_slices").unwrap();

            let release = release_staging_after_write(&conn, &config, &s.volumes[1], false);

            let StagingRelease::Failed(warning) = &release else {
                panic!("a catalog error must be reported, not raised: {release:?}");
            };
            assert!(
                warning.starts_with(
                    "warning: volume \"V-u1-v1-1\" is sealed and confirmed and counts as a \
                     copy, but releasing staging did not finish: "
                ),
                "{warning}"
            );
            assert!(
                warning.ends_with("To finish it: tapectl stage clean"),
                "{warning}"
            );
            let json = staging_release_json(serde_json::json!({"label": "x"}), &release);
            assert_eq!(json["staging_released"], false);
            assert_eq!(json["release_warning"], serde_json::json!(warning));
        }

        /// A failed or unconfirmed write never reaches the release: the
        /// command returns before it. Driven for real where the write can be
        /// refused without a drive (a sealed volume is no write target), with
        /// a catalog whose staging WOULD release — the control follows.
        #[test]
        fn a_write_that_does_not_complete_releases_nothing() {
            let (conn, dir, s) = written(2);
            let config = {
                let mut c = config(dir.path(), 2);
                c.backends.lto.push(crate::config::LtoBackendConfig {
                    name: "lto0".into(),
                    device_tape: NOT_A_DRIVE.into(),
                    device_sg: "/nonexistent/tapectl-release-sg".into(),
                    generation: "LTO-6".into(),
                    capacity_override: None,
                    fill_ceiling: 1.0,
                    enospc_buffer: "0".into(),
                    post_warning_bytes: None,
                });
                c
            };
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            let cmd = VolumeCommands::Write {
                label: Some(s.volumes[1].clone()),
                loaded: false,
                device: Some(NOT_A_DRIVE.into()),
                force: false,
                init: false,
                barcode: None,
                move_to: None,
                allow_missing_escrow: false,
                prewrite_hash: false,
                fill_ceiling: None,
                full_confirm: false,
                keep_staging: false,
                for_location: None,
                keep_staging_for_locations: false,
            };

            let err = run(
                &conn,
                &paths,
                &config,
                &cmd,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("a sealed volume is not a write target");
            assert!(
                matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
                "the write itself was reached and refused: {err:?}"
            );
            assert!(s.file.exists(), "a refused write released nothing");
            assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");

            // Control: the catalog is releasable, so the file survived
            // because the write failed, not because nothing could be freed.
            let release = release_staging_after_write(&conn, &config, &s.volumes[1], false);
            assert!(
                matches!(release, StagingRelease::Released(..)),
                "{release:?}"
            );
        }

        /// `--dry-run` refuses `volume write` and `volume resume` outright
        /// (issue #241), before any release can be considered.
        #[test]
        fn dry_run_releases_nothing() {
            let (conn, dir, s) = written(2);
            let config = config(dir.path(), 2);
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            for cmd in [
                VolumeCommands::Write {
                    label: Some(s.volumes[1].clone()),
                    loaded: false,
                    device: None,
                    force: false,
                    init: false,
                    barcode: None,
                    move_to: None,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    fill_ceiling: None,
                    full_confirm: false,
                    keep_staging: false,
                    for_location: None,
                    keep_staging_for_locations: false,
                },
                VolumeCommands::Resume {
                    label: Some(s.volumes[1].clone()),
                    loaded: false,
                    device: None,
                    prewrite_hash: false,
                    full_confirm: false,
                    keep_staging: false,
                    move_to: None,
                },
            ] {
                let err = run(
                    &conn,
                    &paths,
                    &config,
                    &cmd,
                    Globals {
                        dry_run: true,
                        yes: true,
                        ..Globals::default()
                    },
                )
                .expect_err("--dry-run is refused");
                assert!(
                    err.to_string().contains("--dry-run is not supported"),
                    "{err}"
                );
            }
            assert!(s.file.exists());
            assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");
        }

        /// The wiring, by source (the house pattern for what cannot be
        /// driven without a drive): in both arms the release is the statement
        /// AFTER the write's own `?` — every failed, aborted, interrupted or
        /// inconclusive outcome returns at that `?` — and `--keep-staging`
        /// reaches it. For `volume write` that sequence lives in
        /// `write_and_follow` (issue #438): the init, then the write, and
        /// only behind the write's `?` the follow-through, `post_seal::follow`
        /// (the `--move-to` move, then the release, in that order since 1.9.0;
        /// the order is post_seal's own and its tests hold it).
        #[test]
        fn both_arms_release_only_after_the_write_returns_ok() {
            const SRC: &str = include_str!("volume.rs");
            let run_body = &SRC[SRC.find("pub fn run(").unwrap()..];

            // `volume write`: the arm hands the whole sequence to
            // `write_and_follow`, which is where the order is pinned.
            let start = run_body.find("VolumeCommands::Write {\n").unwrap();
            let arm = &run_body[start
                ..start
                    + run_body[start..]
                        .find("VolumeCommands::Resume {\n")
                        .unwrap()];
            assert_eq!(
                arm.matches("write_and_follow(").count(),
                1,
                "the Write arm runs its steps through write_and_follow"
            );
            assert!(
                !arm.contains("post_seal::follow"),
                "the arm itself releases and moves nothing: write_and_follow does, after the write"
            );
            let seq_start = SRC.find("fn write_and_follow(").unwrap();
            let seq = &SRC[seq_start..seq_start + SRC[seq_start..].find("\n}\n").unwrap()];
            let init = seq.find("steps.init(").expect("write_and_follow inits");
            let call = seq.find("steps.write(").expect("write_and_follow writes");
            // The write's result is held while a failure after `--init` is
            // reported (issue #445), then returned through its own `?`.
            let question = call + seq[call..].find("written?;").expect("the write's own `?`");
            let follow = seq
                .find("post_seal::follow(")
                .expect("the move and the release follow the write");
            assert!(
                seq[follow..].contains("move_to: req.move_to,"),
                "the move is the one asked, as typed"
            );
            assert!(
                seq[follow..].contains("keep: req.keep_staging,"),
                "the release honours --keep-staging"
            );
            assert!(init < call, "the init comes before the write");
            let preflight = seq
                .find("steps.preflight(req.label)?")
                .expect("write_and_follow asks the write's catalog-only refusals");
            assert!(
                preflight < init,
                "the catalog-only pre-flight comes before the init (issue #445)"
            );
            assert!(
                follow > question,
                "the release and the move must come after the write's `?`, not before it"
            );
            assert_eq!(seq.matches("post_seal::follow(").count(), 1);
            assert!(
                seq.contains("req.force && !req.init"),
                "--force goes to the init only: the write after it is never forced"
            );
            let drive = SRC.find("impl WriteSteps for DriveWriteSteps").unwrap();
            assert!(
                SRC[drive..drive + 1500].contains("write::volume_write(")
                    && SRC[drive..drive + 1500].contains("write::volume_init("),
                "DriveWriteSteps is the real init and the real write"
            );

            // `volume resume`: the arm resumes, then hands what the resume
            // kept of the interrupted write (ADR-0012 item 215) to
            // `follow_resume`, behind the resume's own `?`.
            let arm = "VolumeCommands::Resume {\n";
            let start = run_body.find(arm).unwrap();
            let body = &run_body
                [start..start + run_body[start..].find("VolumeCommands::Abort {").unwrap()];
            let call = body
                .find("write::volume_resume(")
                .unwrap_or_else(|| panic!("{arm}: no resume"));
            let question = call + body[call..].find(")?;").expect("the resume's own `?`");
            let follow = body
                .find("follow_resume(conn, config, label, post_seal)")
                .unwrap_or_else(|| panic!("{arm}: nothing follows the resume"));
            assert!(
                follow > question,
                "{arm}: the release and the move must come after the resume's `?`, not before it"
            );
            assert!(
                !body.contains("post_seal::follow"),
                "{arm}: the arm itself releases and moves nothing: follow_resume does"
            );
            let seq_start = SRC.find("fn follow_resume(").unwrap();
            let seq = &SRC[seq_start..seq_start + SRC[seq_start..].find("\n}\n").unwrap()];
            assert_eq!(
                seq.matches("post_seal::follow(").count(),
                1,
                "follow_resume follows the seal through post_seal, once"
            );
            assert!(
                seq.contains("AfterSeal::from(&post_seal)"),
                "the move and the keep are the ones the resume kept or was told"
            );
            // And nowhere else in the library: `collection run` and
            // `volume compact*` reach `volume_write` directly and have
            // their own release step, so a release inside it would double up.
            // Its production code only: its tests may build a catalog with
            // the release module's fixtures (the copy summary's does).
            let write_rs = crate::source_walk::production_text(include_str!("../volume/write.rs"));
            assert!(
                write_rs.contains("pub fn volume_write<'c>("),
                "positive control: the split kept volume::write's production code"
            );
            assert!(
                !write_rs.contains("staging::release"),
                "volume::write must not release staging itself"
            );
            assert!(
                !write_rs.contains("post_seal::follow"),
                "volume::write must not follow its own seal: the command does, after an `Ok`"
            );
            // Every other production file under volume/, read from the tree
            // (review round 2's A3) so a file split out next is read without
            // a list edit: verify.rs, recovery.rs (`volume compact-write`
            // reaches `volume_write` from there), quarantine.rs (on the write
            // path) and recorded.rs, which A5 moved out of write.rs, among
            // them. `volume rewrite` (rewrite.rs) is a command, which follows
            // its own seal through post_seal like this one.
            let sources = crate::source_walk::production_sources();
            for (name, control) in [
                ("volume/verify.rs", "pub fn volume_verify("),
                ("volume/recovery.rs", "pub fn compact_write<'c>("),
                (
                    "volume/quarantine.rs",
                    "pub(crate) fn quarantine_on_medium_evidence(",
                ),
                ("volume/recorded.rs", "pub fn recorded_ending("),
            ] {
                assert!(
                    sources
                        .iter()
                        .any(|(p, prod)| p == name && prod.contains(control)),
                    "positive control: the split kept {name}'s production code"
                );
            }
            for (name, prod) in &sources {
                if !name.starts_with("volume/")
                    || name == "volume/write.rs"
                    || name == "volume/rewrite.rs"
                {
                    continue;
                }
                assert!(
                    !prod.contains("staging::release"),
                    "{name} must not release staging itself"
                );
                assert!(
                    !prod.contains("post_seal::follow"),
                    "{name} must not follow a seal"
                );
            }
        }
    }

    /// Issue #438 (ADR-0012 2026-10-15 item 59): `volume write --init
    /// --full-confirm --move-to <location>`. The two library calls that
    /// touch the drive are scripted through [`WriteSteps`]; everything else
    /// is the arm's real logic on a real catalog.
    mod write_one_command {
        use super::*;
        use crate::error::{ErrorContract, WriteOutcome};
        use crate::staging::release::fixtures::*;
        use std::cell::RefCell;

        const NEW: &str = "V-NEW";

        #[derive(Clone, Copy, PartialEq)]
        enum Fail {
            Nothing,
            /// `volume init` refuses (a File 0 that is not blank, say).
            Init,
            /// The write is interrupted part-way: exit 4, not sealed.
            Write,
            /// The write refuses for a reason only the contact can raise
            /// (the capacity gate, here): before the tape moved, so exit 2.
            Contact,
            /// The staged version was released (a first copy's staging, item
            /// 63): the catalog alone knows the write has nothing to write,
            /// and the pre-flight is the REAL library function asking it.
            Unstaged,
            /// The tape sealed short (#420): the staged unit is the copy, and
            /// the unit `testlib/beta` (staged by the test) was cut after
            /// tape file 9, as a passing short confirm records it.
            Short,
        }

        /// The drive, scripted: `init` leaves the volume row `volume init`
        /// leaves; `write` leaves the catalog as a sealed, confirmed write
        /// does — a completed `writes` row and the volume `sealed`.
        struct FakeSteps<'a> {
            conn: &'a Connection,
            staged: &'a Staged,
            fail: Fail,
            log: RefCell<Vec<String>>,
            /// The cartridge: `init` writes File 0 to it, as the real one does.
            tape: RefCell<crate::store::MemStore>,
        }

        impl FakeSteps<'_> {
            fn log(&self) -> Vec<String> {
                self.log.borrow().clone()
            }
        }

        /// What the scripted init decided about the cartridge: an LTO-5 the
        /// chip's medium density code named, in the LTO-6 drive the real
        /// run of issue #482 used.
        fn fake_medium() -> crate::tape::media_detect::MediumDecision {
            use crate::tape::media_detect::{DetectSource, MediaSource, MediumDecision};
            MediumDecision {
                generation: crate::media::Generation::Lto5,
                generation_source: MediaSource::Detected(DetectSource::MamMedium),
                density_code: Some(0x58),
                capacity_bytes: 1_500_000_000_000,
                capacity_source: crate::media::CapacitySource::GenerationTable,
            }
        }

        /// Issue #482: `volume init` keeps the volume line it always printed
        /// and adds one line naming the medium; `--json` keeps its keys and
        /// adds the same facts as a `medium` object.
        #[test]
        fn init_prints_the_medium_line_after_the_volume_line_and_json_carries_it() {
            let init = Initialized {
                volume_id: 3,
                medium: fake_medium(),
            };
            assert_eq!(
                init_text("L5-0001", &init),
                "volume \"L5-0001\" initialized (id=3)\n\
                 medium: LTO-5, 1.50 TB (the cartridge chip's medium density code 0x58)"
            );
            let json = init_json("L5-0001", &init);
            assert_eq!(json["volume_id"], 3);
            assert_eq!(json["label"], "L5-0001");
            assert_eq!(json["status"], "initialized");
            assert_eq!(json["medium"]["media_type"], "LTO-5");
            assert_eq!(json["medium"]["capacity_bytes"], 1_500_000_000_000u64);
            assert_eq!(json["medium"]["generation_source"], "mam_medium_density");
            assert_eq!(json["medium"]["density_code"], 0x58);
            assert_eq!(json["medium"]["capacity_source"], "generation_table");
        }

        impl WriteSteps for FakeSteps<'_> {
            fn preflight(&self, label: &str) -> Result<()> {
                self.log.borrow_mut().push("preflight".to_string());
                if self.fail == Fail::Unstaged {
                    return crate::volume::write::write_catalog_preflight(
                        self.conn,
                        &Config::default(),
                        label,
                        false,
                    );
                }
                Ok(())
            }

            fn init(&self, label: &str, force: bool) -> Result<Initialized> {
                self.log
                    .borrow_mut()
                    .push(format!("init {label} force={force}"));
                if self.fail == Fail::Init {
                    return Err(TapectlError::Other(
                        "volume init refused: the loaded cartridge's File 0 identifies a \
                         DIFFERENT volume"
                            .into(),
                    ));
                }
                self.conn
                    .execute(
                        "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                         VALUES (?1, 'lto', 'p', 10485760, 'initialized')",
                        [label],
                    )
                    .unwrap();
                // File 0, as the real init writes it.
                self.tape.borrow_mut().files.push(b"File 0".to_vec());
                Ok(Initialized {
                    volume_id: self.conn.last_insert_rowid(),
                    medium: fake_medium(),
                })
            }

            fn write(&self, label: &str, force: bool) -> Result<()> {
                self.log
                    .borrow_mut()
                    .push(format!("write {label} force={force}"));
                if self.fail == Fail::Write {
                    return Err(TapectlError::WriteInterrupted("the tape stopped".into()));
                }
                if self.fail == Fail::Contact {
                    return Err(TapectlError::Other(
                        "volume write refused: the batch does not fit the cartridge's capacity"
                            .into(),
                    ));
                }
                add_write(self.conn, self.staged, label, "initialized", "completed");
                self.conn
                    .execute(
                        "UPDATE volumes SET status = 'sealed' WHERE label = ?1",
                        [label],
                    )
                    .unwrap();
                if self.fail == Fail::Short {
                    // beta was planned and not written: it has no row (item 288).
                    self.conn
                        .execute(
                            "UPDATE volumes SET ended_after = 9 WHERE label = ?1",
                            [label],
                        )
                        .unwrap();
                }
                Ok(())
            }
        }

        fn exit_code(err: TapectlError) -> i32 {
            ErrorContract::Write.exit_code(&anyhow::Error::from(err))
        }

        fn add_shelf(conn: &Connection, name: &str) -> i64 {
            conn.execute(
                "INSERT INTO locations (name, kind) VALUES (?1, 'shelf')",
                [name],
            )
            .unwrap();
            conn.last_insert_rowid()
        }

        fn location_of(conn: &Connection, label: &str) -> Option<i64> {
            conn.query_row(
                "SELECT location_id FROM volumes WHERE label = ?1",
                [label],
                |r| r.get(0),
            )
            .unwrap()
        }

        fn request<'a>(init: bool, force: bool, move_to: Option<&'a str>) -> WriteRequest<'a> {
            WriteRequest {
                label: NEW,
                loaded: false,
                init,
                force,
                move_to,
                keep_staging: StagingKeep::Release,
                json_output: false,
                flags: Vec::new(),
            }
        }

        /// The whole one-command form: init, write, then the release and the
        /// move, in that order, each only behind the one before it.
        #[test]
        fn init_write_release_and_move_run_in_order_and_succeed() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let config = config(dir.path(), 2);
            let offsite = add_shelf(&conn, "offsite");
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Nothing,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let done = write_and_follow(
                &conn,
                &config,
                &steps,
                &request(true, true, Some("offsite")),
            )
            .unwrap();

            // `--force` went to the init only.
            assert_eq!(
                steps.log(),
                [
                    "preflight",
                    "init V-NEW force=true",
                    "write V-NEW force=false"
                ],
                "the pre-flight comes first, and `--force` goes to the init only"
            );
            assert!(done.initialized.is_some());
            assert!(
                matches!(done.release, StagingRelease::Released(..)),
                "the write brought the unit to its second copy: {:?}",
                done.release
            );
            assert!(!s.file.exists());
            let MoveAfterWrite::Moved { to, .. } = &done.moved else {
                panic!("the sealed volume moves: {:?}", done.moved);
            };
            assert_eq!(to, "offsite");
            assert_eq!(location_of(&conn, NEW), Some(offsite));

            let json = write_done_json(NEW, &done);
            // Keys that always existed keep their names and meaning.
            assert_eq!(json["label"], NEW);
            assert_eq!(json["status"], "completed");
            assert_eq!(json["staging_released"], true);
            // The additive keys.
            assert_eq!(json["initialized"], true);
            // Issue #482: what the init decided about the medium, raw.
            assert_eq!(json["medium"], fake_medium().to_json());
            assert_eq!(json["medium"]["media_type"], "LTO-5");
            assert_eq!(json["moved_to"], "offsite");
            assert!(json["move_warning"].is_null());
            assert_eq!(json["volumes_moved"], serde_json::json!([NEW]));
        }

        /// No `--init`, no `--move-to`: the command is exactly what it was.
        #[test]
        fn without_the_new_flags_only_the_write_runs() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let config = config(dir.path(), 2);
            // The volume already exists, as `volume init` left it.
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (?1, 'lto', 'p', 10485760, 'initialized')",
                [NEW],
            )
            .unwrap();
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Nothing,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let done =
                write_and_follow(&conn, &config, &steps, &request(false, true, None)).unwrap();

            // Positive control for the force test below: with no `--init`,
            // `--force` still reaches the write. And no pre-flight: the
            // write itself runs those checks (issue #445).
            assert_eq!(steps.log(), ["write V-NEW force=true"]);
            assert!(done.initialized.is_none());
            assert!(matches!(done.moved, MoveAfterWrite::NotAsked));
            let json = write_done_json(NEW, &done);
            assert_eq!(json["initialized"], false);
            assert!(json["medium"].is_null(), "no --init, no decision: {json}");
            assert!(json["moved_to"].is_null() && json["move_warning"].is_null());
            assert_eq!(json["volumes_moved"], serde_json::json!([]));
            // #420: a full seal says so.
            assert_eq!(json["ending"], "full");
            assert!(json["ended_after"].is_null(), "{json}");
            assert!(json.get("cut_units").is_none(), "{json}");
        }

        /// #420, additive keys: a write whose tape sealed short says so in
        /// `--json` — `ending: "short"`, the `ended_after` its seal states,
        /// and the units left staged (planned and not written, item 288) in
        /// `deferred_units` — with every key it always had unchanged.
        #[test]
        fn a_short_seal_is_named_in_the_write_json_with_its_unwritten_units() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let tenant_id = tenant(&conn);
            let alpha = unit(&conn, tenant_id, "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let beta = unit(&conn, tenant_id, "testlib/beta");
            staged_version(&conn, beta, 1, "current", dir.path(), 0);
            let config = config(dir.path(), 2);
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (?1, 'lto', 'p', 10485760, 'initialized')",
                [NEW],
            )
            .unwrap();
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Short,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let done =
                write_and_follow(&conn, &config, &steps, &request(false, false, None)).unwrap();
            let json = write_done_json(NEW, &done);
            assert_eq!(json["status"], "completed", "a short seal is a success");
            assert_eq!(json["ending"], "short");
            assert_eq!(json["ended_after"], 9);
            assert_eq!(json["deferred_units"], serde_json::json!(["testlib/beta"]));
            assert_eq!(json["label"], NEW);

            // Review 16 WP-9 (ruled 2026-12-22): a `volume resume` that
            // finishes the same tape says how it ended in the same keys, with
            // the same values, and `collection run --json` gets them from the
            // same place.
            let resumed = follow_resume(&conn, &config, NEW, write::PostSeal::default());
            let resume_json = resume_done_json(NEW, false, &resumed);
            for key in ENDING_KEYS {
                assert!(
                    resume_json.get(key).is_some(),
                    "volume resume --json lacks {key:?}: {resume_json}"
                );
                assert_eq!(resume_json[key], json[key], "{key}");
            }
            assert_eq!(resume_json["ending"], "short");
            assert_eq!(resume_json["ended_after"], 9);
            for key in ["summary", "next_command"] {
                assert!(
                    resume_json.get(key).is_some(),
                    "volume resume --json lacks {key:?}: {resume_json}"
                );
            }
            assert_eq!(resume_json["summary"], json["summary"]);
            // The keys it always had stay.
            assert_eq!(resume_json["resumed"], true);
            assert_eq!(resume_json["status"], "completed");

            // `collection run --json`: its destination document takes the
            // same keys from the same catalog, with the same values, and
            // `run_batch` is where they are put in.
            let mut run_doc = serde_json::json!({ "destination": NEW });
            crate::cli::collection::insert_write_keys(
                &conn,
                NEW,
                &MoveAfterWrite::NotAsked,
                &mut run_doc,
            );
            for key in ENDING_KEYS {
                assert_eq!(run_doc[key], json[key], "collection run --json, {key}");
            }
            assert_eq!(run_doc["moved_to"], serde_json::Value::Null);
            let collection = include_str!("collection.rs");
            let collection = crate::source_walk::production_text(collection);
            let run = &collection[collection.find("fn run_batch(").unwrap()..];
            assert!(
                run.contains("insert_write_keys(conn, destination, &report.moved, &mut doc);"),
                "collection run --json carries the ending keys"
            );
        }

        /// The keys `volume write --json` says a tape's ending in (#420,
        /// #478), which `volume resume --json` and `collection run --json`
        /// carry too (review 16 WP-9).
        const ENDING_KEYS: [&str; 5] = [
            "ending",
            "ended_after",
            "range_units",
            "deferred_units",
            "keep_together",
        ];

        /// `insert_ending_json` writes exactly the ending keys, as `volume
        /// write --json` has them, and leaves the document's own keys.
        #[test]
        fn the_ending_keys_are_one_shape_for_every_write_command() {
            let ending = recorded::RecordedEnding {
                ended_after: Some(7),
                range_units: vec![recorded::RecordedRange {
                    unit: "b".into(),
                    version: 1,
                    first_slice: 3,
                    last_slice: 3,
                }],
                deferred_units: vec!["c".into()],
                keep_together: Vec::new(),
            };
            let write = write_done_json(
                "SP-3",
                &WriteDone {
                    loaded: false,
                    initialized: None,
                    ending: ending.clone(),
                    release: StagingRelease::NothingWritten,
                    moved: MoveAfterWrite::NotAsked,
                    summary: None,
                    next: None,
                },
            );
            let mut doc = serde_json::json!({"collection": "keep"});
            insert_ending_json(&mut doc, &ending);
            assert_eq!(doc["collection"], "keep");
            assert_eq!(doc.as_object().unwrap().len(), 1 + ENDING_KEYS.len());
            for key in ENDING_KEYS {
                assert_eq!(doc[key], write[key], "{key}");
            }
            assert_eq!(doc["ending"], "short");
            assert_eq!(doc["ended_after"], 7);
        }

        /// An init that refuses: the write is never attempted, nothing is
        /// recorded, and the error exits by the write family's table — 2,
        /// nothing written.
        #[test]
        fn an_init_that_refuses_writes_nothing_and_exits_2() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let config = config(dir.path(), 2);
            add_shelf(&conn, "offsite");
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Init,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let err = write_and_follow(
                &conn,
                &config,
                &steps,
                &request(true, false, Some("offsite")),
            )
            .unwrap_err();

            assert!(err.to_string().contains("DIFFERENT volume"), "{err}");
            assert_eq!(
                steps.log(),
                ["preflight", "init V-NEW force=false"],
                "the write never ran"
            );
            let rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM volumes WHERE label = ?1",
                    [NEW],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "no volume row: nothing was initialised");
            assert!(s.file.exists(), "nothing was released");
            assert_eq!(exit_code(err), crate::error::EXIT_ERROR);
        }

        /// A write that does not seal and confirm: nothing moves and nothing
        /// is released, and the exit is the write's own (4 interrupted). The
        /// volume stays initialised, which the operator was told after the
        /// init. The control is the same catalog with the write succeeding.
        ///
        /// Issue #445 rewrote what this pins. It used to be the stranded
        /// `initialized` row of ANY refusal after the init, the catalog-only
        /// ones included; those are now refused by the pre-flight before the
        /// init (below). What is left, deliberately, is a failure only the
        /// contact can raise: the tape stopping part-way (here), or a refusal
        /// at the contact (the next test).
        #[test]
        fn a_write_that_fails_does_not_move_or_release() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let config = config(dir.path(), 2);
            add_shelf(&conn, "offsite");
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Write,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let err = write_and_follow(
                &conn,
                &config,
                &steps,
                &request(true, false, Some("offsite")),
            )
            .unwrap_err();

            assert_eq!(
                steps.log(),
                [
                    "preflight",
                    "init V-NEW force=false",
                    "write V-NEW force=false"
                ]
            );
            assert_eq!(
                location_of(&conn, NEW),
                None,
                "an unsealed volume is not moved"
            );
            assert!(s.file.exists(), "nothing was released");
            assert_eq!(
                WriteOutcome::of(&anyhow::Error::from(err)),
                Some(WriteOutcome::Interrupted)
            );

            // Control: the same request with a write that seals DOES move.
            let conn = crate::db::open_memory().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let offsite = add_shelf(&conn, "offsite");
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Nothing,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };
            write_and_follow(
                &conn,
                &config,
                &steps,
                &request(true, false, Some("offsite")),
            )
            .unwrap();
            assert_eq!(location_of(&conn, NEW), Some(offsite));
        }

        /// Issue #445: `--init` with nothing staged — a first copy released
        /// its staging, item 63 — refuses before the cartridge is touched:
        /// the pre-flight is the real library function over a real catalog
        /// whose only staged version was cleaned, `init` and `write` are
        /// never called, the cartridge holds nothing, no volume row exists
        /// and the exit is 2 (nothing written). It used to rewrite File 0,
        /// bind the cartridge and strand an `initialized` row first.
        #[test]
        fn an_init_with_nothing_staged_refuses_before_the_cartridge_is_touched() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            // The staging was released after the first copy.
            conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
                .unwrap();
            let config = config(dir.path(), 2);
            add_shelf(&conn, "offsite");
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Unstaged,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let err = write_and_follow(
                &conn,
                &config,
                &steps,
                &request(true, false, Some("offsite")),
            )
            .unwrap_err();

            assert!(
                err.to_string().contains("no staged data to write"),
                "the write's own refusal, from the pre-flight: {err}"
            );
            assert_eq!(steps.log(), ["preflight"], "neither init nor write ran");
            assert!(
                steps.tape.borrow().files.is_empty(),
                "the cartridge was not touched: no File 0"
            );
            let rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM volumes WHERE label = ?1",
                    [NEW],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "no volume row");
            assert_eq!(exit_code(err), crate::error::EXIT_ERROR, "nothing written");
        }

        /// Issue #445: a refusal only the contact can raise (the capacity
        /// gate here) comes after the init, so the volume IS initialised
        /// while the exit is 2, the code that elsewhere means "the medium
        /// untouched". The contract that tells a script is the pair this
        /// pins: `--json` carries `initialized: true` and the volume left,
        /// and the stderr line names it. The control is the pre-flight
        /// refusing the same request when the catalog alone can.
        #[test]
        fn a_refusal_only_the_contact_can_raise_leaves_the_volume_initialized_and_says_so() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let config = config(dir.path(), 2);
            add_shelf(&conn, "offsite");
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Contact,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let err = write_and_follow(
                &conn,
                &config,
                &steps,
                &request(true, false, Some("offsite")),
            )
            .unwrap_err();

            assert_eq!(
                steps.log(),
                [
                    "preflight",
                    "init V-NEW force=false",
                    "write V-NEW force=false"
                ]
            );
            assert_eq!(steps.tape.borrow().files.len(), 1, "File 0 was written");
            let status: String = conn
                .query_row("SELECT status FROM volumes WHERE label = ?1", [NEW], |r| {
                    r.get(0)
                })
                .expect("the volume row exists");
            assert_eq!(status, "initialized", "left initialized");
            assert_eq!(location_of(&conn, NEW), None, "nothing moved");
            assert!(s.file.exists(), "nothing was released");

            // The code is the write's: 2, a refusal before the tape moved.
            let json = left_initialized_json(
                NEW,
                &Initialized {
                    volume_id: 7,
                    medium: fake_medium(),
                },
                &err,
            );
            assert_eq!(exit_code(err), crate::error::EXIT_ERROR);
            assert_eq!(json["initialized"], true);
            assert_eq!(json["volume_status"], "initialized");
            assert_eq!(json["label"], NEW);
            assert_eq!(json["volume_id"], 7);
            assert_eq!(
                json["medium"],
                fake_medium().to_json(),
                "the init stood, and so did what it decided about the medium"
            );
            assert_eq!(json["status"], "failed");
            assert!(
                json["error"]
                    .as_str()
                    .unwrap()
                    .contains("does not fit the cartridge"),
                "{json}"
            );
        }

        /// A move that fails once the copy is sealed and confirmed is a
        /// warning, not a failed write: the copy stands, the result is `Ok`
        /// (so the arm exits 0), and the warning carries the `volume move`
        /// that finishes it. `--json` says so too.
        #[test]
        fn a_failed_move_is_a_warning_naming_volume_move_and_the_write_stands() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            let config = config(dir.path(), 2);
            // No location named "gone": the destination vanished after the
            // arm's up-front check, say, or the check was bypassed.
            let steps = FakeSteps {
                conn: &conn,
                staged: &s,
                fail: Fail::Nothing,
                log: RefCell::default(),
                tape: RefCell::new(crate::store::MemStore::new(4096)),
            };

            let done =
                write_and_follow(&conn, &config, &steps, &request(true, false, Some("gone")))
                    .expect("a move that fails after the seal does not fail the write");

            let MoveAfterWrite::Failed { to, warning } = &done.moved else {
                panic!("the move failed: {:?}", done.moved);
            };
            assert_eq!(to, "gone");
            assert!(
                warning.starts_with(
                    "warning: volume \"V-NEW\" is sealed and confirmed and counts as a copy, \
                     but moving the volume did not finish: "
                ),
                "{warning}"
            );
            assert!(
                warning.ends_with("To finish it: tapectl volume move V-NEW --to gone"),
                "{warning}"
            );
            assert_eq!(location_of(&conn, NEW), None);
            let sealed: String = conn
                .query_row("SELECT status FROM volumes WHERE label = ?1", [NEW], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(sealed, "sealed", "the copy stands");
            assert!(
                matches!(done.release, StagingRelease::Released(..)),
                "a failed move leaves the release as it was"
            );
            let json = write_done_json(NEW, &done);
            assert_eq!(json["status"], "completed");
            assert!(json["moved_to"].is_null());
            assert_eq!(json["move_warning"], serde_json::json!(warning));
        }

        /// The destination is checked before anything is written: a typo, a
        /// location never added, or a warehouse (no cartridge goes there).
        #[test]
        fn the_move_destination_is_checked_before_the_tape_is_touched() {
            let conn = crate::db::open_memory().unwrap();
            add_shelf(&conn, "offsite");
            conn.execute(
                "INSERT INTO locations (name, kind) VALUES ('glacier', 'warehouse')",
                [],
            )
            .unwrap();

            check_move_destination(&conn, "offsite").unwrap();
            check_move_destination(&conn, " offsite ").unwrap();

            let err = check_move_destination(&conn, "ofsite")
                .unwrap_err()
                .to_string();
            assert!(err.contains("\"ofsite\" not found"), "{err}");
            assert!(err.contains("known locations: glacier, offsite"), "{err}");
            assert!(err.contains("Nothing was written"), "{err}");

            let err = check_move_destination(&conn, "glacier")
                .unwrap_err()
                .to_string();
            assert!(err.contains("warehouse location"), "{err}");
            assert!(err.contains("Nothing was written"), "{err}");
        }

        /// The flag surface: `--init` and `--move-to` parse beside the write's
        /// own flags and default off.
        #[test]
        fn the_new_flags_parse_beside_the_writes_own() {
            use clap::Parser;
            let parse = |args: &[&str]| {
                let mut argv = vec!["tapectl", "volume", "write"];
                argv.extend_from_slice(args);
                match crate::cli::Cli::try_parse_from(argv).unwrap().command {
                    crate::cli::Commands::Volume { command } => command,
                    other => panic!("not a volume command: {other:?}"),
                }
            };
            let VolumeCommands::Write {
                label,
                init,
                move_to,
                full_confirm,
                force,
                ..
            } = parse(&[
                "L6-0003",
                "--init",
                "--full-confirm",
                "--move-to",
                "offsite",
                "--force",
            ])
            else {
                panic!("a write");
            };
            assert_eq!(label.as_deref(), Some("L6-0003"));
            assert!(init && full_confirm && force);
            assert_eq!(move_to.as_deref(), Some("offsite"));

            let VolumeCommands::Write { init, move_to, .. } = parse(&["L6-0003"]) else {
                panic!("a write");
            };
            assert!(!init && move_to.is_none(), "both default off");
        }

        /// Review 15 #39 (X4-1): `volume read-slices` and `volume
        /// compact-read` refuse an unknown label, and read-slices an unknown
        /// unit, before the drive is reached, as `volume verify` and the
        /// restore family do (#406): the device here is no drive, so any
        /// other answer means the drive was tried first.
        #[test]
        fn the_recovery_reads_refuse_a_typo_before_the_drive() {
            let dir = tempfile::TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            let config = drive_config(dir.path());
            let paths = TapectlPaths::new(dir.path().join("home"));
            let device = Some(NOT_A_DRIVE.to_string());
            for cmd in [
                VolumeCommands::ReadSlices {
                    unit: "photos".into(),
                    from: "NO-SUCH".into(),
                    version: None,
                    device: device.clone(),
                },
                VolumeCommands::CompactRead {
                    label: "NO-SUCH".into(),
                    device: device.clone(),
                },
            ] {
                let err = run(&conn, &paths, &config, &cmd, Globals::default()).unwrap_err();
                assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err:?}");
            }
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let cmd = VolumeCommands::ReadSlices {
                unit: "photoz".into(),
                from: "L6-0001".into(),
                version: None,
                device,
            };
            let err = run(&conn, &paths, &config, &cmd, Globals::default()).unwrap_err();
            assert!(matches!(err, TapectlError::UnitNotFound(_)), "{err:?}");
        }

        fn drive_config(dir: &std::path::Path) -> Config {
            let mut c = config(dir, 2);
            c.backends.lto.push(crate::config::LtoBackendConfig {
                name: "lto0".into(),
                device_tape: NOT_A_DRIVE.into(),
                device_sg: "/nonexistent/tapectl-438-sg".into(),
                generation: "LTO-6".into(),
                capacity_override: None,
                fill_ceiling: 1.0,
                enospc_buffer: "0".into(),
                post_warning_bytes: None,
            });
            c
        }

        fn write_cmd(label: &str, init: bool, move_to: Option<&str>) -> VolumeCommands {
            VolumeCommands::Write {
                label: Some(label.into()),
                loaded: false,
                device: Some(NOT_A_DRIVE.into()),
                force: false,
                init,
                barcode: None,
                move_to: move_to.map(str::to_string),
                allow_missing_escrow: false,
                prewrite_hash: false,
                fill_ceiling: None,
                full_confirm: false,
                keep_staging: false,
                for_location: None,
                keep_staging_for_locations: false,
            }
        }

        /// Through the real arm and the real `volume init`: an init that is
        /// refused (there is no cartridge or drive here) leaves the catalog
        /// untouched — no volume row, no write row — and the error is the
        /// init's, not the write's "volume not found", so the write was
        /// never attempted. Exit 2.
        #[test]
        fn the_real_arm_stops_at_a_refused_init_with_nothing_written() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let config = drive_config(dir.path());
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            add_shelf(&conn, "offsite");
            let attempt = || {
                run(
                    &conn,
                    &paths,
                    &config,
                    &write_cmd(NEW, true, Some("offsite")),
                    Globals {
                        yes: true,
                        ..Globals::default()
                    },
                )
            };

            // Review 16 WP-14: with nothing staged the pre-flight refuses
            // first and `volume init` is never called, so every assertion
            // below held of that refusal alone. Named here as the control,
            // then something is staged so the init is what refuses.
            const NOTHING_STAGED: &str = "no staged data to write";
            let err = attempt().expect_err("nothing staged: the pre-flight refuses");
            assert!(err.to_string().contains(NOTHING_STAGED), "{err}");
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            staged_version(&conn, alpha, 1, "current", dir.path(), 0);

            let err = attempt().expect_err("no cartridge: the init is refused");

            let text = err.to_string();
            assert!(
                !text.contains(NOTHING_STAGED),
                "the pre-flight passed, the init refused: {text}"
            );
            assert!(
                !text.contains("volume not found"),
                "the init failed, not the write: {text}"
            );
            for table in ["volumes", "writes"] {
                let n: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(n, 0, "{table}: nothing was recorded");
            }
            assert_eq!(exit_code(err), crate::error::EXIT_ERROR);
        }

        /// A `--move-to` that names no location is refused first — before
        /// the device is resolved (this config has none), before the init.
        #[test]
        fn the_real_arm_refuses_an_unknown_move_to_before_anything_else() {
            let conn = crate::db::open_memory().unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            let no_drive = Config::default();

            let err = run(
                &conn,
                &paths,
                &no_drive,
                &write_cmd(NEW, true, Some("nowhere")),
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("unknown location");

            let text = err.to_string();
            assert!(
                text.contains("--move-to location \"nowhere\" not found"),
                "{text}"
            );
            assert_eq!(exit_code(err), crate::error::EXIT_ERROR);
        }

        /// Through the real arm: a write that is refused (a sealed volume is
        /// no write target) moves nothing, `--move-to` or not.
        #[test]
        fn the_real_arm_moves_nothing_when_the_write_is_refused() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 2);
            let config = drive_config(dir.path());
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            add_shelf(&conn, "offsite");

            let err = run(
                &conn,
                &paths,
                &config,
                &write_cmd(&s.volumes[1], false, Some("offsite")),
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("a sealed volume is not a write target");

            assert!(
                matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
                "{err:?}"
            );
            assert_eq!(location_of(&conn, &s.volumes[1]), None);
        }

        /// `volume write LABEL --for-location X [--move-to M]` (#493).
        fn for_location_cmd(label: &str, x: &str, move_to: Option<&str>) -> VolumeCommands {
            let mut cmd = write_cmd(label, false, move_to);
            if let VolumeCommands::Write { for_location, .. } = &mut cmd {
                *for_location = Some(x.to_string());
            }
            cmd
        }

        fn write_error(conn: &Connection, config: &Config, cmd: &VolumeCommands) -> String {
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            run(
                conn,
                &paths,
                config,
                cmd,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("refused")
            .to_string()
        }

        /// #493 (ADR-0012 items 150 and 151): a tape written for X is moved
        /// to X, so a `--move-to` that is not X is refused first, before the
        /// catalog is asked and before a device is resolved (this config has
        /// none). The same location twice is no contradiction.
        #[test]
        fn for_location_refuses_a_different_move_to_before_anything_else() {
            let conn = crate::db::open_memory().unwrap();
            let text = write_error(
                &conn,
                &Config::default(),
                &for_location_cmd(NEW, "offsite", Some("home")),
            );
            assert!(
                text.contains("--move-to \"home\" contradicts --for-location \"offsite\""),
                "{text}"
            );
            let text = write_error(
                &conn,
                &Config::default(),
                &for_location_cmd(NEW, "offsite", Some("offsite")),
            );
            assert!(!text.contains("contradicts"), "{text}");
            assert!(text.contains("location \"offsite\" not found"), "{text}");
        }

        /// #493: with nothing staged that has need at X the write is refused
        /// from the catalog, before the device is resolved, naming what stays
        /// staged and why. A warehouse X is refused naming deposits (item
        /// 157). Positive control: a staged set short of its floor with no
        /// copy at X is for X, so the write goes on to the volume (here
        /// absent, refused by name).
        #[test]
        fn for_location_writes_only_what_has_need_there_and_refuses_when_nothing_does() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), 2);
            add_shelf(&conn, "offsite");
            conn.execute(
                "INSERT INTO locations (name, kind) VALUES ('vault', 'warehouse')",
                [],
            )
            .unwrap();
            let t = tenant(&conn);
            let alpha = unit(&conn, t, "testlib/alpha");
            staged_version(&conn, alpha, 1, "current", dir.path(), 2);

            let text = write_error(&conn, &config, &for_location_cmd(NEW, "offsite", None));
            assert_eq!(
                text,
                "volume write --for-location offsite: no staged set has need at offsite \
                 (staged, but not for offsite: \"testlib/alpha\" v1 (no need at offsite)). \
                 Nothing was written and the drive was not touched. Stage what offsite needs \
                 with `tapectl stage for-location offsite --volume <LABEL>`."
            );
            let text = write_error(&conn, &config, &for_location_cmd(NEW, "vault", None));
            assert!(text.contains("volume deposit add"), "{text}");

            let beta = unit(&conn, t, "testlib/beta");
            staged_version(&conn, beta, 1, "current", dir.path(), 1);
            let mut config = drive_config(dir.path());
            config.defaults.min_copies = 2;
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            let err = run(
                &conn,
                &paths,
                &config,
                &for_location_cmd(NEW, "offsite", None),
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("no such volume");
            assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err:?}");
            let selected =
                crate::for_location::staged_sets_for_location(&conn, &config, "offsite").unwrap();
            assert_eq!(
                selected
                    .for_location
                    .iter()
                    .map(|s| s.unit.as_str())
                    .collect::<Vec<_>>(),
                ["testlib/beta"]
            );
            assert_eq!(
                not_for_location_line("offsite", &selected).unwrap(),
                "volume write --for-location offsite: 1 staged set not for offsite stay \
                 staged: \"testlib/alpha\" v1 (no need at offsite)"
            );
            let json = for_location_json(
                serde_json::json!({"label": "L"}),
                Some(&("offsite".to_string(), selected)),
            );
            assert_eq!(json["for_location"], "offsite");
            assert_eq!(json["not_for_location"][0]["unit"], "testlib/alpha");
            assert_eq!(json["not_for_location"][0]["why"], "no need at offsite");
            let plain = for_location_json(serde_json::json!({}), None);
            assert_eq!(plain["for_location"], serde_json::Value::Null);
            assert_eq!(plain["not_for_location"], serde_json::json!([]));
        }

        /// The shared-place fixture (#493): `testlib/alpha` v1 staged whole
        /// on disk, with one copy on the sealed volume `V-u1-v1-0`; the shelves
        /// `home` and `offsite`; and the destination `NEW`, initialised and
        /// shelved at `home` (where `volume init` puts a cartridge shelved
        /// there). `min_copies` is 2, so alpha is one copy short of its floor.
        struct SharedPlace {
            conn: Connection,
            dir: tempfile::TempDir,
            copy: String,
            home: i64,
            offsite: i64,
        }

        fn shared_place() -> SharedPlace {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
            let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);
            // Whole at its recorded size, so the write passes the on-disk check.
            std::fs::write(&s.file, [0u8; 19]).unwrap();
            let home = add_shelf(&conn, "home");
            let offsite = add_shelf(&conn, "offsite");
            add_destination(&conn, home);
            SharedPlace {
                conn,
                dir,
                copy: s.volumes[0].clone(),
                home,
                offsite,
            }
        }

        /// `NEW`, initialised at `location`, as `volume init` leaves it.
        fn add_destination(conn: &Connection, location: i64) -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, location_id)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized', ?2)",
                rusqlite::params![NEW, location],
            )
            .unwrap();
            conn.last_insert_rowid()
        }

        impl SharedPlace {
            fn copy_at(&self, location: i64) {
                self.conn
                    .execute(
                        "UPDATE volumes SET location_id = ?1 WHERE label = ?2",
                        rusqlite::params![location, self.copy],
                    )
                    .unwrap();
            }

            /// `cmd` through the real arm, with the drive config (no drive
            /// is there, and no key: the write stops after the check), and
            /// the shared-place verdicts it reached.
            fn verdicts(&self, config: &Config, cmd: &VolumeCommands) -> Vec<Option<String>> {
                crate::volume::write::shared_place_log::take();
                let tmp = tempfile::TempDir::new().unwrap();
                let paths = TapectlPaths::new(tmp.path().join("home"));
                run(
                    &self.conn,
                    &paths,
                    config,
                    cmd,
                    Globals {
                        yes: true,
                        ..Globals::default()
                    },
                )
                .expect_err("no key and no drive: the write stops after the check");
                crate::volume::write::shared_place_log::take()
            }
        }

        /// The one warning a verdict list holds.
        fn the_warning(verdicts: Vec<Option<String>>) -> String {
            match verdicts.as_slice() {
                [Some(w)] => w.clone(),
                other => panic!("expected one warning, got {other:?}"),
            }
        }

        /// #493 (ADR-0012 2026-10-07 item 26): `volume write --move-to Y`
        /// judges the shared place where the tape goes. Shelved at home and
        /// moved offsite, a copy at home draws no warning, and one already
        /// offsite is named with the tape moved there. Positive controls: the
        /// check ran each time (one verdict per write), and a plain write
        /// still judges the volume's own place, as does a `--move-to` naming
        /// the shelf it is already on.
        #[test]
        fn move_to_judges_the_shared_place_where_the_tape_goes() {
            let f = shared_place();
            let config = drive_config(f.dir.path());
            let moved = write_cmd(NEW, false, Some("offsite"));
            let plain = write_cmd(NEW, false, None);

            f.copy_at(f.home);
            assert_eq!(f.verdicts(&config, &moved), vec![None]);
            let w = the_warning(f.verdicts(&config, &plain));
            assert!(
                w.starts_with("warning: volume \"V-NEW\" is at location \"home\", where")
                    && w.contains("testlib/alpha v1 (volume \"V-u1-v1-0\")"),
                "{w}"
            );
            let w = the_warning(f.verdicts(&config, &write_cmd(NEW, false, Some(" home"))));
            assert!(w.contains("is at location \"home\""), "{w}");

            f.copy_at(f.offsite);
            let w = the_warning(f.verdicts(&config, &moved));
            assert!(
                w.starts_with(
                    "warning: volume \"V-NEW\" is moved to location \"offsite\" after this \
                     write, where these versions already have a copy: testlib/alpha v1 (volume \
                     \"V-u1-v1-0\")."
                ),
                "{w}"
            );
            assert_eq!(f.verdicts(&config, &plain), vec![None]);
        }

        /// #493: `volume write --for-location X` judges X, where the tape
        /// goes. A copy at home: alpha, one short of its floor with no copy
        /// offsite, is for offsite (item 158), and no warning. A copy
        /// already offsite: with a target of two there alpha is still for
        /// offsite (item 158's first group), and the warning names offsite.
        #[test]
        fn for_location_judges_the_shared_place_at_x() {
            let f = shared_place();
            let mut config = drive_config(f.dir.path());
            let cmd = for_location_cmd(NEW, "offsite", None);

            f.copy_at(f.home);
            assert_eq!(f.verdicts(&config, &cmd), vec![None]);

            f.copy_at(f.offsite);
            config.defaults.copies_at.insert("offsite".into(), 2);
            let w = the_warning(f.verdicts(&config, &cmd));
            assert!(
                w.contains("volume \"V-NEW\" is moved to location \"offsite\" after this write")
                    && w.contains("testlib/alpha v1 (volume \"V-u1-v1-0\")"),
                "{w}"
            );
        }

        /// #493: `volume write --init --move-to Y`, the one-command copy,
        /// takes the same path. Its write half is [`DriveWriteSteps::write`]
        /// with the arm's one `moved_to`, here behind a scripted init (no
        /// drive here) that shelves the new volume at home as `volume init`
        /// would. The arm builds its one `DriveWriteSteps` with `moved_to`
        /// from `move_to` whatever `--init` says, pinned on the source.
        #[test]
        fn init_and_move_to_judges_the_shared_place_where_the_tape_goes() {
            /// The scripted init, then the real write.
            struct InitThenWrite<'a> {
                conn: &'a Connection,
                home: i64,
                write: DriveWriteSteps<'a>,
            }
            impl WriteSteps for InitThenWrite<'_> {
                fn preflight(&self, _label: &str) -> Result<()> {
                    Ok(())
                }
                fn init(&self, _label: &str, _force: bool) -> Result<Initialized> {
                    Ok(Initialized {
                        volume_id: add_destination(self.conn, self.home),
                        medium: fake_medium(),
                    })
                }
                fn write(&self, label: &str, force: bool) -> Result<()> {
                    self.write.write(label, force)
                }
            }

            for (copy_at_offsite, expect_warning) in [(false, false), (true, true)] {
                let f = shared_place();
                f.conn
                    .execute("DELETE FROM volumes WHERE label = ?1", [NEW])
                    .unwrap();
                f.copy_at(if copy_at_offsite { f.offsite } else { f.home });
                let config = drive_config(f.dir.path());
                let tmp = tempfile::TempDir::new().unwrap();
                let paths = TapectlPaths::new(tmp.path().join("home"));
                let steps = InitThenWrite {
                    conn: &f.conn,
                    home: f.home,
                    write: DriveWriteSteps {
                        conn: &f.conn,
                        paths: &paths,
                        config: &config,
                        device: NOT_A_DRIVE,
                        flags: write::WriteFlags {
                            force: false,
                            allow_missing_escrow: false,
                            prewrite_hash: false,
                            full_confirm: true,
                            assume_yes: true,
                        },
                        scope: write::StagedScope::Every,
                        moved_to: Some("offsite".into()),
                        for_location: None,
                        keep: StagingKeep::Release,
                        barcode: None,
                    },
                };
                crate::volume::write::shared_place_log::take();
                write_and_follow(
                    &f.conn,
                    &config,
                    &steps,
                    &request(true, false, Some("offsite")),
                )
                .expect_err("no key and no drive: the write stops after the check");
                let verdicts = crate::volume::write::shared_place_log::take();
                if expect_warning {
                    let w = the_warning(verdicts);
                    assert!(w.contains("is moved to location \"offsite\""), "{w}");
                } else {
                    assert_eq!(verdicts, vec![None]);
                }
            }

            const SRC: &str = include_str!("volume.rs");
            let prod = crate::source_walk::production_text(SRC);
            let arm = &prod[prod.find("VolumeCommands::Write {\n").unwrap()
                ..prod.find("VolumeCommands::Resume {\n").unwrap()];
            assert_eq!(
                arm.matches("DriveWriteSteps {").count(),
                1,
                "one set of steps"
            );
            assert_eq!(
                arm.matches("moved_to: move_to.as_deref().map(|to| to.trim().to_string()),")
                    .count(),
                1,
                "the steps' moved_to is the arm's move_to"
            );
        }
    }

    /// Issue #435: the loaded tape as a volume reference — the flag surface
    /// of `volume verify`, `write` and `resume`, `volume identify`'s note on
    /// what the catalog makes of the tape, and the `--loaded` arm's first act.
    mod loaded_tape {
        use super::*;
        use clap::Parser;

        fn try_parse(args: &[&str]) -> std::result::Result<VolumeCommands, clap::Error> {
            let mut argv = vec!["tapectl", "volume"];
            argv.extend_from_slice(args);
            crate::cli::Cli::try_parse_from(argv).map(|cli| match cli.command {
                crate::cli::Commands::Volume { command } => command,
                other => panic!("not a volume command: {other:?}"),
            })
        }

        /// Issue #483: `volume rewrite`'s flag surface. SOURCE and `--label`
        /// together, or `--resume` alone; the typed consent has its own flag
        /// and there is no `--force` (the Tier-2 waiver is the global
        /// `--yes`, which does not reach the typed consent).
        #[test]
        fn rewrite_takes_a_source_and_a_label_or_a_resume() {
            let VolumeCommands::Rewrite {
                source,
                label,
                resume,
                only_copy_on_staging,
                with_staged,
                keep_staging,
                ..
            } = try_parse(&["rewrite", "L6-0001", "--label", "L6-0009"]).unwrap()
            else {
                panic!("a rewrite");
            };
            assert_eq!(source.as_deref(), Some("L6-0001"));
            assert_eq!(label.as_deref(), Some("L6-0009"));
            assert!(resume.is_none() && only_copy_on_staging.is_none());
            assert!(!with_staged && !keep_staging, "both default off");

            let VolumeCommands::Rewrite {
                resume,
                source,
                label,
                ..
            } = try_parse(&["rewrite", "--resume", "L6-0009"]).unwrap()
            else {
                panic!("a rewrite");
            };
            assert_eq!(resume.as_deref(), Some("L6-0009"));
            assert!(source.is_none() && label.is_none());

            let VolumeCommands::Rewrite {
                only_copy_on_staging,
                with_staged,
                keep_staging,
                ..
            } = try_parse(&[
                "rewrite",
                "L6-0001",
                "--label",
                "L6-0009",
                "--only-copy-on-staging",
                "L6-0001",
                "--with-staged",
                "--keep-staging",
            ])
            .unwrap()
            else {
                panic!("a rewrite");
            };
            assert_eq!(only_copy_on_staging.as_deref(), Some("L6-0001"));
            assert!(with_staged && keep_staging);

            for bad in [
                &["rewrite", "L6-0001"][..],
                &["rewrite", "--label", "L6-0009"],
                &["rewrite"],
                &["rewrite", "L6-0001", "--label", "N", "--resume", "N"],
                &["rewrite", "--resume", "N", "--only-copy-on-staging", "S"],
                &["rewrite", "--resume", "N", "--with-staged"],
                &["rewrite", "L6-0001", "--label", "N", "--force"],
                &["rewrite", "--resume", "N", "--force"],
            ] {
                assert!(try_parse(bad).is_err(), "{bad:?} must be a usage error");
            }
        }

        #[test]
        fn verify_takes_a_label_or_none() {
            let VolumeCommands::Verify { label, .. } = try_parse(&["verify", "L6-0002"]).unwrap()
            else {
                panic!("a verify");
            };
            assert_eq!(label.as_deref(), Some("L6-0002"));
            let VolumeCommands::Verify { label, quick, .. } =
                try_parse(&["verify", "--quick"]).unwrap()
            else {
                panic!("a verify");
            };
            assert!(label.is_none() && quick, "the loaded tape, quick");
        }

        /// A write or a resume names its volume, or says `--loaded`: one
        /// answer to the question, never two and never none.
        #[test]
        fn write_and_resume_take_a_label_or_loaded_never_both_or_neither() {
            let fields = |cmd: VolumeCommands| match cmd {
                VolumeCommands::Write { label, loaded, .. }
                | VolumeCommands::Resume { label, loaded, .. } => (label, loaded),
                other => panic!("not a write or a resume: {other:?}"),
            };
            for cmd in ["write", "resume"] {
                let (label, loaded) = fields(try_parse(&[cmd, "--loaded"]).unwrap());
                assert!(label.is_none() && loaded, "{cmd} --loaded");
                let (label, loaded) = fields(try_parse(&[cmd, "L6-0003"]).unwrap());
                assert_eq!((label.as_deref(), loaded), (Some("L6-0003"), false));

                let both = try_parse(&[cmd, "L6-0003", "--loaded"]).unwrap_err();
                assert_eq!(
                    both.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{cmd}"
                );
                let neither = try_parse(&[cmd]).unwrap_err();
                assert_eq!(
                    neither.kind(),
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "{cmd}"
                );
            }
        }

        /// `--init` initialises a volume it NAMES: with no label there is
        /// nothing to initialise as, and `--loaded` is the other answer.
        #[test]
        fn init_needs_the_label_and_excludes_loaded() {
            assert!(try_parse(&["write", "L6-0003", "--init"]).is_ok());
            let err = try_parse(&["write", "--loaded", "--init"]).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{err}"
            );
            let err = try_parse(&["write", "--init"]).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{err}"
            );
        }

        /// The `--loaded` arm's first act is to read the tape, through the
        /// drive `volume identify` uses: with none to read it stops there,
        /// before the write — an error from the read (not the "takes a label"
        /// refusal), and nothing recorded.
        #[test]
        fn loaded_write_and_resume_read_the_tape_before_anything_else() {
            let conn = crate::db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut config = Config::default();
            config.backends.lto.push(crate::config::LtoBackendConfig {
                name: "lto0".into(),
                device_tape: "/nonexistent/tapectl-435-nst".into(),
                device_sg: "/nonexistent/tapectl-435-sg".into(),
                generation: "LTO-6".into(),
                capacity_override: None,
                fill_ceiling: 1.0,
                enospc_buffer: "0".into(),
                post_warning_bytes: None,
            });
            let paths = TapectlPaths::new(dir.path().join("home"));
            let device = Some("/nonexistent/tapectl-435-nst".to_string());
            for cmd in [
                VolumeCommands::Write {
                    label: None,
                    loaded: true,
                    device: device.clone(),
                    force: false,
                    init: false,
                    barcode: None,
                    move_to: None,
                    allow_missing_escrow: false,
                    prewrite_hash: false,
                    fill_ceiling: None,
                    full_confirm: false,
                    keep_staging: false,
                    for_location: None,
                    keep_staging_for_locations: false,
                },
                VolumeCommands::Resume {
                    label: None,
                    loaded: true,
                    device: device.clone(),
                    prewrite_hash: false,
                    full_confirm: false,
                    keep_staging: false,
                    move_to: None,
                },
            ] {
                let err = run(
                    &conn,
                    &paths,
                    &config,
                    &cmd,
                    Globals {
                        yes: true,
                        ..Globals::default()
                    },
                )
                .expect_err("no tape to read");
                let text = err.to_string();
                assert!(!text.contains("takes a label or --loaded"), "{text}");
                assert!(
                    !text.contains("volume not found"),
                    "the write was not reached: {text}"
                );
                assert_eq!(
                    crate::error::ErrorContract::Write.exit_code(&anyhow::Error::from(err)),
                    crate::error::EXIT_ERROR
                );
            }
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0);
        }
    }

    /// ADR-0012 2026-10-07 item 33 and the ruling on its question 2:
    /// `volume compact`'s step 3 refused for CONSENT after step 2 sealed and
    /// confirmed the destination is a warning naming `volume compact-finish
    /// --force`, and the command exits 0. A Tier-3 refusal (content not
    /// carried forward) is not: it stays the error it was, non-zero.
    mod compact_step3_outcome_by_refusal {
        use super::*;

        #[test]
        fn a_consent_refusal_is_a_warning_naming_compact_finish_with_force() {
            for text in [
                "retire volume \"L6-SRC\" refused: non-interactive session",
                "retire volume \"L6-SRC\": aborted, not confirmed",
            ] {
                let w = compact_step3_outcome("L6-SRC", "L6-DST", TapectlError::Other(text.into()))
                    .unwrap_or_else(|e| panic!("{text}: a consent refusal warns, got {e}"));
                assert!(
                    w.starts_with(
                        "warning: volume \"L6-DST\" is sealed and confirmed and counts as a \
                         copy, but step 3, retiring the source \"L6-SRC\", did not finish: "
                    ),
                    "{w}"
                );
                assert!(
                    w.ends_with("To finish it: tapectl volume compact-finish L6-SRC --force"),
                    "{w}"
                );
            }
        }

        /// #618's pin: `compact_step3_outcome` tells a consent refusal by
        /// two substrings of `cli::consent`'s own texts. The test above
        /// writes those texts by hand, so it would go on passing if consent's
        /// wording changed and the outcome stopped matching it. Here the
        /// refusals are made by consent itself, for compaction's own action
        /// (`compact_finish`'s), with and without facts: off a terminal with
        /// no `--yes`, and a "no" at the prompt. Each must still be the
        /// warning, and so exit 0.
        #[test]
        fn consents_own_refusals_are_still_a_warning() {
            let action = "retire volume \"L6-SRC\" (compact-finish)";
            let facts =
                ["unit \"u\" v1 would be left with 1 copy, below its policy of 2".to_string()];
            for facts in [&[][..], &facts[..]] {
                let refusals = [
                    crate::cli::consent::confirm_with(action, facts, false, false, || {
                        panic!("off a terminal, consent never reads stdin")
                    }),
                    crate::cli::consent::confirm_with(action, facts, false, true, || {
                        Ok("n\n".to_string())
                    }),
                ];
                for refusal in refusals {
                    let err = refusal.expect_err("no --yes and no \"y\": consent refuses");
                    let text = err.to_string();
                    let w = compact_step3_outcome("L6-SRC", "L6-DST", err).unwrap_or_else(|e| {
                        panic!(
                            "consent's refusal ({text}) is no longer matched by \
                             compact_step3_outcome, which returned it as an error: {e}"
                        )
                    });
                    assert!(
                        w.ends_with("To finish it: tapectl volume compact-finish L6-SRC --force"),
                        "{w}"
                    );
                }
            }
        }

        #[test]
        fn a_tier3_refusal_keeps_its_error_and_its_non_zero_exit() {
            let text = "refusing to retire \"L6-SRC\": it holds the last eligible copy";
            let err = compact_step3_outcome("L6-SRC", "L6-DST", TapectlError::Other(text.into()))
                .expect_err("content not carried forward does not stand: no exit 0");
            assert_eq!(err.to_string(), text, "the message is unchanged");
            assert_eq!(
                crate::error::ErrorContract::Write.exit_code(&anyhow::Error::from(err)),
                crate::error::EXIT_ERROR,
                "the exit it had before item 33"
            );
        }

        /// The Compact arm routes step 3's failure through
        /// `compact_step3_outcome`, propagating its `Err` with `?`.
        #[test]
        fn the_compact_arm_routes_step_3_through_the_outcome() {
            const SRC: &str = include_str!("volume.rs");
            let start = SRC.find("VolumeCommands::Compact {\n").unwrap();
            let arm = &SRC[start..start + SRC[start..].find("VolumeCommands::Deposit").unwrap()];
            assert!(
                arm.contains(
                    "match recovery::compact_finish(conn, config, label, *force || yes) {"
                ),
                "{arm}"
            );
            assert!(
                arm.contains("compact_step3_outcome(label, dest_label, e)?"),
                "{arm}"
            );
        }
    }

    /// Issue #144 (ADR-0012 2026-10-07 item 26): `volume plan
    /// --policy-aware` lists first the staged units a write would help.
    /// `big` v2 is staged and larger, but `big` v1 already has the default
    /// two copies; `small` v1 is staged with none.
    #[test]
    fn plan_rows_put_the_units_with_findings_first_under_policy_aware() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
             INSERT INTO units (uuid, name, tenant_id, status) VALUES
                 ('u-big', 'big', 1, 'active'), ('u-small', 'small', 1, 'active');
             INSERT INTO snapshots (id, unit_id, version, snapshot_type, status, source_path) VALUES
                 (1, 1, 1, 'full', 'current', '/b'), (2, 1, 2, 'full', 'staged', '/b'),
                 (3, 2, 1, 'full', 'staged', '/s');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size, total_encrypted_size) VALUES
                 (1, 1, 'cleaned', 524288, 50), (2, 2, 'staged', 524288, 100),
                 (3, 3, 'staged', 524288, 10);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status) VALUES
                 (1, 'S1', 'lto', 'p', 1, 'sealed'), (2, 'S2', 'lto', 'p', 1, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status) VALUES
                 (1, 1, 1, 'completed'), (1, 1, 2, 'completed');",
        )
        .unwrap();
        let config = Config::default();
        let units = |rows: &[PlanRow]| rows.iter().map(|r| r.unit.clone()).collect::<Vec<_>>();

        let plain = staged_plan_rows(&conn, &config, false).unwrap();
        assert_eq!(units(&plain), ["big", "small"], "largest first");
        assert!(plain.iter().all(|r| r.finding.is_none()));

        let aware = staged_plan_rows(&conn, &config, true).unwrap();
        assert_eq!(units(&aware), ["small", "big"]);
        assert_eq!(aware[0].finding.as_deref(), Some("0 of 2 copies"));
        assert_eq!(aware[1].finding, None);
    }

    /// #493 (ADR-0012 item 160): `volume plan --policy-aware` counts a
    /// per-location shortfall as a need. `big` and `mapped` both have their
    /// two copies (at `home`) and a newer version staged, `big`'s larger; with
    /// no map neither has a finding. Once `mapped`'s dotfile map (frozen in
    /// the catalog: it has no path) asks for a copy at `offsite`, it is listed
    /// first, short at `offsite` though it meets its copy floor; a map adding
    /// up to 3 raises the floor too.
    #[test]
    fn plan_rows_count_a_per_location_shortfall_as_a_need() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
             INSERT INTO locations (id, name, kind) VALUES (1, 'home', 'shelf'),
                                                         (2, 'offsite', 'shelf');
             INSERT INTO units (uuid, name, tenant_id, status) VALUES
                 ('u-big', 'big', 1, 'active'), ('u-mapped', 'mapped', 1, 'active');
             INSERT INTO snapshots (id, unit_id, version, snapshot_type, status, source_path) VALUES
                 (1, 1, 1, 'full', 'current', '/b'), (2, 1, 2, 'full', 'staged', '/b'),
                 (3, 2, 1, 'full', 'current', '/m'), (4, 2, 2, 'full', 'staged', '/m');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size, total_encrypted_size) VALUES
                 (1, 1, 'cleaned', 524288, 50), (2, 2, 'staged', 524288, 100),
                 (3, 3, 'cleaned', 524288, 50), (4, 4, 'staged', 524288, 10);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status,
                                  location_id) VALUES
                 (1, 'S1', 'lto', 'p', 1, 'sealed', 1), (2, 'S2', 'lto', 'p', 1, 'sealed', 1);
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status) VALUES
                 (1, 1, 1, 'completed'), (1, 1, 2, 'completed'),
                 (3, 3, 1, 'completed'), (3, 3, 2, 'completed');",
        )
        .unwrap();
        let config = Config::default();
        let listed = |conn: &Connection| {
            staged_plan_rows(conn, &config, true)
                .unwrap()
                .into_iter()
                .map(|r| (r.unit, r.finding))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(&conn),
            [("big".to_string(), None), ("mapped".to_string(), None)],
            "no map: no finding, largest first"
        );

        conn.execute(
            "UPDATE units SET copies_at_frozen = '{\"offsite\":1}' WHERE name = 'mapped'",
            [],
        )
        .unwrap();
        assert_eq!(
            listed(&conn),
            [
                ("mapped".to_string(), Some("no copy at offsite".to_string())),
                ("big".to_string(), None)
            ]
        );

        conn.execute(
            "UPDATE units SET copies_at_frozen = '{\"home\":1,\"offsite\":2}'
              WHERE name = 'mapped'",
            [],
        )
        .unwrap();
        assert_eq!(
            listed(&conn)[0],
            (
                "mapped".to_string(),
                Some("2 of 3 copies; no copy at offsite".to_string())
            )
        );
    }

    /// Issue #144 review: one staged unit whose dotfile `[policy]` cannot be
    /// resolved (edited after staging) must not abort the whole
    /// `volume plan --policy-aware` listing. Like `audit`, the row is shown
    /// with the error as its finding, in the first group.
    #[test]
    fn plan_rows_show_an_unresolvable_policy_as_a_finding() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".tapectl-unit.toml"),
            "[unit]\nuuid = \"u-bad\"\nname = \"bad\"\ncreated = \"2026-01-01T00:00:00Z\"\n\
             tenant = \"t\"\n\n[policy]\ncompression = \"bogus\"\n",
        )
        .unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
             INSERT INTO units (uuid, name, tenant_id, status) VALUES ('u-big', 'big', 1, 'active');
             INSERT INTO snapshots (id, unit_id, version, snapshot_type, status, source_path) VALUES
                 (1, 1, 1, 'full', 'current', '/b'), (2, 1, 2, 'full', 'staged', '/b');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size, total_encrypted_size) VALUES
                 (1, 1, 'cleaned', 524288, 50), (2, 2, 'staged', 524288, 100);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status) VALUES
                 (1, 'S1', 'lto', 'p', 1, 'sealed'), (2, 'S2', 'lto', 'p', 1, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status) VALUES
                 (1, 1, 1, 'completed'), (1, 1, 2, 'completed');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('u-bad', 'bad', 1, ?1, 'active')",
            [dir.path().to_string_lossy().to_string()],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO snapshots (id, unit_id, version, snapshot_type, status, source_path) VALUES
                 (3, 2, 1, 'full', 'staged', '/s');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size, total_encrypted_size) VALUES
                 (3, 3, 'staged', 524288, 10);",
        )
        .unwrap();

        let rows = staged_plan_rows(&conn, &Config::default(), true)
            .expect("one unit's policy fault must not abort the listing");
        let units: Vec<&str> = rows.iter().map(|r| r.unit.as_str()).collect();
        assert_eq!(units, ["bad", "big"], "the unresolvable unit sorts first");
        let finding = rows[0].finding.as_deref().unwrap();
        assert!(
            finding.starts_with("policy unresolvable: ") && finding.contains("compression"),
            "the finding names the fault: {finding}"
        );
        assert_eq!(rows[1].finding, None);
    }

    /// Issue #146: `volume compact`'s destination-label prompt had no
    /// terminal check, so a non-interactive run blocked forever on a handle
    /// nobody would ever write to — the issue #33 failure shape ADR-0008
    /// names by name. Issue #358: `--to` then skipped the prompt — and with
    /// it the only pause in the flow — so on its one drive step 2 wrote to
    /// the source tape still loaded. Every test here injects both the TTY
    /// answer and the read; the real stdin is never touched, exactly as
    /// `cli::consent`'s own tests avoid the ambient terminal.
    mod compact_destination {
        use super::*;
        use std::cell::Cell;

        const SRC: &str = "L6-SRC";
        const DEV: &str = "/nonexistent/tapectl-compact-nst";

        /// U1: under `--json` the compact progress lines go to stderr so
        /// stdout keeps to the one document; in text mode they stay on stdout.
        #[test]
        fn compact_progress_goes_to_stderr_under_json() {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            compact_say_to(true, "  Write completed", &mut out, &mut err);
            assert!(out.is_empty(), "stdout must stay empty under --json");
            assert_eq!(err, b"  Write completed\n");
            // Positive control: text mode is unchanged, on stdout.
            let (mut out, mut err) = (Vec::new(), Vec::new());
            compact_say_to(false, "  Write completed", &mut out, &mut err);
            assert_eq!(out, b"  Write completed\n");
            assert!(err.is_empty());
        }

        /// U1: the swap prompts are said through the caller's `say`, which
        /// is what routes them to stderr under `--json`.
        #[test]
        fn swap_prompts_are_said_not_printed() {
            let mut said = Vec::new();
            swap_to_destination_with(
                Some("L6-DST"),
                SRC,
                DEV,
                true,
                &mut |l| said.push(l.to_string()),
                || Ok("\n".to_string()),
            )
            .unwrap();
            assert_eq!(said.len(), 1);
            assert!(said[0].starts_with("\nUnload \"L6-SRC\""));
            let mut said = Vec::new();
            swap_to_destination_with(
                None,
                SRC,
                DEV,
                true,
                &mut |l| said.push(l.to_string()),
                || Ok("L6-DST\n".to_string()),
            )
            .unwrap();
            assert!(said[0].contains("enter its volume label:"));
        }

        /// Issue #358, the crux: `--to` names the destination, it does not
        /// skip the swap. One `--device` serves both steps, so the flow must
        /// stop for the operator to unload the source and load the
        /// destination — with `--to` exactly as without it.
        #[test]
        fn to_still_pauses_for_the_cartridge_swap() {
            let read = Cell::new(false);
            let label =
                swap_to_destination_with(Some("L6-DST"), SRC, DEV, true, &mut |_| {}, || {
                    read.set(true);
                    Ok("\n".to_string())
                })
                .unwrap();
            assert_eq!(label, "L6-DST");
            assert!(
                read.get(),
                "the flow must wait for the operator to swap cartridges, --to or not"
            );
        }

        /// Ctrl-D at the swap prompt is not "I swapped": nothing is written,
        /// and the refusal says how to finish later from the staged slices.
        #[test]
        fn end_of_input_at_the_swap_prompt_stops_before_writing() {
            let err = swap_to_destination_with(Some("L6-DST"), SRC, DEV, true, &mut |_| {}, || {
                Ok(String::new())
            })
            .expect_err("no answer is not a confirmed swap");
            let msg = err.to_string();
            assert!(msg.contains("volume compact-write --to L6-DST"), "{msg}");
        }

        /// Never reached through `run` (the up-front refusal comes first),
        /// but the rule is absolute: a non-terminal is never read.
        #[test]
        fn non_tty_never_reads_stdin_at_the_swap() {
            for to in [None, Some("L6-DST")] {
                let err = swap_to_destination_with(to, SRC, DEV, false, &mut |_| {}, || {
                    panic!("must never attempt to read stdin when non-TTY")
                });
                assert!(err.is_err(), "{to:?}");
            }
        }

        /// Issue #358: with no terminal nobody can swap cartridges, so the
        /// whole command is refused BEFORE step 1 — not after a multi-hour
        /// read — naming the three separate steps that do work unattended.
        #[test]
        fn non_tty_refuses_before_step_1_naming_the_three_step_recipe() {
            for (to, dest) in [(Some("L6-DST"), "L6-DST"), (None, "<DEST>")] {
                let err = refuse_unattended_compact(false, SRC, to)
                    .expect_err("no terminal, nobody to swap cartridges");
                let msg = err.to_string();
                assert!(msg.contains("refused"), "{msg}");
                assert!(msg.contains("terminal"), "{msg}");
                for step in [
                    format!("tapectl volume compact-read {SRC}"),
                    format!("tapectl volume compact-write --to {dest}"),
                    format!("tapectl volume compact-finish {SRC}"),
                ] {
                    assert!(msg.contains(&step), "missing `{step}`: {msg}");
                }
            }
        }

        #[test]
        fn a_tty_is_not_refused_up_front() {
            assert_eq!(
                refuse_unattended_compact(true, SRC, Some(" L6-DST\n")).unwrap(),
                Some("L6-DST".to_string()),
                "--to is trimmed"
            );
            assert_eq!(refuse_unattended_compact(true, SRC, None).unwrap(), None);
        }

        /// An empty `--to` is a mistake, not a request to prompt — and it is
        /// caught before step 1 now, not after the read.
        #[test]
        fn an_empty_to_is_rejected_before_step_1() {
            for is_tty in [true, false] {
                let err = refuse_unattended_compact(is_tty, SRC, Some("   "))
                    .expect_err("an empty --to is a mistake");
                assert!(err.to_string().contains("--to"), "{err}");
            }
        }

        /// Without `--to` the one prompt is still both the swap and the
        /// label, and it names the source to unload.
        #[test]
        fn a_tty_without_to_prompts_and_trims_the_answer() {
            let label = swap_to_destination_with(None, SRC, DEV, true, &mut |_| {}, || {
                Ok("  L6-DST \n".to_string())
            })
            .unwrap();
            assert_eq!(label, "L6-DST");
        }

        /// A bare Enter is not a destination. It used to be caught after
        /// the read; it still is.
        #[test]
        fn an_empty_answer_on_a_tty_is_refused() {
            assert!(
                swap_to_destination_with(
                    None,
                    SRC,
                    DEV,
                    true,
                    &mut |_| {},
                    || Ok("\n".to_string())
                )
                .is_err()
            );
        }

        /// Through the real command arm: `volume compact --to` with no
        /// terminal (every test build — `stdin_is_terminal` is false under
        /// `cfg(test)`) refuses before step 1 touches the drive: no MAM
        /// read is journalled and no contact is recorded. Until #358 this
        /// read the whole source volume and then failed at File 0 of the
        /// source tape still loaded.
        #[test]
        fn volume_compact_to_without_a_terminal_refuses_before_touching_the_drive() {
            let conn = crate::db::open_memory().unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("home"));
            let mut config = Config::default();
            // A node that exists: the refusal under test is about the
            // terminal, and a drive that is off is refused before it.
            config.backends.lto.push(crate::config::LtoBackendConfig {
                name: "lto0".into(),
                device_tape: NOT_A_DRIVE.into(),
                device_sg: "/nonexistent/tapectl-compact-sg".into(),
                generation: "LTO-6".into(),
                capacity_override: None,
                fill_ceiling: 1.0,
                enospc_buffer: "0".into(),
                post_warning_bytes: None,
            });
            let cmd = VolumeCommands::Compact {
                label: SRC.into(),
                to: Some("L6-DST".into()),
                device: Some(NOT_A_DRIVE.into()),
                allow_missing_escrow: false,
                prewrite_hash: false,
                fill_ceiling: None,
                full_confirm: false,
                force: true,
            };
            let err = run(
                &conn,
                &paths,
                &config,
                &cmd,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("no terminal: nobody can swap the cartridges");
            let msg = err.to_string();
            assert!(
                msg.contains("tapectl volume compact-read L6-SRC"),
                "the refusal names the unattended recipe: {msg}"
            );
            let touched: i64 = conn
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM mam_journal)
                          + (SELECT COUNT(*) FROM cartridge_contacts)",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(touched, 0, "refused before step 1 read anything");
        }

        /// The code of `src` with comment lines dropped and every string
        /// literal's contents blanked, so a word in a message or a doc is
        /// neither a call nor a use of `to`.
        fn code_only(src: &str) -> String {
            let mut out = String::new();
            for line in src.lines().filter(|l| !l.trim_start().starts_with("//")) {
                let (mut in_str, mut escaped) = (false, false);
                for c in line.chars() {
                    if in_str {
                        match (escaped, c) {
                            (true, _) => escaped = false,
                            (false, '\\') => escaped = true,
                            (false, '"') => {
                                in_str = false;
                                out.push('"');
                            }
                            _ => {}
                        }
                    } else {
                        in_str = c == '"';
                        out.push(c);
                    }
                }
                out.push('\n');
            }
            out
        }

        /// Where `run`'s Compact arm takes the swap, or why it does not take
        /// it unconditionally.
        fn swap_is_unconditional(arm: &str) -> std::result::Result<(), String> {
            let code = code_only(arm);
            const SWAP: &str = "swap_to_destination(";
            if code.matches(SWAP).count() != 1 {
                return Err(format!(
                    "{} swap calls, not one",
                    code.matches(SWAP).count()
                ));
            }
            // At the arm's own statement level (12 spaces), so it sits in no
            // `if`, `match` arm or closure — and fed `--to` itself.
            let stmt =
                "            let dest_label = swap_to_destination(to.as_deref(), label, &device, json_output)?;";
            if !code.lines().any(|l| l == stmt) {
                return Err("the swap is not an unconditional statement of the arm".into());
            }
            let (read, swap, write) = (
                code.find("recovery::compact_read(").ok_or("no step 1")?,
                code.find(SWAP).unwrap(),
                code.find("recovery::compact_write(").ok_or("no step 2")?,
            );
            if !(read < swap && swap < write) {
                return Err("the swap is not between step 1's read and step 2's write".into());
            }
            // `to` is bound, checked once before step 1, and handed to the
            // swap — any other use is a decision taken on it.
            let uses = code
                .match_indices("to")
                .filter(|(i, _)| {
                    let ident = |c: char| c.is_alphanumeric() || c == '_';
                    !code[..*i].ends_with(ident) && !code[i + 2..].starts_with(ident)
                })
                .count();
            if uses != 4 {
                return Err(format!(
                    "`to` appears {uses} times: the binding, `let to =`, the pre-step-1 \
                     check and the swap make 4"
                ));
            }
            Ok(())
        }

        /// Issue #358's review: the pause with `--to` is proved above only at
        /// function level (`swap_to_destination_with`), and a test through
        /// `run` cannot reach it — under `cfg(test)` stdin is never a
        /// terminal, so `run` refuses before step 1. So nothing pinned that
        /// `run` still routes `--to` THROUGH the swap: a short-circuit there
        /// (`match to { Some(t) => t, None => swap_to_destination(..)? }`),
        /// the exact regression #358 fixed, would have left every test green.
        /// Pinned by source, with the checker's own negative controls.
        #[test]
        fn run_routes_to_through_the_swap_unconditionally() {
            let src = include_str!("volume.rs");
            assert!(src.contains("#[cfg(test)]\nmod tests"));
            let prod = crate::source_walk::production_text(src);
            let start = prod
                .find("        VolumeCommands::Compact {")
                .expect("run's Compact arm");
            let end = start
                + prod[start..]
                    .find("\n        VolumeCommands::Deposit {")
                    .expect("the arm after it");
            let arm = &prod[start..end];
            assert!(
                arm.contains("refuse_unattended_compact("),
                "positive control: the slice is the real arm"
            );
            assert_eq!(swap_is_unconditional(arm), Ok(()));

            // The fixed arm, reduced to the lines the checker reads, and
            // three ways back to the bug.
            let good = "        VolumeCommands::Compact {\n            to,\n        } => {\n            \
                        let to = refuse_unattended_compact(tty, label, to.as_deref())?;\n            \
                        let report = recovery::compact_read(conn)?;\n            \
                        let dest_label = swap_to_destination(to.as_deref(), label, &device, json_output)?;\n            \
                        recovery::compact_write(conn, &dest_label)?;\n        }\n";
            assert_eq!(swap_is_unconditional(good), Ok(()), "calibration");
            for (shape, bad) in [
                (
                    "a match that skips the swap for --to",
                    good.replace(
                        "            let dest_label = swap_to_destination(to.as_deref(), label, &device, json_output)?;",
                        "            let dest_label = match to {\n                Some(t) => t,\n                \
                         None => swap_to_destination(to.as_deref(), label, &device, json_output)?,\n            };",
                    ),
                ),
                (
                    "an early return when --to is given",
                    good.replace(
                        "            let report",
                        "            if to.is_some() {\n                return Ok(());\n            }\n            let report",
                    ),
                ),
                (
                    "the swap after the write",
                    good.replace(
                        "            let dest_label = swap_to_destination(to.as_deref(), label, &device, json_output)?;\n",
                        "",
                    ) + "            let dest_label = swap_to_destination(to.as_deref(), label, &device, json_output)?;\n",
                ),
            ] {
                assert!(swap_is_unconditional(&bad).is_err(), "not rejected: {shape}");
            }
        }
    }

    /// `volume deposit` validation (issue #73 / ADR-0006). These are the
    /// only two refusals the whole feature adds; everything else about a
    /// deposit is advisory.
    mod deposits {
        use super::*;
        use rusqlite::params;

        fn fixture() -> Connection {
            let (conn, _unit, _vol) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            conn.execute("DELETE FROM volume_deposits", []).unwrap();
            conn
        }

        fn add(conn: &Connection, label: &str, to: &str) -> Result<()> {
            run_deposit(
                conn,
                &DepositCommands::Add {
                    label: label.to_string(),
                    to: to.to_string(),
                    receipt: Some("rcpt-9".into()),
                    storage_class: Some("DEEP_ARCHIVE".into()),
                    notes: None,
                },
                Globals {
                    json: true,
                    ..Globals::default()
                },
            )
        }

        /// T8 (review round 1, ADR-0012 item 347 Q14): a catalog error in
        /// the volume or location lookup is that error, never "not found";
        /// and `--to` is trimmed as `volume move`'s destination is (#231).
        #[test]
        fn t8_a_lookup_error_is_not_not_found_and_to_is_trimmed() {
            let conn = fixture();
            add(&conn, "L6-0003", "glacier ").expect("a trailing space names the same warehouse");

            let conn = fixture();
            conn.execute_batch("ALTER TABLE locations RENAME TO locations_gone")
                .unwrap();
            let err = add(&conn, "L6-0003", "glacier").unwrap_err();
            assert!(
                matches!(err, crate::error::TapectlError::Database(_)),
                "{err:?}"
            );

            let conn = fixture();
            conn.execute_batch("ALTER TABLE volumes RENAME TO volumes_gone")
                .unwrap();
            let err = add(&conn, "L6-0003", "glacier").unwrap_err();
            assert!(
                matches!(err, crate::error::TapectlError::Database(_)),
                "{err:?}"
            );

            // Positive control: an unknown volume and an unknown location
            // are still "not found".
            let conn = fixture();
            assert!(matches!(
                add(&conn, "NO-SUCH", "glacier").unwrap_err(),
                crate::error::TapectlError::VolumeNotFound(_)
            ));
            let err = add(&conn, "L6-0003", "nowhere").unwrap_err().to_string();
            assert!(err.contains("location \"nowhere\" not found"), "{err}");
            // Review 15 #39 (X4-6): with the known locations, as everywhere.
            assert!(err.contains("(known locations: "), "{err}");
        }

        #[test]
        fn records_a_deposit_of_a_sealed_volume_at_a_warehouse() {
            let conn = fixture();
            add(&conn, "L6-0003", "glacier").expect("sealed volume + warehouse must be accepted");
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1);
            let receipt: Option<String> = conn
                .query_row("SELECT receipt FROM volume_deposits", [], |r| r.get(0))
                .unwrap();
            assert_eq!(receipt.as_deref(), Some("rcpt-9"));
        }

        #[test]
        fn refuses_a_shelf_location() {
            let conn = fixture();
            let err = add(&conn, "L6-0003", "home").expect_err(
                "a shelf is not a warehouse; recording a deposit there would \
                             claim a copy in a place nothing was copied to",
            );
            let msg = err.to_string();
            assert!(msg.contains("is a shelf, not a warehouse"), "{msg}");
        }

        /// T12 (review round 1): `deposit add`'s two eligibility refusals,
        /// whole, so the verdict it shares with `volume move`'s warehouse
        /// hint (`coverage::deposit_verdict`) cannot move a byte of them.
        #[test]
        fn t12_the_eligibility_refusals_are_worded_for_each_deposit_verdict() {
            let refusal = |update: &str| {
                let conn = fixture();
                conn.execute(update, []).unwrap();
                add(&conn, "L6-0003", "glacier").unwrap_err().to_string()
            };
            assert_eq!(
                refusal("UPDATE volumes SET status = 'active'"),
                "volume \"L6-0003\" is active, not sealed; only a sealed volume's bytes are \
                 final, so there is nothing durable to have deposited"
            );
            assert_eq!(
                refusal("UPDATE volumes SET observed_condition = 'quarantined'"),
                "volume \"L6-0003\" is sealed but its observed_condition is \"quarantined\" \
                 (ADR-0012, the 2026-09-17 amendment): a prior verify or write-time contact \
                 check found evidence this medium cannot be trusted, so there is nothing \
                 durable to have deposited. `--force` does not apply -- this is a fact the \
                 catalog recorded, not a risk judgement."
            );
        }

        #[test]
        fn refuses_a_volume_that_is_not_sealed() {
            let conn = fixture();
            conn.execute("UPDATE volumes SET status = 'active'", [])
                .unwrap();
            let err = add(&conn, "L6-0003", "glacier")
                .expect_err("unsealed bytes are not final, so nothing durable was deposited");
            let msg = err.to_string();
            assert!(msg.contains("is active, not sealed"), "{msg}");
        }

        /// ADR-0006: "a warehouse copy dies weeks after payment stops."
        /// When it does, the row must be removable -- a deposit that
        /// outlives its bytes keeps counting as a copy at `unit
        /// mark-tape-only` and `snapshot mark-reclaimable`, the two gates
        /// that decide whether local data may be deleted.
        #[test]
        fn a_deposit_can_be_un_recorded_and_stops_counting_as_a_copy() {
            let conn = fixture();
            add(&conn, "L6-0003", "glacier").unwrap();
            let before: i64 = conn
                .query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r.get(0))
                .unwrap();
            assert_eq!(before, 1);

            run_deposit(
                &conn,
                &DepositCommands::Remove {
                    label: "L6-0003".into(),
                    from: "glacier".into(),
                },
                Globals {
                    json: true,
                    ..Globals::default()
                },
            )
            .expect("a recorded deposit must be removable");

            let after: i64 = conn
                .query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r.get(0))
                .unwrap();
            assert_eq!(after, 0, "the row must be gone, not merely flagged");
        }

        const REFUSE_AUDIT_ROWS: &str =
            "CREATE TEMP TRIGGER refuse_the_audit_row BEFORE INSERT ON main.events
             BEGIN SELECT RAISE(ABORT, 'the audit row cannot be written'); END;";

        fn deposits(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r.get(0))
                .unwrap()
        }

        fn remove(conn: &Connection) -> Result<()> {
            run_deposit(
                conn,
                &DepositCommands::Remove {
                    label: "L6-0003".into(),
                    from: "glacier".into(),
                },
                Globals {
                    json: true,
                    ..Globals::default()
                },
            )
        }

        /// A-4 (#613): a deposit's row and its audit row are one
        /// transaction: with the audit row refused (a trigger in the test
        /// catalog), no deposit is recorded.
        #[test]
        fn a_deposit_is_rolled_back_when_its_audit_row_fails() {
            let conn = fixture();
            conn.execute_batch(REFUSE_AUDIT_ROWS).unwrap();
            let err = add(&conn, "L6-0003", "glacier").expect_err("the audit row is refused");
            assert!(err.to_string().contains("cannot be written"), "{err}");
            assert_eq!(deposits(&conn), 0, "the deposit is rolled back");
            conn.execute_batch("DROP TRIGGER temp.refuse_the_audit_row")
                .unwrap();
            add(&conn, "L6-0003", "glacier").expect("the control");
            assert_eq!(deposits(&conn), 1);
        }

        /// A-4 (#613): un-recording a deposit, the same: with the audit row
        /// refused, the deposit is still recorded.
        #[test]
        fn a_deposit_removal_is_rolled_back_when_its_audit_row_fails() {
            let conn = fixture();
            add(&conn, "L6-0003", "glacier").unwrap();
            conn.execute_batch(REFUSE_AUDIT_ROWS).unwrap();
            let err = remove(&conn).expect_err("the audit row is refused");
            assert!(err.to_string().contains("cannot be written"), "{err}");
            assert_eq!(deposits(&conn), 1, "the deposit is still recorded");
            conn.execute_batch("DROP TRIGGER temp.refuse_the_audit_row")
                .unwrap();
            remove(&conn).expect("the control");
            assert_eq!(deposits(&conn), 0);
        }

        /// Removing something that was never recorded is an error, not a
        /// silent success -- a quiet no-op would let an operator believe
        /// they had corrected the catalog when they had typoed a label.
        #[test]
        fn removing_a_deposit_that_was_never_recorded_errors() {
            let conn = fixture();
            let err = run_deposit(
                &conn,
                &DepositCommands::Remove {
                    label: "L6-0003".into(),
                    from: "glacier".into(),
                },
                Globals {
                    json: true,
                    ..Globals::default()
                },
            )
            .expect_err("nothing was recorded there");
            assert!(err.to_string().contains("no recorded deposit"), "{err}");
        }

        #[test]
        fn refuses_an_unknown_location_and_an_unknown_volume() {
            let conn = fixture();
            assert!(add(&conn, "L6-0003", "nowhere").is_err());
            assert!(add(&conn, "NO-SUCH-VOL", "glacier").is_err());
        }

        /// The UNIQUE(volume_id, location_id) constraint: the same volume
        /// cannot be deposited twice at one warehouse, which would
        /// double-count it as two copies.
        #[test]
        fn refuses_a_duplicate_deposit_of_the_same_volume_at_the_same_warehouse() {
            let conn = fixture();
            add(&conn, "L6-0003", "glacier").unwrap();
            assert!(add(&conn, "L6-0003", "glacier").is_err());
        }

        #[test]
        fn list_filters_by_volume_and_json_stdout_stays_parseable() {
            let conn = fixture();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES ('L6-0004', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            add(&conn, "L6-0003", "glacier").unwrap();
            add(&conn, "L6-0004", "glacier").unwrap();

            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM volume_deposits d JOIN volumes v ON v.id = d.volume_id
                     WHERE v.label = ?1",
                    params!["L6-0003"],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1);

            run_deposit(
                &conn,
                &DepositCommands::List {
                    volume: Some("L6-0003".into()),
                },
                Globals {
                    json: true,
                    ..Globals::default()
                },
            )
            .unwrap();
        }
    }

    /// ADR-0012 2026-10-07 item 33 (#423): `volume verify` says what it
    /// recorded of the write figures, or why it withheld them, in both
    /// outputs; `--json` carries `null` when it recorded nothing.
    #[test]
    fn verify_reports_the_write_figures_it_recorded_or_withheld() {
        use crate::volume::figures::Figures;
        let recorded = Figures::Recorded(vec![
            "num_data_files: 0 -> 1".to_string(),
            "write_completed event: (none) -> recorded".to_string(),
        ]);
        assert_eq!(
            figures_message("L6-0002", &recorded),
            "volume \"L6-0002\": recorded the write figures it was missing or had wrong: \
             num_data_files: 0 -> 1; write_completed event: (none) -> recorded"
        );
        assert_eq!(
            figures_json(Some(&recorded)),
            serde_json::json!({"recorded": [
                "num_data_files: 0 -> 1",
                "write_completed event: (none) -> recorded",
            ]})
        );
        let withheld = Figures::Withheld("the catalog records two slices".to_string());
        let msg = figures_message("L6-0002", &withheld);
        assert!(
            msg.contains("NOT recorded: the catalog records two slices"),
            "{msg}"
        );
        assert!(msg.ends_with("The verify itself passed."), "{msg}");
        assert_eq!(
            figures_json(Some(&withheld)),
            serde_json::json!({"withheld": "the catalog records two slices"})
        );
        assert_eq!(figures_json(None), serde_json::Value::Null);
    }

    #[test]
    fn verify_exit_code_clean_report_is_success() {
        let report = verify::VerifyReport {
            checked: 10,
            passed: 10,
            failed: 0,
            ..Default::default()
        };
        assert_eq!(verify_exit_code(&report), crate::error::EXIT_SUCCESS);
    }

    /// Issue #356 (CTO ruling 2026-09-28): a failure that proved nothing
    /// about the medium — a read error, a short read, a transport fault —
    /// left the volume untouched, and exits 3, never the 2 that now means
    /// "the medium is bad". Still non-zero: issue #45/H10 (a scheduled
    /// verify that could read nothing must not report success) stands.
    #[test]
    fn verify_exit_code_a_failure_that_proved_nothing_is_inconclusive() {
        let report = verify::VerifyReport {
            checked: 10,
            passed: 9,
            failed: 1,
            ..Default::default()
        };
        assert_eq!(
            verify_exit_code(&report),
            crate::error::EXIT_VERIFY_INCONCLUSIVE
        );
        assert_eq!(crate::error::EXIT_VERIFY_INCONCLUSIVE, 3, "the ruled value");
    }

    #[test]
    fn verify_exit_code_all_failed_without_medium_evidence_is_inconclusive() {
        let report = verify::VerifyReport {
            checked: 3,
            passed: 0,
            failed: 3,
            ..Default::default()
        };
        assert_eq!(
            verify_exit_code(&report),
            crate::error::EXIT_VERIFY_INCONCLUSIVE
        );
    }

    fn a_proving_mismatch() -> crate::store::Mismatch {
        crate::store::Mismatch {
            position: 4,
            kind: crate::store::MismatchKind::ContentHashMismatch,
            expected: "aa".into(),
            actual: "bb".into(),
        }
    }

    /// Issue #356: 2 is the quarantine, and only the quarantine — the one
    /// verify outcome whose remedy is another cartridge.
    #[test]
    fn verify_exit_code_a_quarantine_is_medium_bad() {
        let report = verify::VerifyReport {
            checked: 10,
            passed: 9,
            failed: 1,
            mismatches: vec![a_proving_mismatch()],
            quarantine: Some(crate::volume::quarantine::QuarantineEffect {
                previous_condition: "ok".into(),
                proof: vec![a_proving_mismatch()],
            }),
            ..Default::default()
        };
        assert_eq!(
            verify_exit_code(&report),
            crate::error::EXIT_VERIFY_MEDIUM_BAD
        );
        assert_eq!(crate::error::EXIT_VERIFY_MEDIUM_BAD, 2, "the ruled value");
    }

    /// Re-verifying a volume already quarantined, and finding the medium
    /// still bad, is the same finding: 2, although the condition did not
    /// change this time.
    #[test]
    fn verify_exit_code_a_reconfirmed_quarantine_is_still_medium_bad() {
        let report = verify::VerifyReport {
            checked: 10,
            passed: 9,
            failed: 1,
            mismatches: vec![a_proving_mismatch()],
            quarantine: Some(crate::volume::quarantine::QuarantineEffect {
                previous_condition: "quarantined".into(),
                proof: vec![a_proving_mismatch()],
            }),
            ..Default::default()
        };
        assert_eq!(
            verify_exit_code(&report),
            crate::error::EXIT_VERIFY_MEDIUM_BAD
        );
    }

    #[test]
    fn verify_exit_code_empty_report_is_success() {
        // A volume with zero checkable slices (degenerate but not a
        // failure) must not be reported as a violation.
        let report = verify::VerifyReport::default();
        assert_eq!(verify_exit_code(&report), crate::error::EXIT_SUCCESS);
    }

    /// Issue #356: every ERROR a `volume verify` invocation stops on — an
    /// unknown label, the wrong tape, an empty drive, a front index that
    /// will not read — reached no verdict about the medium and changed
    /// nothing, so it exits 3. Only a quarantine exits 2. Every other volume
    /// subcommand keeps the ordinary error code.
    #[test]
    fn a_verify_that_errors_exits_inconclusive_and_nothing_else_changes() {
        let verify = VolumeCommands::Verify {
            label: Some("L".into()),
            device: None,
            full: false,
            quick: false,
        };
        assert_eq!(error_contract(&verify), crate::error::ErrorContract::Verify);
        for other in [
            VolumeCommands::Identify { device: None },
            VolumeCommands::Retire { label: "L".into() },
            VolumeCommands::CompactRead {
                label: "L".into(),
                device: None,
            },
        ] {
            assert_eq!(
                error_contract(&other),
                crate::error::ErrorContract::Ordinary,
                "{other:?}"
            );
        }
    }

    /// ADR-0012, 2026-10-07 item 20 (issue #408): the four volume
    /// subcommands that write share the write family's exit table.
    #[test]
    fn the_volume_writes_take_the_write_family_contract() {
        for write in [
            VolumeCommands::Write {
                label: Some("L".into()),
                loaded: false,
                device: None,
                force: false,
                init: false,
                barcode: None,
                move_to: None,
                allow_missing_escrow: false,
                prewrite_hash: false,
                fill_ceiling: None,
                full_confirm: false,
                keep_staging: false,
                for_location: None,
                keep_staging_for_locations: false,
            },
            VolumeCommands::Resume {
                label: Some("L".into()),
                loaded: false,
                device: None,
                prewrite_hash: false,
                full_confirm: false,
                keep_staging: false,
                move_to: None,
            },
            VolumeCommands::CompactWrite {
                destination: "L".into(),
                device: None,
                allow_missing_escrow: false,
                prewrite_hash: false,
                fill_ceiling: None,
                full_confirm: false,
            },
            VolumeCommands::Compact {
                label: "S".into(),
                to: None,
                device: None,
                allow_missing_escrow: false,
                prewrite_hash: false,
                fill_ceiling: None,
                full_confirm: false,
                force: false,
            },
        ] {
            assert_eq!(
                error_contract(&write),
                crate::error::ErrorContract::Write,
                "{write:?}"
            );
        }
    }

    /// `volume list` / `volume info` (issue #195).
    mod list_and_info {
        use super::*;
        use rusqlite::params;

        /// Fixture matching the ratified `volume list` design's own example
        /// table: five volumes across five statuses (initialized, sealed
        /// x2, retired, erased). `docs` is bin-packed onto BOTH the retired
        /// `L6-0000` and the sealed `L6-0002`, so `L6-0000`'s row proves
        /// `copies` is the unit's INCLUSIVE current coverage, not "other
        /// copies excluding this volume" — a lone eligible volume elsewhere
        /// must read as the real total, not zero.
        fn seed() -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO locations (name, kind) VALUES ('home-rack','shelf'), ('bank','shelf');

                 INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status) VALUES
                    ('E01001L8_17757944','LTO-6',2500000000000,'E01001L8_17757944','available'),
                    ('HUJ808A5L4','LTO-6',2500000000000,'HUJ808A5L4','in_use'),
                    ('E01001L8_17757943','LTO-6',2500000000000,'E01001L8_17757943','in_use'),
                    ('E01001L8_17757941','LTO-6',2500000000000,'E01001L8_17757941','retired_permanent');

                 INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                       bytes_written, status, location_id, created_at, first_write) VALUES
                    ('L6-0003','lto','lto0','LTO-6',2500000000000,0,'initialized',
                        (SELECT id FROM locations WHERE name='home-rack'),'2026-09-10 00:00:00',NULL),
                    ('L6-0002','lto','lto0','LTO-6',2500000000000,100000000000,'sealed',
                        (SELECT id FROM locations WHERE name='bank'),'2026-09-05 00:00:00','2026-09-06 00:00:00'),
                    ('L6-0001','lto','lto0','LTO-6',2500000000000,200000000000,'sealed',
                        (SELECT id FROM locations WHERE name='home-rack'),'2026-09-01 00:00:00','2026-09-01 12:00:00'),
                    ('L6-0000','lto','lto0','LTO-6',2500000000000,150000000000,'retired',
                        NULL,'2026-08-01 00:00:00','2026-08-01 12:00:00'),
                    ('L6-0004','lto','lto0','LTO-6',2500000000000,0,'erased',
                        NULL,'2026-07-01 00:00:00',NULL);

                 INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES
                    ((SELECT id FROM cartridges WHERE barcode='E01001L8_17757944'),
                     (SELECT id FROM volumes WHERE label='L6-0003')),
                    ((SELECT id FROM cartridges WHERE barcode='HUJ808A5L4'),
                     (SELECT id FROM volumes WHERE label='L6-0002')),
                    ((SELECT id FROM cartridges WHERE barcode='E01001L8_17757943'),
                     (SELECT id FROM volumes WHERE label='L6-0001')),
                    ((SELECT id FROM cartridges WHERE barcode='E01001L8_17757941'),
                     (SELECT id FROM volumes WHERE label='L6-0000'));

                 INSERT INTO tenants (name, is_operator, status) VALUES ('t1', 0, 'active');

                 INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status) VALUES
                    ('u-photos','photos',(SELECT id FROM tenants WHERE name='t1'),'mtime_size',1,'active'),
                    ('u-docs','docs',(SELECT id FROM tenants WHERE name='t1'),'mtime_size',1,'active');

                 INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path) VALUES
                    ((SELECT id FROM units WHERE name='photos'), 1, 'full', 'current', '/data/photos'),
                    ((SELECT id FROM units WHERE name='docs'), 1, 'full', 'current', '/data/docs');

                 INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices, total_encrypted_size) VALUES
                    ((SELECT id FROM snapshots WHERE unit_id=(SELECT id FROM units WHERE name='photos')),
                     'staged', 104857600, 2, 209715200),
                    ((SELECT id FROM snapshots WHERE unit_id=(SELECT id FROM units WHERE name='docs')),
                     'staged', 104857600, 1, 52428800),
                    ((SELECT id FROM snapshots WHERE unit_id=(SELECT id FROM units WHERE name='docs')),
                     'staged', 104857600, 1, 52428800);",
            )
            .unwrap();

            let photos_ss: i64 = conn
                .query_row(
                    "SELECT ss.id FROM stage_sets ss
                     JOIN snapshots s ON s.id = ss.snapshot_id
                     JOIN units u ON u.id = s.unit_id
                     WHERE u.name = 'photos'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let docs_ss: Vec<i64> = {
                let mut docs_ss_stmt = conn
                    .prepare(
                        "SELECT ss.id FROM stage_sets ss
                         JOIN snapshots s ON s.id = ss.snapshot_id
                         JOIN units u ON u.id = s.unit_id
                         WHERE u.name = 'docs' ORDER BY ss.id",
                    )
                    .unwrap();
                docs_ss_stmt
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .unwrap()
            };
            let photos_snap: i64 = conn
                .query_row(
                    "SELECT id FROM snapshots WHERE unit_id = (SELECT id FROM units WHERE name='photos')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let docs_snap: i64 = conn
                .query_row(
                    "SELECT id FROM snapshots WHERE unit_id = (SELECT id FROM units WHERE name='docs')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let vol = |label: &str| -> i64 {
                conn.query_row(
                    "SELECT id FROM volumes WHERE label = ?1",
                    params![label],
                    |r| r.get(0),
                )
                .unwrap()
            };
            let (l6_0001, l6_0002, l6_0000) = (vol("L6-0001"), vol("L6-0002"), vol("L6-0000"));

            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
                 VALUES (?1, ?2, ?3, 'completed', '2026-09-01 13:00:00')",
                params![photos_ss, photos_snap, l6_0001],
            )
            .unwrap();
            // `docs`'s first copy: the volume that is later retired.
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
                 VALUES (?1, ?2, ?3, 'completed', '2026-08-01 13:00:00')",
                params![docs_ss[0], docs_snap, l6_0000],
            )
            .unwrap();
            // `docs`'s second copy: sealed and eligible, so the unit's
            // current coverage is 1 even though the volume it was FIRST
            // written to is now retired.
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
                 VALUES (?1, ?2, ?3, 'completed', '2026-09-05 13:00:00')",
                params![docs_ss[1], docs_snap, l6_0002],
            )
            .unwrap();

            let now = chrono::Utc::now().naive_utc();
            let d14 = (now - chrono::Duration::days(14))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            let d92 = (now - chrono::Duration::days(92))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            conn.execute(
                "INSERT INTO verification_sessions
                    (volume_id, started_at, completed_at, verify_type, outcome,
                     slices_checked, slices_passed, slices_failed)
                 VALUES (?1, ?2, ?2, 'full', 'passed', 2, 2, 0)",
                params![l6_0001, d14],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO verification_sessions
                    (volume_id, started_at, completed_at, verify_type, outcome,
                     slices_checked, slices_passed, slices_failed)
                 VALUES (?1, ?2, ?2, 'full', 'passed', 1, 1, 0)",
                params![l6_0000, d92],
            )
            .unwrap();

            conn
        }

        /// Acceptance: a retired, an erased and an unplaced volume all
        /// appear in the same `volume list` — nothing hidden by default
        /// (rule #2), and ordering is most-recently-written first.
        #[test]
        fn list_shows_every_status_most_recently_written_first() {
            let conn = seed();
            let rows = volume_rows(&conn, None).unwrap();
            let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
            assert_eq!(
                labels,
                vec!["L6-0003", "L6-0002", "L6-0001", "L6-0000", "L6-0004"],
                "COALESCE(first_write, created_at) DESC, id DESC"
            );

            let retired = rows.iter().find(|r| r.label == "L6-0000").unwrap();
            assert_eq!(retired.status, "retired");
            assert_eq!(
                retired.location, None,
                "an unplaced volume must still appear, not vanish behind an inner join"
            );

            let erased = rows.iter().find(|r| r.label == "L6-0004").unwrap();
            assert_eq!(erased.status, "erased");
            assert_eq!(
                erased.cartridge, None,
                "an unbound volume must still appear"
            );
        }

        /// A DISPLACED volume keeps its cartridge column.
        ///
        /// ADR-0010's re-initialisation path closes the displaced volume's
        /// mount (`cartridge_volumes.unmounted_at`) and marks it `erased`,
        /// leaving the row in place. The cartridge join is deliberately NOT
        /// filtered on `unmounted_at IS NULL`, so the volume still reports
        /// which physical tape it lived on — the question an operator asks
        /// of an erased volume is exactly "which cartridge got reused".
        ///
        /// `cartridge_volumes` is `UNIQUE(volume_id)` (001_initial.sql:222),
        /// so an unfiltered join can never duplicate a row here. Pinned
        /// because the filter looks like an omission: adding
        /// `unmounted_at IS NULL` would silently blank this column for every
        /// displaced volume, and the status column already says `erased`, so
        /// nothing here implies the bytes are still there.
        #[test]
        fn a_displaced_volume_still_names_the_cartridge_it_lived_on() {
            let conn = seed();
            let cart_id: i64 = conn
                .query_row(
                    "SELECT id FROM cartridges WHERE barcode = 'E01001L8_17757943'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let vol_id: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'L6-0004'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            // The shape re-initialisation leaves behind: a CLOSED mount.
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, mounted_at, unmounted_at)
                 VALUES (?1, ?2, datetime('now','-30 days'), datetime('now','-1 day'))",
                rusqlite::params![cart_id, vol_id],
            )
            .unwrap();

            let rows = volume_rows(&conn, None).unwrap();
            assert_eq!(
                rows.len(),
                5,
                "UNIQUE(volume_id) means a closed mount cannot duplicate the row"
            );
            let displaced = rows.iter().find(|r| r.label == "L6-0004").unwrap();
            assert_eq!(displaced.status, "erased");
            assert_eq!(
                displaced.cartridge.as_deref(),
                Some("E01001L8_17757943"),
                "a displaced volume must still name the cartridge it lived on"
            );
        }

        /// ADR-0012 2026-10-06 items 1 and 24: VERIFIED is the newest FULL
        /// readback. A quick verify or quick confirm newer than it (L6-0001)
        /// does not move it, and a volume with only quick ones (L6-0002) was
        /// never verified — none of its bytes were read.
        #[test]
        fn a_quick_readback_does_not_count_as_verified() {
            let conn = seed();
            let id = |label: &str| -> i64 {
                conn.query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| {
                    r.get(0)
                })
                .unwrap()
            };
            let before = volume_rows(&conn, None).unwrap();
            let full_l6_0001 = before
                .iter()
                .find(|r| r.label == "L6-0001")
                .unwrap()
                .verified
                .clone();
            assert!(
                full_l6_0001.is_some(),
                "positive control: seeded full verify"
            );
            for label in ["L6-0001", "L6-0002"] {
                conn.execute(
                    "INSERT INTO verification_sessions (volume_id, verify_type, outcome, completed_at)
                     VALUES (?1, 'quick', 'passed', datetime('now'))",
                    [id(label)],
                )
                .unwrap();
            }
            let rows = volume_rows(&conn, None).unwrap();
            let row = |label: &str| rows.iter().find(|r| r.label == label).unwrap();
            assert_eq!(row("L6-0001").verified, full_l6_0001);
            assert_eq!(row("L6-0002").verified, None);
        }

        /// ADR-0012 2026-10-07 item 30: VERIFIED dates a full readback by
        /// its START. A continued full verify of L6-0002 that completed
        /// today started, by its oldest checkpoint, 100 days ago, and the
        /// column says so: some of its files were last read then.
        #[test]
        fn a_continued_full_readback_shows_its_oldest_checkpoint() {
            let conn = seed();
            conn.execute(
                "INSERT INTO verification_sessions
                     (volume_id, verify_type, outcome, started_at, completed_at)
                 SELECT id, 'full', 'passed', datetime('now', '-100 days'), datetime('now')
                 FROM volumes WHERE label = 'L6-0002'",
                [],
            )
            .unwrap();
            let rows = volume_rows(&conn, None).unwrap();
            let row = rows.iter().find(|r| r.label == "L6-0002").unwrap();
            assert_eq!(
                crate::policy::evidence::compact_age(
                    row.verified.as_deref(),
                    chrono::Utc::now().naive_utc()
                ),
                "100d ago",
                "{:?}",
                row.verified
            );
        }

        /// Rule: `--status` narrows but is never the default filter, and it
        /// is bound rather than interpolated (issue #110's precedent).
        #[test]
        fn status_filter_narrows_and_is_bound_not_interpolated() {
            let conn = seed();
            let rows = volume_rows(&conn, Some("sealed")).unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|r| r.status == "sealed"));

            let rows = volume_rows(&conn, Some("sealed' OR '1'='1")).unwrap();
            assert!(
                rows.is_empty(),
                "a quoted payload must match no rows, not inject"
            );
        }

        /// Issue #171 / ADR-0012: `volume list --status` must be a usage
        /// error naming the accepted set for anything outside
        /// `volumes.status`'s CHECK constraint -- `volume_rows` itself (the
        /// function above) still just filters to nothing for a raw string;
        /// the usage-error guard lives in `run()`, one layer up.
        #[test]
        fn validate_volume_status_rejects_a_typo_naming_accepted_values() {
            let err = validate_volume_status("seald").unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("seald"), "{msg}");
            assert!(msg.contains("sealed"), "{msg}");
            // Issue #242: 'quarantined' left the accepted-status set
            // entirely -- an ordinary typo's error must not name it.
            assert!(!msg.contains("quarantined"), "{msg}");
        }

        /// Issue #242: 'quarantined' is not an ordinary unknown value -- it
        /// used to be a real `--status`, and an operator typing it deserves
        /// to be told where the fact went, not just "unknown value".
        #[test]
        fn validate_volume_status_names_where_quarantined_went() {
            let err = validate_volume_status("quarantined").unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("ADR-0012"), "{msg}");
            assert!(msg.contains("observed_condition"), "{msg}");
        }

        /// Issue #362: the `--status` closed set is the live CHECK, not a
        /// copy of a migration that a later one superseded (`blank` and
        /// `missing` sat here long after anything could have set them).
        #[test]
        fn volume_statuses_equal_the_live_check() {
            let mut ours: Vec<String> = VOLUME_STATUSES.iter().map(|s| s.to_string()).collect();
            ours.sort();
            assert_eq!(ours, crate::db::live_status_check("volumes"));
        }

        #[test]
        fn validate_volume_status_accepts_every_real_status() {
            for s in VOLUME_STATUSES {
                assert!(validate_volume_status(s).is_ok(), "{s} should be accepted");
            }
        }

        /// Rule #7 (C2b): every table column is a JSON key, and the JSON
        /// value is the RAW fact, not the table's rendered "—"/"(unbound)"
        /// text.
        #[test]
        fn json_shape_has_every_table_column_as_a_raw_valued_key() {
            let conn = seed();
            let rows = volume_rows(&conn, None).unwrap();
            let value = volume_rows_to_json(&rows);
            let full = serde_json::to_string(&value).unwrap();
            let reparsed: serde_json::Value =
                serde_json::from_str(&full).expect("the whole of stdout must parse as JSON");
            let arr = reparsed.as_array().unwrap();
            assert_eq!(arr.len(), rows.len());

            for row in arr {
                let obj = row.as_object().unwrap();
                for key in [
                    "label",
                    "status",
                    "media_type",
                    "capacity_bytes",
                    "cartridge",
                    "location",
                    "copies",
                    "verified",
                ] {
                    assert!(obj.contains_key(key), "missing key {key}: {row}");
                }
            }

            let initialized = arr.iter().find(|r| r["label"] == "L6-0003").unwrap();
            assert_eq!(
                initialized["copies"],
                serde_json::Value::Null,
                "raw value, not the table's \"—\""
            );
            assert_eq!(initialized["cartridge"], "E01001L8_17757944");
            assert_eq!(initialized["location"], "home-rack");
            // Issue #482: the stored columns, raw -- the keys `volume info
            // --json` already uses, a number and not "2.50 TB".
            assert_eq!(initialized["media_type"], "LTO-6");
            assert_eq!(initialized["capacity_bytes"], 2_500_000_000_000u64);
        }

        /// Issue #482: `volume list` shows the generation `volume init`
        /// decided and the capacity it stored, so an LTO-5 cartridge written
        /// in an LTO-6 drive is told apart from an LTO-6 without opening
        /// `volume info`. The capacity is DECIMAL (ADR-0012), and a row with
        /// no recorded generation renders the dash, not an empty cell.
        #[test]
        fn list_shows_the_generation_and_the_decimal_capacity_of_each_volume() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                      status, created_at) VALUES
                    ('L5-0001','lto','lto6','LTO-5',1500000000000,'sealed','2026-09-03 00:00:00'),
                    ('L6-0001','lto','lto6','LTO-6',2500000000000,'sealed','2026-09-02 00:00:00'),
                    ('OLD-0001','lto','lto6',NULL,0,'erased','2026-09-01 00:00:00');",
            )
            .unwrap();
            let rows = volume_rows(&conn, None).unwrap();

            // ADR-0012 item 212: borderless, Title Case headers.
            let table = crate::render::tabled_table(&rows, None);
            let header = table.lines().next().expect(&table);
            assert!(header.starts_with("Label"), "{table}");
            assert!(!table.contains('|'), "{table}");
            // The cell under `name` on `label`'s line, by column offset.
            let cell = |label: &str, name: &str| -> String {
                let at = header
                    .find(name)
                    .unwrap_or_else(|| panic!("no column {name}:\n{table}"));
                let line = table
                    .lines()
                    .find(|l| l.starts_with(label))
                    .unwrap_or_else(|| panic!("no row for {label}:\n{table}"));
                let rest: String = line.chars().skip(at).collect();
                rest.split("  ").next().unwrap().trim().to_string()
            };
            assert_eq!(cell("L5-0001", "Generation"), "LTO-5", "{table}");
            assert_eq!(cell("L5-0001", "Capacity"), "1.50 TB", "{table}");
            assert_eq!(cell("L6-0001", "Generation"), "LTO-6", "{table}");
            assert_eq!(cell("L6-0001", "Capacity"), "2.50 TB", "{table}");
            assert_eq!(cell("OLD-0001", "Generation"), "—", "{table}");
            assert_eq!(cell("OLD-0001", "Capacity"), "0 B", "{table}");

            let json = volume_rows_to_json(&rows);
            let l5 = json
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["label"] == "L5-0001")
                .unwrap();
            assert_eq!(l5["media_type"], "LTO-5");
            assert_eq!(l5["capacity_bytes"], 1_500_000_000_000u64);
            let old = json
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["label"] == "OLD-0001")
                .unwrap();
            assert!(
                old["media_type"].is_null(),
                "raw null, not the table's dash: {old}"
            );
        }

        /// Acceptance: copies must agree with `report copies` on the same
        /// fixture, since both route through `policy::coverage` — a
        /// divergence is a bug. `L6-0000` (retired) is the interesting
        /// case: its own write no longer counts, so its row's `copies`
        /// must equal `docs`'s coverage from the OTHER sealed volume,
        /// proving the column is inclusive rather than "other copies".
        #[test]
        fn copies_agree_with_report_copies_on_the_same_fixture() {
            let conn = seed();
            let vol_rows = volume_rows(&conn, None).unwrap();
            let unit_rows = crate::cli::report::copies_rows(&conn, None).unwrap();
            let docs_copies = unit_rows
                .iter()
                .find(|(name, ..)| name.as_str() == "docs")
                .unwrap()
                .1;
            let photos_copies = unit_rows
                .iter()
                .find(|(name, ..)| name.as_str() == "photos")
                .unwrap()
                .1;
            assert_eq!(docs_copies, 1);
            assert_eq!(photos_copies, 1);

            let by_label =
                |label: &str| -> &VolumeRow { vol_rows.iter().find(|r| r.label == label).unwrap() };
            assert_eq!(by_label("L6-0002").copies, Some(docs_copies));
            assert_eq!(by_label("L6-0001").copies, Some(photos_copies));
            assert_eq!(
                by_label("L6-0000").copies,
                Some(docs_copies),
                "a retired volume's row must show the unit's real current \
                 coverage (from elsewhere), not 0 and not \"other copies\""
            );
            assert_eq!(
                by_label("L6-0003").copies,
                None,
                "an initialized volume with no writes carries no unit at all"
            );
        }

        /// Rule #6: never-verified must render distinctly from a
        /// long-ago verification, and distinctly again from a volume that
        /// has never carried any data at all (the pure half, matching
        /// `policy::evidence::describe`'s deterministic-`now` split).
        #[test]
        fn never_verified_renders_distinctly_from_an_aged_verification() {
            let now =
                chrono::NaiveDateTime::parse_from_str("2026-09-15 00:00:00", "%Y-%m-%d %H:%M:%S")
                    .unwrap();
            use crate::policy::evidence::compact_age;
            assert_eq!(compact_age(None, now), "never");
            assert_eq!(compact_age(Some("2026-09-01 00:00:00"), now), "14d ago");
            assert_ne!(
                compact_age(None, now),
                compact_age(Some("2026-09-01 00:00:00"), now)
            );
            // An unparseable stamp says so (issue #217). This used to assert
            // the RAW string, with a comment claiming that "matches
            // `policy::evidence`'s honesty rule" -- it did the opposite:
            // `compact_age` has always returned "unparseable", so `volume
            // list` would print a garbage timestamp verbatim in a column
            // where `catalog locate` printed "unparseable" for the same row.
            // The test pinned the divergence AND mis-cited the module it
            // diverged from.
            assert_eq!(compact_age(Some("not-a-timestamp"), now), "unparseable");
        }

        /// The table cell goes a step further than the pure formatter: a
        /// volume that has never carried any data (`copies: None`) must
        /// render "—", visibly different again from "never" — a volume
        /// WITH data nobody has checked.
        #[test]
        fn no_data_volume_renders_dash_never_verified_volume_renders_never() {
            let no_data = VolumeRow {
                label: "L6-BLANK".into(),
                status: "initialized".into(),
                condition: "ok".into(),
                cartridge: None,
                location: None,
                copies: None,
                verified: None,
                media_type: None,
                capacity_bytes: 0,
            };
            let has_data_never_verified = VolumeRow {
                label: "L6-DATA".into(),
                status: "sealed".into(),
                condition: "ok".into(),
                cartridge: None,
                location: None,
                copies: Some(1),
                verified: None,
                media_type: Some("LTO-6".into()),
                capacity_bytes: 2_500_000_000_000,
            };
            assert_eq!(no_data.display_verified(), "—");
            assert_eq!(has_data_never_verified.display_verified(), "never");
            assert_ne!(
                no_data.display_verified(),
                has_data_never_verified.display_verified()
            );
        }

        /// Rule #5 / ADR-0006: a warehouse deposit is its own evidence
        /// class in `volume info`'s dossier, never folded into a copy
        /// count.
        #[test]
        fn info_shows_deposits_as_their_own_field() {
            let (conn, _unit_id, _vol_id) =
                crate::policy::coverage::tests::setup_unit_with_deposit("active");
            let info = volume_info(&conn, "L6-0003", false).unwrap();
            assert_eq!(info.deposits.len(), 1);
            assert_eq!(info.deposits[0].location, "glacier");
        }

        /// Issue #439: the dossier carries this volume's recorded feed
        /// ratios (and only its own), in `--json` too; a volume with none
        /// carries an empty list.
        #[test]
        fn info_carries_the_volumes_feed_ratios() {
            use crate::tape::feed_ratio::{Assessment, FeedRatio, EVENT_ACTION, EVENT_FIELD};
            let conn = crate::db::open_memory().unwrap();
            for l in ["L6-FR", "L6-OTHER"] {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [l],
                )
                .unwrap();
                let id = conn.last_insert_rowid();
                let a = Assessment {
                    ratio: FeedRatio::new(1_505, 1_000_000_000).unwrap(),
                    suppressed: None,
                };
                crate::db::events::log_event(
                    &conn,
                    "volume",
                    id,
                    Some(l),
                    EVENT_ACTION,
                    Some(EVENT_FIELD),
                    None,
                    Some("1.5050"),
                    Some(&a.details_json(1)),
                    None,
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES ('L6-NONE', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();

            let info = volume_info(&conn, "L6-FR", false).unwrap();
            assert_eq!(info.feed_ratios.len(), 1, "{:?}", info.feed_ratios);
            assert_eq!(info.feed_ratios[0].volume, "L6-FR");
            let v = serde_json::to_value(&info).unwrap();
            assert_eq!(v["feed_ratios"][0]["verdict"], "above_threshold");
            assert_eq!(v["feed_ratios"][0]["ratio"], 1.505);
            let none = volume_info(&conn, "L6-NONE", false).unwrap();
            assert_eq!(
                serde_json::to_value(&none).unwrap()["feed_ratios"],
                serde_json::json!([])
            );
        }

        /// Issue #305: the seal time is printed, and its absence named.
        #[test]
        fn info_prints_the_seal_time_or_says_none_was_recorded() {
            assert_eq!(
                render_sealed_line(Some("2026-09-12 03:04:05")),
                "  Sealed:      2026-09-12 03:04 UTC"
            );
            assert_eq!(
                render_sealed_line(None),
                "  Sealed:      (no seal recorded)"
            );
        }

        /// #388 (ADR-0012 items 161, 165): the write check, in text and
        /// `--json`, for a volume written with LBP, without it (with the
        /// reason), with it on part of the session, and one with no record
        /// — which reads as written before tapectl 1.7.2 (or rebuilt), never
        /// as "off".
        #[test]
        fn info_says_whether_the_drive_checked_the_write() {
            let conn = crate::db::open_memory().unwrap();
            let off_note = "st cannot carry a 524292-byte block on this host's SCSI path \
                            (Device or resource busy (os error 16))";
            let mixed_note = "a run of this session wrote without it: no SCSI generic node";
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, sealed_at, write_lbp,
                                      write_lbp_note)
                 VALUES ('L6-ON', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                         '2026-10-26 07:00:00', 'on', NULL),
                        ('L6-OFF', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                         '2026-10-26 07:00:00', 'off', ?1),
                        ('L6-MIX', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                         '2026-10-26 07:00:00', 'mixed', ?2),
                        ('L6-OLD', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                         '2026-10-01 07:00:00', NULL, NULL),
                        ('L6-NEW', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized',
                         NULL, NULL, NULL)",
                params![off_note, mixed_note],
            )
            .unwrap();
            let line = |label: &str| {
                let info = volume_info(&conn, label, false).unwrap();
                let json = serde_json::to_value(&info).unwrap();
                (info.write_check_line(), json)
            };

            let (on, json) = line("L6-ON");
            assert_eq!(
                on,
                "  Write check: Logical Block Protection on every block (the drive checked \
                 tapectl's CRC)"
            );
            assert_eq!(json["write_lbp"], "on");
            assert!(json["write_lbp_note"].is_null(), "{json}");

            let (off, json) = line("L6-OFF");
            assert_eq!(
                off,
                format!(
                    "  Write check: none (Logical Block Protection did not run: {off_note}); \
                     as strong as a write by tapectl 1.7.1"
                )
            );
            assert_eq!(json["write_lbp"], "off");
            assert_eq!(json["write_lbp_note"], off_note);

            let (mixed, json) = line("L6-MIX");
            assert_eq!(
                mixed,
                format!(
                    "  Write check: Logical Block Protection on part of the write \
                     ({mixed_note})"
                )
            );
            assert_eq!(json["write_lbp"], "mixed");
            assert_eq!(json["write_lbp_note"], mixed_note);

            // Not recorded: never "off", and never "none" as if LBP had
            // been tried and failed.
            let (old, json) = line("L6-OLD");
            assert_eq!(
                old,
                "  Write check: not recorded (written before tapectl 1.7.2, or rebuilt from \
                 tape, which does not say)"
            );
            assert!(
                !old.contains("none") && !old.contains("did not run"),
                "{old}"
            );
            assert!(json["write_lbp"].is_null(), "{json}");
            assert!(json["write_lbp_note"].is_null(), "{json}");

            let (new, json) = line("L6-NEW");
            assert_eq!(new, "  Write check: none yet (no write recorded)");
            assert!(json["write_lbp"].is_null(), "{json}");
        }

        /// Issue #392: "First write" and "Last write" both showed when the
        /// write session FINISHED (the bookkeeping stamps both at the end),
        /// so a write that ran from 02:53 to 18:06 showed 18:06 twice. First
        /// write is when the first write began — from `writes.started_at`,
        /// which also corrects a row stamped before this was fixed — and
        /// each line says which end it is.
        #[test]
        fn info_first_write_is_when_the_first_write_began() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
                 INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     VALUES ('u', 'unit', 1, 'mtime_size', 1, 'active');
                 INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (1, 1, 'full', 'current', '/x');
                 INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (1, 'staged', 1);
                 INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, first_write, last_write)
                     VALUES ('L6-T', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                             '2026-10-01 18:06:17', '2026-10-01 18:06:17');
                 INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status,
                                     started_at, completed_at)
                     VALUES (1, 1, 1, 'completed', '2026-10-01 02:53:12',
                             '2026-10-01 18:06:17');",
            )
            .unwrap();
            let info = volume_info(&conn, "L6-T", false).unwrap();
            assert_eq!(info.first_write.as_deref(), Some("2026-10-01 02:53:12"));
            assert_eq!(info.last_write.as_deref(), Some("2026-10-01 18:06:17"));
            let text = render_write_span(info.first_write.as_deref(), info.last_write.as_deref());
            assert!(
                text.contains("First write: 2026-10-01 02:53 UTC (started)")
                    && text.contains("Last write:  2026-10-01 18:06 UTC (completed)"),
                "{text}"
            );
            assert!(render_write_span(None, None).contains("First write: (never written)"));
        }

        /// Issue #392: the verification history printed a verify's START,
        /// unlabelled, while `report verify-status` printed its completion.
        #[test]
        fn verification_history_names_the_start_and_the_completion() {
            let rows = [VerificationRow {
                started_at: "2026-10-01 08:14:57".into(),
                completed_at: Some("2026-10-01 18:06:17".into()),
                verify_type: "full".into(),
                outcome: "passed".into(),
                slices_checked: 27,
                slices_passed: 27,
                slices_failed: 0,
            }];
            let text = render_verification_history(&rows);
            assert!(
                text.contains("started 2026-10-01 08:14 UTC")
                    && text.contains("completed 2026-10-01 18:06 UTC"),
                "{text}"
            );
            assert_eq!(
                render_verification_history(&[]),
                "Verification history: never verified\n"
            );
        }

        /// Rule #8: `volume info` summarises by default (the design probes
        /// ~280 units per cartridge) and `--units` expands to the full
        /// list.
        #[test]
        fn info_summarises_by_default_and_units_flag_expands() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
                 INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                       capacity_bytes, status)
                     VALUES ('L6-BIG', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');",
            )
            .unwrap();
            let vol_id: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'L6-BIG'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let tenant_id: i64 = conn
                .query_row("SELECT id FROM tenants WHERE name = 't'", [], |r| r.get(0))
                .unwrap();
            for i in 0..7 {
                conn.execute(
                    "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
                    params![format!("uuid-{i}"), format!("unit{i}"), tenant_id],
                )
                .unwrap();
                let unit_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, 1, 'full', 'current', '/x')",
                    params![unit_id],
                )
                .unwrap();
                let snap_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, total_encrypted_size)
                     VALUES (?1, 'staged', 524288, ?2)",
                    params![snap_id, (i + 1) * 1000],
                )
                .unwrap();
                let ss_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
                     VALUES (?1, ?2, ?3, 'completed', '2026-01-01 00:00:00')",
                    params![ss_id, snap_id, vol_id],
                )
                .unwrap();
            }

            let summary = volume_info(&conn, "L6-BIG", false).unwrap();
            assert_eq!(summary.unit_count, 7);
            assert_eq!(
                summary.largest_units.len(),
                VOLUME_INFO_SUMMARY_UNITS,
                "summarised to the top few, not all 7"
            );
            assert!(summary.units.is_none());

            let full = volume_info(&conn, "L6-BIG", true).unwrap();
            assert_eq!(
                full.units.as_ref().unwrap().len(),
                7,
                "--units lists every unit carried"
            );
        }

        /// ADR-0012 item 220: the Status line shows where an `initialized`
        /// volume's write session stands, from what `volume info` already
        /// reads — a sealed tape whose confirm is owed reads `initialized —
        /// sealed, confirm pending`, never `initialized` beside a `Sealed:`
        /// time — while `--json`'s `status` stays the stored value.
        #[test]
        fn info_status_line_says_where_the_write_session_stands() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
                 INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                       capacity_bytes, status, sealed_at)
                     VALUES ('L6-NEW', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized',
                             NULL),
                            ('L6-OWED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized',
                             '2026-11-04 05:12:15'),
                            ('L6-DONE', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed',
                             '2026-11-04 05:12:15');",
            )
            .unwrap();
            let tenant_id: i64 = conn
                .query_row("SELECT id FROM tenants WHERE name = 't'", [], |r| r.get(0))
                .unwrap();
            let add = |unit: &str, label: &str, status: &str| {
                conn.execute(
                    "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
                    params![unit, tenant_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, 1, 'full', 'current', '/x')",
                    params![conn.last_insert_rowid()],
                )
                .unwrap();
                let snap_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, total_encrypted_size)
                     VALUES (?1, 'staged', 524288, 1000)",
                    params![snap_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT ?1, ?2, id, ?3 FROM volumes WHERE label = ?4",
                    params![conn.last_insert_rowid(), snap_id, status, label],
                )
                .unwrap();
            };
            add("owed", "L6-OWED", "interrupted");
            add("done", "L6-DONE", "completed");

            for (label, line) in [
                ("L6-NEW", "  Status:      initialized"),
                (
                    "L6-OWED",
                    "  Status:      initialized — sealed, confirm pending",
                ),
                ("L6-DONE", "  Status:      sealed"),
            ] {
                let info = volume_info(&conn, label, false).unwrap();
                assert_eq!(info.status_line(), line, "{label}");
                // Display only: the stored status is what `--json` says.
                let json = serde_json::to_value(&info).unwrap();
                assert_eq!(json["status"], info.status, "{label}");
            }
            let owed = volume_info(&conn, "L6-OWED", false).unwrap();
            assert_eq!(
                serde_json::to_value(&owed).unwrap()["status"],
                "initialized"
            );

            // The other states an initialized volume's session can be in.
            for (sealed, writes, state) in [
                (
                    false,
                    &["interrupted"][..],
                    Some("write interrupted, not sealed"),
                ),
                (
                    false,
                    &["in_progress"][..],
                    Some("write in progress, not sealed"),
                ),
                (
                    false,
                    &["planned"][..],
                    Some("write planned, nothing on the tape yet"),
                ),
                (false, &["aborted"][..], Some("write aborted, not sealed")),
                (
                    true,
                    &["aborted"][..],
                    Some("sealed, write session aborted"),
                ),
                (true, &["in_progress"][..], Some("sealed, confirm pending")),
                (false, &[][..], None),
            ] {
                assert_eq!(
                    session_state("initialized", sealed, writes.iter().copied()),
                    state,
                    "sealed={sealed} {writes:?}"
                );
            }
            // Any other status is shown as stored.
            assert_eq!(session_state("sealed", true, ["completed"]), None);
            assert_eq!(session_state("retired", true, ["interrupted"]), None);
        }

        /// #490: a short volume names where it ended, one holding no whole
        /// unit says so, and a full or unsealed volume prints no ending line.
        #[test]
        fn info_names_a_short_ending() {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active');
                 INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                       capacity_bytes, status, ended_after)
                     VALUES ('L6-SHORT', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 9),
                            ('L6-CUT', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 6),
                            ('L6-FULL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', NULL);",
            )
            .unwrap();
            let tenant_id: i64 = conn
                .query_row("SELECT id FROM tenants WHERE name = 't'", [], |r| r.get(0))
                .unwrap();
            // One unit per row, each with its own version and stage set.
            let add = |unit: &str, label: &str, status: &str| {
                conn.execute(
                    "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
                    params![unit, tenant_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, 1, 'full', 'current', '/x')",
                    params![conn.last_insert_rowid()],
                )
                .unwrap();
                let snap_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, total_encrypted_size)
                     VALUES (?1, 'staged', 524288, 1000)",
                    params![snap_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT ?1, ?2, id, ?3 FROM volumes WHERE label = ?4",
                    params![conn.last_insert_rowid(), snap_id, status, label],
                )
                .unwrap();
            };
            add("a", "L6-SHORT", "completed");
            add("b", "L6-SHORT", "range");
            add("d", "L6-CUT", "range");
            add("e", "L6-FULL", "completed");

            let short = volume_info(&conn, "L6-SHORT", false).unwrap();
            assert_eq!((short.ended_after, short.unit_count), (Some(9), 1));
            assert_eq!(
                render_ending_line(short.ended_after, short.unit_count).unwrap(),
                "  Ended short: after tape file 9, at the drive's early warning"
            );
            let json = serde_json::to_value(&short).unwrap();
            assert_eq!(json["ended_after"], 9);
            assert!(json.get("cut_units").is_none(), "{json}");

            let none_whole = volume_info(&conn, "L6-CUT", false).unwrap();
            assert_eq!(none_whole.unit_count, 0);
            let line = render_ending_line(none_whole.ended_after, none_whole.unit_count).unwrap();
            assert!(line.contains("no unit is wholly on this tape"), "{line}");

            let full = volume_info(&conn, "L6-FULL", false).unwrap();
            assert_eq!(full.ended_after, None);
            assert_eq!(render_ending_line(None, 1), None);
            assert!(serde_json::to_value(&full).unwrap()["ended_after"].is_null());
        }

        /// Acceptance: `volume info` on a nonexistent label errors by name.
        #[test]
        fn info_on_a_nonexistent_label_errors_by_name() {
            let conn = crate::db::open_memory().unwrap();
            let err = volume_info(&conn, "NOPE", false).unwrap_err();
            assert!(err.to_string().contains("NOPE"), "{err}");
        }
    }

    /// Issue #280: `volume verify`'s clean-clear message ("RETURNED TO
    /// SERVICE") asserted "it counts as a copy again" unconditionally, but
    /// `clear_condition_on_clean_full_verify` only ever touches
    /// `observed_condition` -- the claim is only true while `status =
    /// 'sealed'`. These tests drive `clean_clear_message` and
    /// `returned_to_service_json` directly (the smallest functions that
    /// decide the wording), for the three reachable (status, condition)
    /// shapes named in the issue.
    mod clean_clear_message_tests {
        use super::*;

        /// Test 1, the POSITIVE CONTROL: a `sealed` volume whose condition
        /// this verify just cleared is exactly the case the 2026-09-18
        /// ruling (ADR-0012) was written for, and it must not regress.
        /// Without this passing, the absence assertions in the other two
        /// tests below cannot distinguish "correctly refuses to claim" from
        /// "never claims anything" -- this is the case that proves the
        /// function CAN say RETURNED TO SERVICE at all.
        #[test]
        fn sealed_and_cleared_says_returned_to_service_and_counts_as_a_copy() {
            let msg = clean_clear_message(
                "L6-0001",
                "quarantined",
                "sealed",
                CleanClearFacts {
                    sealed_at_set: true,
                    counts_as_copy: true,
                    resume_would_reconfirm: false,
                },
            );
            assert!(
                msg.contains("RETURNED TO SERVICE"),
                "a sealed volume that now counts as a copy must say so: {msg}"
            );
            assert!(
                msg.contains("counts as a copy again"),
                "the durability claim itself must still be made here: {msg}"
            );
            assert!(
                returned_to_service_json(true, true),
                "the --json twin must agree with the human message"
            );
        }

        /// Test 2: state (A) from issue #280 -- a `retired` volume a clean
        /// verify just cleared the condition on. Must NOT say RETURNED TO
        /// SERVICE, must NOT claim it counts, and must name `status =
        /// "retired"` as the reason -- the operator retired it on purpose
        /// and a medium observation does not undo that.
        #[test]
        fn retired_and_cleared_does_not_claim_returned_to_service() {
            let msg = clean_clear_message(
                "L6-0002",
                "quarantined",
                "retired",
                CleanClearFacts {
                    sealed_at_set: true,
                    counts_as_copy: false,
                    resume_would_reconfirm: false,
                },
            );
            assert!(
                !msg.contains("RETURNED TO SERVICE"),
                "a retired volume must never be told it returned to service: {msg}"
            );
            assert!(
                !msg.contains("counts as a copy again"),
                "a retired volume does not count as a copy, and must not be told it does: {msg}"
            );
            assert!(
                msg.contains("retired") || msg.contains("RETIRED"),
                "the status itself must be named as the reason: {msg}"
            );
            assert!(
                !returned_to_service_json(true, false),
                "the --json twin must not carry a true returned_to_service for a retired \
                 volume"
            );
        }

        /// Test 3: state (B) from issue #280 -- a volume left `initialized`
        /// because `SealedPending::confirm`'s `proves_medium_bad` arm never
        /// reached the sealing UPDATE, with `sealed_at` set (the tape IS
        /// physically sealed) and every `writes` row `aborted`, now cleared
        /// by this verify. ADR-0012's 2026-09-23 amendment makes `volume
        /// resume` adopt exactly this state, so the message must NAME it --
        /// replacing the pre-ruling test
        /// `initialized_sealed_but_unconfirmed_does_not_claim_service_or_name_resume`,
        /// which pinned its absence. Paired with
        /// `volume::session::tests::resume_adopts_an_aborted_sealed_session_after_a_clean_full_verify_and_seals_it`,
        /// which builds this state for real, computes this message's
        /// `resume_would_reconfirm` input from it, and proves the named
        /// resume succeeds.
        #[test]
        fn initialized_sealed_and_resumable_names_volume_resume_without_claiming_service() {
            let msg = clean_clear_message(
                "L6-0003",
                "quarantined",
                "initialized",
                CleanClearFacts {
                    sealed_at_set: true,
                    counts_as_copy: false,
                    resume_would_reconfirm: true,
                },
            );
            assert!(
                !msg.contains("RETURNED TO SERVICE"),
                "an initialized, unconfirmed volume must never be told it returned to \
                 service: {msg}"
            );
            assert!(
                !msg.contains("counts as a copy again"),
                "it does not count as a copy, and must not be told it does: {msg}"
            );
            assert!(
                msg.contains("initialized"),
                "the actual status must be named: {msg}"
            );
            assert!(
                msg.contains("tapectl volume resume L6-0003"),
                "resume would adopt this volume, so the message must name it: {msg}"
            );
            assert!(
                !returned_to_service_json(true, false),
                "the --json twin must not carry a true returned_to_service for an \
                 initialized, unconfirmed volume"
            );
        }

        /// The other half of Test 3's derivation: when resume would NOT
        /// adopt the volume (e.g. no clean full verify after the abort, or
        /// a seal that was never recorded), naming it would hand the
        /// operator a command that refuses -- so it is not named.
        #[test]
        fn initialized_sealed_but_not_resumable_does_not_name_resume() {
            let msg = clean_clear_message(
                "L6-0003",
                "quarantined",
                "initialized",
                CleanClearFacts {
                    sealed_at_set: true,
                    counts_as_copy: false,
                    resume_would_reconfirm: false,
                },
            );
            assert!(
                !msg.to_lowercase().contains("resume"),
                "resume would refuse here, so it must not be named: {msg}"
            );
            assert!(!msg.contains("RETURNED TO SERVICE"), "{msg}");
        }

        /// The `sealed_at`-set note is materially true and worth saying
        /// (the bytes ARE on the tape) precisely in state (B) -- assert it
        /// is actually said, not just that nothing false is said.
        #[test]
        fn initialized_sealed_but_unconfirmed_says_the_tape_is_physically_sealed() {
            let msg = clean_clear_message(
                "L6-0003",
                "quarantined",
                "initialized",
                CleanClearFacts {
                    sealed_at_set: true,
                    counts_as_copy: false,
                    resume_would_reconfirm: false,
                },
            );
            assert!(
                msg.to_lowercase().contains("physically sealed"),
                "sealed_at is set -- the tape really does carry the seal marker and bytes, \
                 which is a materially different fact from a blank tape: {msg}"
            );
        }

        /// `returned_to_service_json` in isolation: the conjunction must
        /// never read true unless BOTH `cleared` and `counts_as_copy` are
        /// true.
        #[test]
        fn returned_to_service_json_requires_both_cleared_and_counts_as_copy() {
            assert!(returned_to_service_json(true, true));
            assert!(!returned_to_service_json(true, false));
            assert!(!returned_to_service_json(false, true));
            assert!(!returned_to_service_json(false, false));
        }
    }

    /// Issue #361: the populated write history is headed "Writes:" too —
    /// tests/cli_smoke.rs reaches only the empty case, since a volume with
    /// `writes` rows needs a tape. "Receipt" means the recipient list.
    #[test]
    fn write_history_is_headed_writes_when_there_are_writes() {
        let row = |unit: &str, completed_at: Option<&str>| WriteRow {
            unit: unit.to_string(),
            version: 3,
            status: "some-status".to_string(),
            started_at: None,
            completed_at: completed_at.map(str::to_string),
            num_slices: None,
            bytes: None,
        };
        let text = render_write_history(&[
            row("photos", Some("2026-09-01 10:00:00")),
            row("docs", None),
        ]);
        assert_eq!(
            text,
            "Writes:\n    photos v3: some-status (2026-09-01 10:00 UTC)\n    \
             docs v3: some-status (not completed)\n"
        );
        assert_eq!(render_write_history(&[]), "Writes: none\n");
    }
}
