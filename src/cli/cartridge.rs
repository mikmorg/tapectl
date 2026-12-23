use clap::Subcommand;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use tabled::Tabled;

use crate::cli::volume::retire::print_affected_units;
use crate::cli::Globals;
use crate::config::Config;
use crate::db::events;
use crate::destructive::cartridge::CartridgeRetirePlan;
use crate::destructive::{retire_impacts_json, Commit, RetireImpact, Tier};
use crate::error::{Result, TapectlError};

/// `cartridge erase --help`'s examples (ADR-0012 item 211).
const ERASE_EXAMPLES: &str = "\
Examples:
  See what the loaded tape is and whether it may be erased, changing nothing:
    tapectl cartridge erase --dry-run
  Erase it, typing its label when asked:
    tapectl cartridge erase
  Erase unattended, giving the label the tape shows:
    tapectl cartridge erase --confirm-label L6-0001";

#[derive(Subcommand, Debug)]
pub enum CartridgeCommands {
    /// Register a physical cartridge
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Register {
        /// Barcode label
        #[arg(long)]
        barcode: String,
        /// Media generation (e.g., LTO-6, LTO-7, LTO-7-M8, LTO-8)
        #[arg(long)]
        generation: String,
        /// Nominal capacity, e.g. "2500G".
        ///
        /// Decimal, as printed on the cartridge (K=10^3 ... T=10^12; ADR-0012)
        /// — not the binary unit `slice_size`/`enospc_buffer` use. Defaults to
        /// the generation table's marketed figure (ADR-0010) when omitted —
        /// give this explicitly only when the physical cartridge really differs
        /// (a declared 40 TB LTO-10 cartridge, an mhvtl micro-tape, ...).
        #[arg(long)]
        capacity: Option<String>,
        /// The chip serial you believe this cartridge carries, for one not yet loaded.
        ///
        /// The medium serial you BELIEVE this cartridge carries, for
        /// pre-registering one that has not been loaded yet.
        ///
        /// ADR-0012 amendment (2026-09-16): this is an
        /// unconfirmed CLAIM, stored in `operator_serial` — never the chip's
        /// own report. `volume init` writes the confirmed identity
        /// (`serial_number`) itself, from a real MAM read, the first time
        /// this cartridge is loaded; no operator command ever writes that
        /// column. Correct a wrong claim with `cartridge edit --serial`.
        #[arg(long)]
        serial: Option<String>,
        /// Notes
        #[arg(long)]
        notes: Option<String>,
    },
    /// List cartridges
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    List {
        /// Filter by status (available, in_use, pending_erase, retired_permanent).
        ///
        /// A cartridge's place is a location (ADR-0011), not a status; use
        /// --location.
        #[arg(long)]
        status: Option<String>,
        /// Filter by physical location name -- the sibling of `--status`.
        #[arg(long)]
        location: Option<String>,
    },
    /// Show cartridge details
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Info {
        /// The cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
    },
    /// Move a cartridge to a location, taking its volumes with it
    ///
    /// ADR-0011: a cartridge's PLACE is a location, not a status. This moves
    /// the cartridge and every volume currently on it, in one transaction,
    /// so the shelf and the
    /// catalog cannot disagree. `volume move` does the same from the other
    /// end.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Move {
        /// The cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
        /// Destination location name
        #[arg(long)]
        to: String,
    },
    /// Retire a cartridge permanently — it must never be written again
    ///
    /// ADR-0011: for wear, read errors, or any judgement that the medium is
    /// no longer fit to hold data. This is NOT an erasure and NOT a location
    /// change: the bytes may still be readable, but nothing will ever write
    /// to this cartridge again, and `volume init` refuses to bind it.
    /// `cartridge unretire` is the way back — the operator saying they were
    /// wrong about the medium; `cartridge mark-erased` is a different
    /// statement, that the bytes are gone (ADR-0011, corrected 2026-09-14).
    ///
    /// ADR-0008 Tier 2: the coverage impact is displayed first, and consent
    /// is asked EVERY time — retiring a medium permanently is a declaration
    /// worth confirming even when no unit loses coverage by it.
    /// `--force`/`--yes` supplies that consent.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Retire {
        /// The cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
        /// Why (appended to the cartridge's notes, never overwriting them)
        #[arg(long)]
        reason: Option<String>,
        /// Give the Tier-2 consent this command asks on every run; never the Tier-3 refusal.
        ///
        /// Supply the ADR-0008 Tier-2 consent this command asks on every
        /// run, including when no unit is left below its policy. It does
        /// NOT defeat the Tier-3 refusal — a cartridge holding
        /// the last eligible copy of a live version is refused outright and
        /// no flag reaches it.
        #[arg(long)]
        force: bool,
    },
    /// Erase the tape in the drive, then read it back to prove it.
    ///
    /// It identifies the tape first, checks it against the catalog and asks for
    /// its label.
    ///
    /// ADR-0012 (2026-10-12, items 51 and 52), in order:
    ///
    /// 1. Identifies the tape READ-ONLY and prints what it is: the chip
    ///    serial; File 0's label, uuid, layout version, writer and dates;
    ///    the seal and its front-index totals — or that the tape is blank,
    ///    that File 0 is EMPTY, unreadable, or not written by tapectl. A
    ///    blank tape (and an EMPTY File 0, under the short erase) is left
    ///    alone: there is nothing to erase, and the command succeeds —
    ///    unless the catalog still has a volume on that cartridge (by its
    ///    chip serial). A live one is refused, naming `cartridge
    ///    mark-erased`; a `retired` one is owed the record of its erase, so
    ///    the erase runs as below, confirmed by the chip serial.
    /// 2. Cross-checks the catalog by File 0's uuid and by the chip serial
    ///    (for a damaged File 0, by the label its seal names). A volume the
    ///    catalog still holds — anything not `retired` or `erased`, a live
    ///    copy above all — is refused, naming `volume retire`, the only way
    ///    to give one up. For a volume the catalog has given up, it lists
    ///    each version on the tape that no other copy counts for now (one
    ///    quarantined, retired or erased since no longer counts), or says in
    ///    one line that every version in service has another. For a tapectl tape whose
    ///    volume the catalog does not hold, it says so and names `catalog
    ///    rebuild --from-volume`: after a `db import` of an older backup, that
    ///    is this catalog's own newest tape. `--dry-run` stops here.
    /// 3. Refuses if the chip serial could not be read (the MAM read on the
    ///    drive's `device_sg` failed): nothing else proves afterwards which
    ///    cartridge was erased. Otherwise asks for the volume's label to be
    ///    typed: the one File 0 names, or, when File 0 is damaged, the one its
    ///    seal names (for a tape tapectl did not write: its chip serial).
    ///    Unattended, `--confirm-label` must equal it. `--yes` never gives
    ///    this consent.
    /// 4. Reads the chip again, the drive open read-write: a different
    ///    serial (a cartridge swapped while consent was asked) is refused.
    ///    Then erases: by default SHORT — one filemark at the beginning of the
    ///    tape, seconds; File 0 then reads EMPTY and nothing past it can be
    ///    read. `--long` erases the whole medium (hours on LTO). Never
    ///    degauss or bulk-erase an LTO cartridge: that destroys its factory
    ///    servo tracks.
    /// 5. Reads the tape back: File 0 must be EMPTY (short) or blank (long),
    ///    and the chip serial unchanged.
    /// 6. Records it: an event, the contact, and the cartridge — registered
    ///    by its chip serial (status available) if the catalog did not know
    ///    it, or its retired volumes marked erased and the cartridge made
    ///    available, as `cartridge mark-erased` does (a `retired_permanent`
    ///    cartridge stays retired).
    ///
    /// After either erase `volume init` needs no `--force`: a long erase
    /// leaves the tape blank, and after a short one this catalog's record of
    /// the verified erase (with no write to the cartridge since) proves the
    /// EMPTY File 0 is that erase's filemark (ADR-0012, 2026-10-15, item 57).
    /// An erase done by hand with `mt`, which records nothing, still needs
    /// `--force`.
    ///
    /// Exit status: 0 = erased and verified (also: nothing to erase, and
    /// `--dry-run`). 2 = refused, the tape untouched (among others: the chip
    /// serial unreadable; a blank or EMPTY tape the catalog still has a live
    /// volume on; or a usage error). 3 = erased, but the read-back
    /// reached no verdict (or the tape could not be reopened for it);
    /// nothing recorded —
    /// run it again. 4 = the erase failed part-way; nothing recorded — run it
    /// again. 6 = the read-back contradicts the erase (File 0 still holds
    /// data, or the chip serial changed); nothing recorded. 75 = the catalog
    /// was busy.
    #[command(after_long_help = ERASE_EXAMPLES)]
    Erase {
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        #[arg(long)]
        device: Option<String>,
        /// Erase the whole medium instead of writing a filemark at its start: hours on real LTO.
        ///
        /// For a cartridge that leaves your hands.
        #[arg(long)]
        long: bool,
        /// The label read from the tape (or the chip serial), for an unattended erase.
        ///
        /// The volume's label read from the tape: the one File 0 names, or,
        /// when File 0 is damaged, the one its seal names (for a tape tapectl
        /// did not write, its chip serial), for an unattended erase. It must
        /// equal what the tape says; `--dry-run` prints it.
        #[arg(long, value_name = "LABEL")]
        confirm_label: Option<String>,
    },
    /// Mark a cartridge as erased (available for reuse)
    ///
    /// `tapectl cartridge erase` erases the tape in the drive, verifies it
    /// and records it in one command; this is the statement alone, for a
    /// tape erased some other way. Run it after erasing the tape in the
    /// drive: a long erase (`mt -f
    /// <device> erase`, hours on real LTO) or a filemark at its start (`mt
    /// -f <device> rewind; mt -f <device> weof 1`). Never degauss or
    /// bulk-erase an LTO cartridge: that destroys its factory servo tracks.
    ///
    /// Refused outright on a `retired_permanent` cartridge — no `--force`, no
    /// `--yes`, no exception (ADR-0011, corrected 2026-09-14):
    /// this command's own mutation is the cartridge returning to `available`,
    /// and no amount of consent makes a medium declared permanently unfit fit
    /// again. `cartridge unretire` is the way back.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    MarkErased {
        /// The cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
        /// Override the pending_erase precondition (an ADR-0008 Tier-2 consent).
        ///
        /// Does NOT reach a `retired_permanent` cartridge — `cartridge
        /// unretire` is the way back. Does NOT reach the Tier-3 zero-copy floor
        /// either: if a mounted volume holds a unit's last eligible copy,
        /// marking the cartridge erased is refused, and no flag waives that.
        #[arg(long)]
        force: bool,
    },
    /// Correct a registered cartridge's generation, capacity or claimed serial
    ///
    /// ADR-0012, *Rulings recorded as consequences*: "`cartridge edit
    /// --generation` corrects a wrong generation (Tier 1: it is a fact
    /// correction, and the wrong-medium check at the next init still
    /// applies)." Tier 1 under ADR-0008 — no prompt, no `--force`, no
    /// `--yes`, and it applies to every status, `retired_permanent`
    /// included. This edits only the cartridge's record: it never changes
    /// the generation or capacity of a volume on it (ADR-0010 decision 3:
    /// capacity is decided once at init and stored on the volume).
    ///
    /// `--serial` is a SEPARATE, independently gated correction (ADR-0012
    /// amendment, 2026-09-16): gating is per-flag, not
    /// per-command, because `--generation` is a fact correction (Tier 1)
    /// while `--serial` is a claim about IDENTITY (Tier 2: it asks for
    /// consent). It writes only the claimed serial, never the chip-confirmed
    /// `serial_number`, which no operator command may ever touch. At least
    /// one of `--generation`/`--capacity`/`--serial` must be given; each is
    /// gated independently. `--capacity` (Tier 1) corrects the recorded
    /// nominal capacity alone; it cannot be given with `--generation`, which
    /// re-defaults it.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Edit {
        /// The cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
        /// The cartridge's corrected generation (e.g. LTO-5, LTO-6, LTO-7-M8)
        #[arg(long)]
        generation: Option<String>,
        /// Correct the OPERATOR-claimed serial (never the chip-confirmed one).
        ///
        /// Tier 2 under ADR-0008: it asks for consent (the global `--yes`
        /// gives it), unlike `--generation` above.
        #[arg(long)]
        serial: Option<String>,
        /// Correct the cartridge's recorded nominal capacity (e.g. 2500G, 2.5T)
        ///
        /// Tier 1, a row-only fact correction (ADR-0012 item 365, Q8): the
        /// cartridge's record alone. It never changes the capacity of a
        /// volume on it, which was decided at its `volume init` (ADR-0010).
        #[arg(long, value_name = "SIZE", conflicts_with = "generation")]
        capacity: Option<String>,
    },
    /// Correct a cartridge's barcode label
    ///
    /// ADR-0012: a cartridge's identity is its chip serial; the barcode is a
    /// relabelable sticker. `volume init` gives a cartridge its first
    /// barcode (its first volume's label, or `--barcode`; item 219); this
    /// changes it afterwards. This is a Tier 1 label correction under
    /// ADR-0008, not a destructive act — no prompt, no `--force`, no status
    /// gate — and it is the remedy `volume init`'s auto-register refuses
    /// with when the loaded medium's serial collides with an
    /// already-registered barcode.
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Relabel {
        /// The cartridge: its current barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
        /// New barcode
        new_barcode: String,
    },
    /// Reverse a `cartridge retire`: the medium is fit after all.
    ///
    /// The operator saying they were wrong about the *medium*, not that its
    /// bytes are gone.
    ///
    /// ADR-0012's consequences bullet: restores the cartridge, and any
    /// volumes retired with it, to the status recorded in the `events`
    /// audit trail from that retirement (`cartridge retire` already logs
    /// `old_value` there — no schema change needed). If that history is
    /// gone (a catalog rebuilt from tape since), the cartridge falls back
    /// to `available` and any volumes are left untouched — an honest
    /// partial restore beats a guessed status, and the command says so.
    ///
    /// Tier 1 under ADR-0008: a correction of a claim, not a destructive
    /// act — no prompt, no `--force`, no `--yes`. Refuses when the
    /// cartridge is not `retired_permanent`, naming its actual status.
    /// `cartridge mark-erased` is untouched by this command and remains
    /// the separate, irreversible statement that the bytes are gone
    /// (ADR-0011, corrected 2026-09-14).
    ///
    /// Exit status: 0 = done; 2 = an error or a refusal; 75 = the catalog was busy.
    Unretire {
        /// The cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: String,
    },
    /// Show the MAM journal: every MAM read taken of a cartridge, verbatim
    ///
    /// ADR-0013: every `sg_read_attr` a recording command runs is kept
    /// whole — including the attributes tapectl does not parse, such as the
    /// medium's own ring of the last four drives that loaded it — because
    /// loading the cartridge overwrites them. The recording commands are
    /// every one that opens a contact (`volume init`, `write`, `resume`,
    /// `verify`, `identify`, `read-slices`, `compact`, `restore`, `catalog
    /// rebuild`, `cartridge erase`, `drive eject`), `drive poll`, and `drive
    /// cleaned` (against no contact). `drive status` records nothing, by
    /// design, and neither does any `--dry-run`: their reads are not here.
    /// Lists the rows, oldest first; `--raw <ROW>` prints one row's tool
    /// output exactly as captured.
    ///
    /// A cartridge's rows are found two ways: reads taken in a contact
    /// attributed to it, and reads whose chip serial is its confirmed
    /// serial — so a read taken before it was registered is found too.
    /// With neither a barcode nor `--serial`, every row is listed, including
    /// reads no cartridge could be named for. Read-only.
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Journal {
        /// A registered cartridge: its barcode, or the serial its chip reports
        #[arg(value_name = "CARTRIDGE")]
        barcode: Option<String>,
        /// Select by the medium serial the chip reported (for a cartridge not registered).
        ///
        /// Select by the medium serial the chip reported instead (for a
        /// cartridge that is not registered)
        #[arg(long, conflicts_with = "barcode")]
        serial: Option<String>,
        /// Print this journal row's raw `sg_read_attr` output, byte for byte
        #[arg(long, value_name = "ROW")]
        raw: Option<i64>,
    },
}

#[derive(Tabled, Serialize)]
struct CartridgeRow {
    #[tabled(rename = "Barcode")]
    barcode: String,
    /// The cartridge's identity (ADR-0012): the chip serial a MAM read
    /// recorded, or else the operator's claim marked as one, or `(none)`
    /// (#516). Since item 219 the barcode is the volume's label, so without
    /// this column the list never showed which physical tape a row is.
    /// Table-only: `--json` carries the two values themselves, keyed as
    /// `cartridge info --json` keys them.
    #[tabled(rename = "Serial")]
    #[serde(skip)]
    serial: String,
    #[tabled(skip)]
    serial_number: Option<String>,
    #[tabled(skip)]
    operator_serial: Option<String>,
    /// The cartridge's generation (`cartridges.media_type`). Table-only
    /// until CTO decision 2026-09-11 (architecture review C2 follow-up, C2b).
    /// Headed and keyed "generation" since 1.9.0 (ADR-0012 item 208: the
    /// glossary's word, never "type"), the same key `cartridge info --json`
    /// gives the same column.
    #[tabled(rename = "Generation")]
    generation: String,
    #[tabled(rename = "Status")]
    status: String,
    /// ADR-0011: the question an operator asks of a cartridge most often
    /// ("where is it?") and could not ask before — `cartridges.location_id`
    /// had no reader. Empty when the cartridge has never been placed.
    /// ADDITIVE in `--json`, per the C2b discipline noted above.
    #[tabled(rename = "Location", display_with = "display_opt_string")]
    location: Option<String>,
    /// Table-only until CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b). The chip's count at the newest contact that read
    /// one, else `total_load_count` from the bind (review 15 B5b-4; the
    /// same as `cartridge info --json`'s "loads"). Since issue #184,
    /// `None` here is a REAL state (never observed via MAM), not merely
    /// LEFT JOIN defensiveness -- `--json` already serialised it as `null`
    /// (`pin_cartridge_rows_json_shape` below), but every real row used to
    /// come back `Some` (the column's unused `DEFAULT 0`), so a consumer
    /// could previously treat this key as always-a-number in practice. It
    /// can now genuinely be `null`.
    #[tabled(rename = "Loads", display_with = "display_opt_i64")]
    loads: Option<i64>,
    /// Table-only until CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b).
    #[tabled(rename = "Volume", display_with = "display_opt_string")]
    volume: Option<String>,
}

/// Renders a load count. `None` means the MAM load count has never been
/// observed for this cartridge (issue #184) -- rendered as the word
/// "unknown", the one spelling used here and in `cartridge info`'s
/// plain-text render, never as blank (indistinguishable from a stripped 0)
/// or as `0` (a false claim about wear).
/// `cartridge info`'s volume history (issue #307): each mount with BOTH its
/// dates. This printed the word "unmounted" and dropped the timestamp it had
/// just selected.
fn volume_history_lines(volumes: &[(String, String, Option<String>)]) -> Vec<String> {
    volumes
        .iter()
        .map(|(label, mounted, unmounted)| match unmounted {
            Some(u) => format!(
                "    {label} (mounted {}, unmounted {})",
                crate::render::table_time(mounted),
                crate::render::table_time(u)
            ),
            None => format!(
                "    {label} (current, mounted {})",
                crate::render::table_time(mounted)
            ),
        })
        .collect()
}

/// `cartridge info`'s two dates of use (issue #307): the last bind
/// (`cartridges.last_use`, which only binding writes — so it is labelled for
/// what it is) and the last contact of any kind (`cartridge_contacts`).
fn contact_lines(
    last_bind: Option<&str>,
    last_contact: Option<&crate::tape::cartridge_health::LastContact>,
) -> Vec<String> {
    vec![
        format!(
            "  Last bind:    {}",
            last_bind
                .map(crate::render::table_time)
                .unwrap_or_else(|| "never".to_string())
        ),
        format!(
            "  Last contact: {}",
            last_contact
                .map(|c| format!(
                    "{} ({}, {})",
                    crate::render::table_time(&c.at),
                    c.operation,
                    c.outcome.as_deref().unwrap_or("did not close")
                ))
                .unwrap_or_else(|| "none recorded".to_string())
        ),
    ]
}

fn display_opt_i64(v: &Option<i64>) -> String {
    v.map(|n| n.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn display_opt_string(v: &Option<String>) -> String {
    v.clone().unwrap_or_default()
}

/// `cartridge list`'s Serial cell (#516): the chip-confirmed serial when a
/// MAM read recorded one, the operator's claim marked "(claimed)" when only
/// that exists, `(none)` otherwise, the word `cartridge info` uses.
fn serial_cell(serial_number: &Option<String>, operator_serial: &Option<String>) -> String {
    match (serial_number, operator_serial) {
        (Some(chip), _) => chip.clone(),
        (None, Some(claim)) => format!("{claim} (claimed)"),
        (None, None) => "(none)".to_string(),
    }
}

/// `cartridge info`'s two serial lines, split out so the exact rendered text
/// is assertable without capturing stdout (the `EditOutcome` pattern below).
///
/// ADR-0012 amendment, 2026-09-16 (issue #197): "`cartridge info` shows
/// both, labelled" — a chip-confirmed identity (`serial_number`) and an
/// operator's unconfirmed claim (`operator_serial`) are different facts, and
/// an operator reading this output must be able to tell which is which at a
/// glance, never inferring confirmation from mere presence.
fn serial_info_lines(
    serial_number: &Option<String>,
    operator_serial: &Option<String>,
) -> (String, String) {
    (
        format!(
            "  Serial (chip-confirmed):   {}",
            serial_number.as_deref().unwrap_or("(none)")
        ),
        format!(
            "  Serial (operator-claimed): {}",
            operator_serial.as_deref().unwrap_or("(none)")
        ),
    )
}

/// `cartridge list --json` shape. The generation (keyed `media_type` until
/// 1.9.0)/`loads`/`volume` were table-only until CTO decision 2026-09-11
/// (architecture review C2 follow-up, C2b); `location` is additive since
/// ADR-0011.
fn cartridge_rows_to_json(rows: &[CartridgeRow]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap()
}

/// `cartridges.status`'s CHECK constraint as of migration 012
/// (`src/db/migrations/012_cartridge_lifecycle.sql`) — ADR-0011 dropped
/// `offsite` from this set: a cartridge's place is a location now, not a
/// status.
const CARTRIDGE_STATUSES: &[&str] = &["available", "in_use", "pending_erase", "retired_permanent"];

/// `cartridge list --status` is a usage error when it names anything other
/// than one of `CARTRIDGE_STATUSES` (issue #171, ADR-0012) — silently
/// answering "no cartridges registered" for a typo is worse than refusing.
fn validate_cartridge_status(value: &str) -> Result<()> {
    crate::config::validate_closed_set("--status", value, CARTRIDGE_STATUSES)
        .map_err(TapectlError::Other)
}

/// The barcode a `<CARTRIDGE>` argument names: the cartridge wearing it as
/// its barcode, or the one whose chip reported it as its serial (ADR-0012
/// item 208; [`crate::db::queries::find_cartridge`], the one lookup). An
/// argument no cartridge has comes back as typed, trimmed, so each command
/// keeps its own "not found".
fn named(conn: &Connection, arg: &str) -> Result<String> {
    Ok(match crate::db::queries::find_cartridge(conn, arg)? {
        Some(found) => found.barcode,
        None => arg.trim().to_string(),
    })
}

/// What `cartridge list` prints when it has no rows (item 358 Q90): a filter
/// that matches nothing says so, and only an unfiltered list says that no
/// cartridge is registered.
fn no_cartridges_text(status: Option<&str>, location: Option<&str>) -> String {
    let mut given = Vec::new();
    if let Some(s) = status {
        given.push(format!("status {s}"));
    }
    if let Some(l) = location {
        given.push(format!("location {l}"));
    }
    if given.is_empty() {
        "no cartridges registered".to_string()
    } else {
        format!("no cartridges match ({})", given.join(", "))
    }
}

pub fn run(
    conn: &Connection,
    config: &crate::config::Config,
    command: &CartridgeCommands,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    match command {
        CartridgeCommands::Register {
            barcode,
            generation,
            capacity,
            serial,
            notes,
        } => {
            // MAM serials are trimmed at parse (src/tape/mam.rs); this flag
            // is typed by a human and was stored raw, so a trailing space
            // used to produce a second row the unique index cannot catch
            // and that would never match the medium.
            let barcode = barcode.trim();
            let serial = serial.as_deref().map(str::trim);
            refuse_empty_barcode(barcode)?;
            if let Some(s) = serial {
                refuse_empty_serial(s)?;
            }

            // Pre-check both UNIQUE columns and refuse by name — the
            // established idiom in this crate (see
            // src/volume/write.rs's volume-label check) is pre-check-then-
            // named-error, never matching the raw SQLite constraint
            // failure.
            let barcode_taken: Option<i64> = conn
                .query_row(
                    "SELECT id FROM cartridges WHERE barcode = ?1",
                    params![barcode],
                    |row| row.get(0),
                )
                .optional()?;
            if barcode_taken.is_some() {
                return Err(TapectlError::Other(format!(
                    "cartridge \"{barcode}\" already exists"
                )));
            }
            refuse_barcode_that_is_a_chip_serial(conn, barcode, None)?;
            // ADR-0012 amendment, 2026-09-16 (issue #197): `serial` here is
            // an unconfirmed operator CLAIM, stored in `operator_serial`
            // below -- never `serial_number`, which is written only from a
            // real MAM read. So this checks only against OTHER rows'
            // `serial_number`: a chip cannot report two different
            // cartridges' identity, so typing a value that is already
            // someone else's CONFIRMED serial is almost certainly a typo,
            // worth catching by name. It deliberately does NOT check other
            // rows' `operator_serial` -- two operators can mistype the same
            // wrong value for two different cartridges, and refusing that
            // at registration would be a UNIQUE constraint by another name,
            // which is exactly what `operator_serial` (migration 016)
            // declines to be. A duplicate, unconfirmed claim is tolerated;
            // it resolves itself the first time either cartridge is loaded.
            if let Some(s) = serial {
                refuse_serial_confirmed_elsewhere(conn, s, barcode)?;
            }

            // ADR-0010: stored canonical, not the operator's raw spelling,
            // so a later comparison against a detected generation
            // (`volume init`) is a plain string match.
            let parsed = crate::media::parse_generation_or_error(generation)?;
            let canonical_generation = parsed.as_str();
            // ADR-0012 item 365 (Q8, review 15 G3-3): the size as parsed,
            // in bytes, always, so a typo shows before it is relied on.
            let (cap, capacity_display) = match capacity {
                Some(c) => {
                    let bytes = crate::media::parse_capacity_to_bytes(c)?;
                    (bytes, capacity_echo(bytes, None))
                }
                None => {
                    let bytes = parsed.native_capacity_bytes() as i64;
                    (bytes, capacity_echo(bytes, Some(canonical_generation)))
                }
            };
            // `total_load_count` is bound explicitly as NULL rather than
            // left to the schema's `DEFAULT 0` (issue #184): a hand-
            // registered cartridge has by construction never had its MAM
            // load count read, so "unknown" is the honest state, not a
            // false "zero loads" that a later bind with no readable load
            // count (`bind_cartridge`'s `COALESCE`) would otherwise make
            // permanent.
            // Issue #241: every refusal above is a fact about the request
            // (barcode taken, serial collision, bad generation/capacity)
            // and stays ahead of this return — a dry run must still refuse
            // what the real run would refuse.
            if dry_run {
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"barcode": barcode, "generation": canonical_generation,
                                           "capacity": capacity_display, "dry_run": true}),
                    );
                } else {
                    println!(
                        "would register cartridge \"{barcode}\" ({canonical_generation}, \
                         {capacity_display}) (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }
            // `operator_serial`, never `serial_number` (ADR-0012 amendment,
            // 2026-09-16; issue #197): this command records only the
            // operator's claim. `serial_number` is left NULL and is written
            // only from a real MAM read (`volume::binding::record_medium_serial`).
            // A-4 (#613): the row and its audit row in one transaction.
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO cartridges
                    (barcode, media_type, nominal_capacity, operator_serial, notes, total_load_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![barcode, canonical_generation, cap, serial, notes],
            )?;
            let id = tx.last_insert_rowid();
            events::log_created(&tx, "cartridge", id, barcode, None)?;
            tx.commit()?;
            if json_output {
                crate::render::print_json(&serde_json::json!({"id": id, "barcode": barcode}));
            } else {
                println!(
                    "cartridge \"{barcode}\" registered (id={id}, {canonical_generation}, {capacity_display})"
                );
            }
        }
        CartridgeCommands::List { status, location } => {
            if let Some(s) = status {
                validate_cartridge_status(s)?;
            }
            // ADR-0012 item 357 (Q82): an unknown --location is an error,
            // never an empty list.
            // The check and the filter use the same trimmed name (as
            // `report needs` does).
            let location = location.as_deref().map(str::trim);
            if let Some(x) = location {
                let known = crate::location::known_location_names(conn)?;
                if !known.iter().any(|k| k == x) {
                    let list = crate::location::known_locations_hint(&known);
                    return Err(crate::error::TapectlError::Other(format!(
                        "location \"{x}\" not found ({list})"
                    )));
                }
            }
            let rows = cartridge_rows(conn, status.as_deref(), location)?;
            if json_output {
                crate::render::print_json(&cartridge_rows_to_json(&rows));
            } else if rows.is_empty() {
                println!("{}", no_cartridges_text(status.as_deref(), location));
            } else {
                println!(
                    "{}",
                    crate::render::tabled_table(&rows, crate::render::terminal_width())
                );
            }
        }
        CartridgeCommands::Info { barcode } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            #[allow(clippy::type_complexity)]
            let (
                id,
                media,
                status,
                loads,
                cap,
                created,
                notes,
                location,
                serial_number,
                operator_serial,
            ): (
                i64,
                String,
                String,
                Option<i64>,
                i64,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = conn
                .query_row(
                    // LEFT JOIN: a cartridge that has never been placed must
                    // still be inspectable (ADR-0011).
                    "SELECT c.id, c.media_type, c.status, COALESCE((SELECT cc.chip_load_count FROM cartridge_contacts cc
                           WHERE cc.cartridge_id = c.id AND cc.chip_load_count IS NOT NULL
                           ORDER BY cc.opened_at DESC, cc.id DESC LIMIT 1),
                          c.total_load_count), c.nominal_capacity,
                            c.created_at, c.notes, l.name, c.serial_number, c.operator_serial
                     FROM cartridges c
                     LEFT JOIN locations l ON l.id = c.location_id
                     WHERE c.barcode = ?1",
                    params![barcode],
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
                        ))
                    },
                )
                .map_err(|e| {
                    crate::cli::not_found_or_db_error(e, || {
                        TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
                    })
                })?;

            // Issue #307: the last BIND (`last_use` — only binding sets it)
            // and the last CONTACT (`cartridge_contacts`), labelled for what
            // each is: a tape verified last week but bound six months ago
            // must not read as untouched for six months.
            let last_bind: Option<String> = conn.query_row(
                "SELECT last_use FROM cartridges WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            let last_contact = crate::tape::cartridge_health::last_contact(conn, id)?;

            // Get volume history
            let mut stmt = conn.prepare(
                "SELECT v.label, cv.mounted_at, cv.unmounted_at
                 FROM cartridge_volumes cv
                 JOIN volumes v ON v.id = cv.volume_id
                 WHERE cv.cartridge_id = ?1
                 ORDER BY cv.mounted_at DESC",
            )?;
            let volumes: Vec<(String, String, Option<String>)> = stmt
                .query_map(params![id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            // Issue #391 / #299 (ADR-0012 2026-10-06 item 11): the chip's
            // lifetime attributes and the drive's counters for this
            // cartridge, from the journal — figures, and a warning only on
            // what the hardware raised.
            let wear = crate::tape::wear::for_cartridge(conn, id, None)?;
            if json_output {
                // Review 15 UX2-2 (item 212): every time RFC 3339 with `Z`.
                crate::render::print_json(&crate::render::timed(
                    // `location` is ADDITIVE (ADR-0011); `serial_number` /
                    // `operator_serial` likewise (ADR-0012 amendment,
                    // 2026-09-16; issue #197); `wear` likewise (#391).
                    serde_json::json!({
                        "barcode": barcode, "generation": media, "status": status,
                        "loads": loads, "location": location, "volumes": volumes.len(),
                        "serial_number": serial_number, "operator_serial": operator_serial,
                        "wear": {"lines": wear.lines(), "warnings": wear.warnings()},
                        // Issue #307, additive: each mount with both ends,
                        // the last bind and the last contact.
                        "last_bind": last_bind.as_deref().map(crate::render::json_time),
                        "last_contact": last_contact.as_ref().map(|c| serde_json::json!({
                            "at": crate::render::json_time(&c.at), "operation": c.operation,
                            "outcome": c.outcome,
                        })),
                        "volume_history": volumes.iter().map(|(label, mounted, unmounted)| {
                            serde_json::json!({
                                "label": label, "mounted_at": mounted, "unmounted_at": unmounted,
                            })
                        }).collect::<Vec<_>>(),
                    }),
                ));
            } else {
                println!("Cartridge: {barcode}");
                println!("  Generation: {media}");
                println!("  Status:   {status}");
                let (chip_line, operator_line) =
                    serial_info_lines(&serial_number, &operator_serial);
                println!("{chip_line}");
                println!("{operator_line}");
                println!(
                    "  Location: {}",
                    location.as_deref().unwrap_or("(not placed)")
                );
                println!("  Loads:    {}", display_opt_i64(&loads));
                // Decimal: a cartridge capacity is what the box says (ADR-0012).
                // This divided by 1024^3 and called it GB, so `cartridge info`
                // reported a 2.5 TB cartridge as 2328 GB — a wrong number, not
                // just a wrong label (issue #204, class 2).
                println!("  Capacity: {}", crate::util::format_bytes_decimal(cap));
                println!("  Created:  {created}");
                for line in contact_lines(last_bind.as_deref(), last_contact.as_ref()) {
                    println!("{line}");
                }
                if let Some(n) = &notes {
                    println!("  Notes:    {n}");
                }
                if !volumes.is_empty() {
                    println!("  Volume history:");
                    for line in volume_history_lines(&volumes) {
                        println!("{line}");
                    }
                }
                println!("  Wear (figures only; ADR-0012 sets no threshold yet):");
                for line in wear.lines() {
                    println!("    {line}");
                }
            }
        }
        CartridgeCommands::Move { barcode, to } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            // Issue #230: `--dry-run` is global and was silently ignored
            // here — the move committed. `crate::location::move_together` now honours it and
            // returns the outcome it WOULD have written, so the dry branch
            // has the same facts to print as the real one: which cartridge,
            // which destination, and every volume that would travel with
            // it. Following `Relabel` above, the marker is emitted only in
            // the dry branch, so the real run's output is unchanged.
            let outcome = crate::cli::location::move_cartridge(conn, barcode, to, dry_run)?;
            if json_output {
                let mut obj = serde_json::json!({
                    "barcode": barcode,
                    "location": to,
                    "volumes_moved": outcome.volumes,
                    "already_there": outcome.already_there,
                });
                if dry_run {
                    obj["dry_run"] = serde_json::json!(true);
                }
                crate::render::print_json(&obj);
            } else if outcome.already_there {
                println!(
                    "cartridge \"{barcode}\" is already at \"{}\": nothing changed",
                    to.trim()
                );
            } else if dry_run {
                println!(
                    "cartridge \"{barcode}\" would be moved to \"{to}\" \
                     (DRY RUN — no changes made)"
                );
                match outcome.volumes.len() {
                    0 => println!("  no volumes on this cartridge"),
                    n => println!(
                        "  {} would move with it: {}",
                        crate::render::plural(n as i64, "volume", "volumes"),
                        outcome.volumes.join(", ")
                    ),
                }
            } else {
                println!("cartridge \"{barcode}\" moved to \"{to}\"");
                match outcome.volumes.len() {
                    0 => println!("  no volumes on this cartridge"),
                    n => println!(
                        "  {} moved with it: {}",
                        crate::render::plural(n as i64, "volume", "volumes"),
                        outcome.volumes.join(", ")
                    ),
                }
            }
        }
        CartridgeCommands::Retire {
            barcode,
            reason,
            force,
        } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            cartridge_retire(conn, config, barcode, reason.as_deref(), *force, globals)?;
        }
        CartridgeCommands::Erase {
            device,
            long,
            confirm_label,
        } => {
            cartridge_erase_command(
                conn,
                config,
                device.as_deref(),
                *long,
                confirm_label.as_deref(),
                globals,
            )?;
        }
        CartridgeCommands::MarkErased { barcode, force } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            cartridge_mark_erased(conn, config, barcode, *force, globals)?;
        }
        CartridgeCommands::Edit {
            barcode,
            generation,
            serial,
            capacity,
        } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            // ADR-0012 amendment, 2026-09-16 (issue #197): gating is
            // PER-FLAG, not per-command -- `--generation` stays Tier 1
            // (ungated), `--serial` is Tier 2 (gated via
            // `cli::consent::confirm`, using the global `--yes` exactly as
            // `db import` does: a plain identity-claim change with no
            // computed coverage risk to show). Each is independently
            // optional, but at least one must be given.
            if generation.is_none() && serial.is_none() && capacity.is_none() {
                return Err(TapectlError::Other(
                    "cartridge edit: nothing to do -- give --generation, --capacity or --serial"
                        .to_string(),
                ));
            }
            // ADR-0012 item 365 (Q8): parsed before the serial's consent, so
            // a bad size refuses with nothing applied.
            let capacity_bytes = capacity
                .as_deref()
                .map(crate::media::parse_capacity_to_bytes)
                .transpose()?;

            // Q70: the serial's refusals and consent come BEFORE the
            // generation commits, so a refused prompt leaves nothing applied.
            // A bad --generation is refused before the serial's consent is asked
            // (round 9 U6); `cartridge_edit` parses it again, unchanged.
            if let Some(g) = generation.as_deref() {
                crate::media::parse_generation_or_error(g)?;
            }
            let serial_plan = serial
                .as_deref()
                .map(|s| plan_serial_edit(conn, barcode, s, globals))
                .transpose()?;
            let generation_outcome = generation
                .as_deref()
                .map(|g| cartridge_edit(conn, barcode, g, dry_run))
                .transpose()?;
            let capacity_outcome = capacity_bytes
                .map(|bytes| cartridge_edit_capacity(conn, barcode, bytes, dry_run))
                .transpose()?;
            let serial_outcome = serial_plan
                .map(|p| apply_serial_edit(conn, barcode, p))
                .transpose()?;

            if json_output {
                let mut obj = serde_json::json!({ "barcode": barcode, "dry_run": dry_run });
                let map = obj.as_object_mut().unwrap();
                if let Some(outcome) = &generation_outcome {
                    map.insert(
                        "media_type".to_string(),
                        serde_json::json!({
                            "old": outcome.old_media_type,
                            "new": outcome.new_media_type,
                        }),
                    );
                    map.insert(
                        "nominal_capacity".to_string(),
                        serde_json::json!({
                            "old": outcome.old_capacity,
                            "new": outcome.new_capacity,
                            "redefaulted": outcome.redefaulted,
                        }),
                    );
                    // Plain `dry_run`, not `dry_run && changed`. The field
                    // answers "was this invocation a dry run?", and a
                    // consumer asking "did anything mutate?" reads
                    // `changed`. Conflating them made `--dry-run` on a
                    // same-value no-op report `dry_run: false`, which reads
                    // alone as "this was a real run" — the opposite of the
                    // truth. `Relabel` already reports a plain `true`; this
                    // matches it.
                    map.insert("changed".to_string(), serde_json::json!(outcome.changed));
                }
                if let Some(outcome) = &capacity_outcome {
                    map.insert(
                        "nominal_capacity".to_string(),
                        serde_json::json!({
                            "old": outcome.old,
                            "new": outcome.new,
                            "redefaulted": false,
                        }),
                    );
                    map.insert("changed".to_string(), serde_json::json!(outcome.changed));
                }
                if let Some(outcome) = &serial_outcome {
                    map.insert(
                        "operator_serial".to_string(),
                        serde_json::json!({
                            "old": outcome.old,
                            "new": outcome.new,
                            "changed": outcome.changed,
                        }),
                    );
                }
                crate::render::print_json(&obj);
            } else {
                if let Some(outcome) = &generation_outcome {
                    if !outcome.changed {
                        println!(
                            "cartridge \"{barcode}\" is already {}; nothing changed",
                            outcome.new_media_type
                        );
                    } else {
                        let suffix = if dry_run {
                            " (DRY RUN — no changes made)"
                        } else {
                            ""
                        };
                        println!(
                            "cartridge \"{barcode}\" media_type: {} -> {}{suffix}",
                            outcome.old_media_type, outcome.new_media_type
                        );
                        println!("{}", outcome.capacity_note);
                        for (label, vol_media) in &outcome.mismatched_volumes {
                            println!(
                                "warning: volume \"{label}\" has an open mount on this \
                                 cartridge and was planned as {vol_media}, which now differs \
                                 from the corrected generation {} -- display only, nothing \
                                 about the volume is changed (ADR-0010 decision 3)",
                                outcome.new_media_type
                            );
                        }
                    }
                }
                if let Some(outcome) = &capacity_outcome {
                    println!("{}", outcome.line(barcode, dry_run));
                }
                if let Some(outcome) = &serial_outcome {
                    if !outcome.changed {
                        println!(
                            "cartridge \"{barcode}\"'s claimed serial is already {}; nothing changed",
                            outcome.new
                        );
                    } else {
                        let suffix = if dry_run {
                            " (DRY RUN — no changes made)"
                        } else {
                            ""
                        };
                        println!(
                            "cartridge \"{barcode}\" operator_serial: {} -> {}{suffix}",
                            outcome.old.as_deref().unwrap_or("(none)"),
                            outcome.new
                        );
                    }
                }
            }
        }
        CartridgeCommands::Relabel {
            barcode,
            new_barcode,
        } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            // Same reasoning as `Register` above: a typed barcode is stored
            // trimmed everywhere else, so `relabel` must not become the one
            // remaining writer that leaves a trailing space the unique index
            // cannot catch and that `register`/`info`/`move` would never
            // match again. (`named` trims the cartridge argument.)
            let new_barcode = new_barcode.trim();
            refuse_empty_barcode(new_barcode)?;
            let id: i64 = conn
                .query_row(
                    "SELECT id FROM cartridges WHERE barcode = ?1",
                    params![barcode],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    crate::cli::not_found_or_db_error(e, || {
                        TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
                    })
                })?;
            // `barcode` is `TEXT NOT NULL UNIQUE` (012_cartridge_lifecycle.sql).
            // Refuse a taken destination by name rather than surface the raw
            // constraint failure — same discipline as the auto-register
            // collision this command exists to remedy.
            let taken: Option<i64> = conn
                .query_row(
                    "SELECT id FROM cartridges WHERE barcode = ?1",
                    params![new_barcode],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(TapectlError::Other(format!(
                    "cartridge \"{new_barcode}\" already exists; choose a different barcode"
                )));
            }
            refuse_barcode_that_is_a_chip_serial(conn, new_barcode, Some(id))?;
            // Tier 1 (ADR-0008): no consent gate, but still honours
            // --dry-run like its peers (Retire, MarkErased).
            if dry_run {
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"old": barcode, "new": new_barcode, "dry_run": true}),
                    );
                } else {
                    println!(
                        "cartridge \"{barcode}\" would be relabelled to \"{new_barcode}\" \
                         (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }
            // A-4 (#613): the change and its audit row in one transaction.
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE cartridges SET barcode = ?1 WHERE id = ?2",
                params![new_barcode, id],
            )?;
            // Convention: matches `location rename` (src/cli/location.rs) —
            // action "renamed", entity_label the NEW label, old/new value in
            // old_value/new_value.
            events::log_field_change(
                &tx,
                "cartridge",
                id,
                new_barcode,
                "renamed",
                "barcode",
                Some(barcode),
                new_barcode,
                None,
            )?;
            tx.commit()?;
            if json_output {
                crate::render::print_json(&serde_json::json!({"old": barcode, "new": new_barcode}));
            } else {
                println!("cartridge \"{barcode}\" relabelled to \"{new_barcode}\"");
            }
        }
        CartridgeCommands::Unretire { barcode } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = named(conn, barcode)?;
            let barcode = barcode.as_str();
            cartridge_unretire(conn, barcode, globals)?;
        }
        CartridgeCommands::Journal {
            barcode,
            serial,
            raw,
        } => {
            // ADR-0012 item 208: a barcode or the chip serial.
            let barcode = barcode.as_deref().map(|b| named(conn, b)).transpose()?;
            let selector = journal_selector(conn, barcode.as_deref(), serial.as_deref())?;
            match raw {
                Some(id) => {
                    let bytes = journal_raw(conn, &selector, *id)?;
                    if json_output {
                        crate::render::print_json(&journal_raw_json(*id, bytes.as_deref()));
                    } else {
                        match bytes {
                            // Verbatim: no added newline, no lossy decode.
                            Some(b) => {
                                use std::io::Write;
                                std::io::stdout().write_all(&b)?;
                            }
                            None => eprintln!(
                                "MAM journal row {id} has no raw output: the tool never ran"
                            ),
                        }
                    }
                }
                None => {
                    let rows = crate::tape::mam_journal::entries(conn, &selector)?;
                    if json_output {
                        crate::render::print_json(&rows);
                    } else if rows.is_empty() {
                        println!("no MAM journal rows");
                    } else {
                        let table: Vec<JournalTableRow> =
                            rows.iter().map(JournalTableRow::from).collect();
                        println!(
                            "{}",
                            crate::render::tabled_table(&table, crate::render::terminal_width())
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Resolve `cartridge journal`'s arguments to the rows they name.
/// `cartridge erase` (ADR-0012 2026-10-12): resolve the drive STRICTLY, as
/// every write path does (never a default device), run the erase, print the
/// report. Errors return to `main`, whose `ErrorContract::Erase` gives each
/// its exit code.
fn cartridge_erase_command(
    conn: &Connection,
    config: &crate::config::Config,
    device: Option<&str>,
    long: bool,
    confirm_label: Option<&str>,
    globals: Globals,
) -> Result<()> {
    use crate::volume::erase::{self, EraseOptions, EraseOutcome};
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let device = crate::cli::write_device(config, device)?;
    // ADR-0012 item 216: the facts, once, before a refusal or the consent
    // they rest on. Under `--json` on stderr: stdout is the report alone.
    let mut show = |facts: &[String]| {
        for line in facts {
            if json_output {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
        }
    };
    let report = erase::cartridge_erase_showing(
        conn,
        config,
        &device,
        EraseOptions {
            mode: if long {
                crate::store::EraseMode::Long
            } else {
                crate::store::EraseMode::Short
            },
            confirm_label,
            dry_run,
            block_size: crate::cli::volume::DEFAULT_BLOCK_SIZE,
            cartridge_serial: None,
        },
        &mut show,
    )?;
    for w in &report.warnings {
        eprintln!("{w}");
    }
    if json_output {
        let mut v = serde_json::to_value(&report)
            .map_err(|e| TapectlError::Other(format!("report JSON: {e}")))?;
        if dry_run {
            v["dry_run"] = serde_json::json!(true);
        }
        crate::render::print_json(&v);
        return Ok(());
    }
    // A dry run and a tape with nothing to erase showed no facts on the way:
    // they are printed here, with the verdict. An erase showed them before
    // its consent, so they are not repeated after the reopen.
    if report.outcome != EraseOutcome::Erased {
        for line in report.lines() {
            println!("{line}");
        }
    }
    match report.outcome {
        EraseOutcome::NothingToErase => println!("nothing erased."),
        EraseOutcome::WouldErase => {
            println!(
                "would {} erase this tape; confirm with: --confirm-label {}",
                report.mode,
                report.confirm_label.as_deref().unwrap_or("(none: refused)")
            );
            println!("DRY RUN — nothing written.");
        }
        EraseOutcome::Erased => {
            println!(
                "{} erase done; read back: {}; {}",
                report.mode,
                match report.medium_after {
                    Some(erase::MediumKind::Blank) => "blank",
                    Some(erase::MediumKind::Empty) => "File 0 EMPTY",
                    _ => "?",
                },
                report
                    .chip_serial_after
                    .as_deref()
                    .map(|s| format!("chip serial unchanged ({s})"))
                    .unwrap_or_else(|| "chip serial (none reported)".to_string())
            );
            if let Some(r) = &report.recorded {
                if let Some(c) = &r.cartridge {
                    println!(
                        "cartridge {c}{}: {}",
                        if r.registered {
                            " registered from its chip"
                        } else {
                            ""
                        },
                        r.cartridge_status.as_deref().unwrap_or("")
                    );
                }
                for v in &r.volumes_erased {
                    println!("volume \"{v}\" marked erased");
                }
            }
        }
    }
    Ok(())
}

fn journal_selector(
    conn: &Connection,
    barcode: Option<&str>,
    serial: Option<&str>,
) -> Result<crate::tape::mam_journal::Selector> {
    use crate::tape::mam_journal::Selector;
    if let Some(serial) = serial {
        return Ok(Selector::Serial(serial.trim().to_string()));
    }
    let Some(barcode) = barcode else {
        return Ok(Selector::All);
    };
    let (id, serial_number): (i64, Option<String>) = conn
        .query_row(
            "SELECT id, serial_number FROM cartridges WHERE barcode = ?1",
            params![barcode.trim()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| TapectlError::Other(format!("cartridge \"{barcode}\" not found")))?;
    Ok(Selector::Cartridge { id, serial_number })
}

/// One row's raw bytes, refusing an id the selector does not name — a
/// `--raw` scoped by a barcode must not print another cartridge's read.
fn journal_raw(
    conn: &Connection,
    selector: &crate::tape::mam_journal::Selector,
    id: i64,
) -> Result<Option<Vec<u8>>> {
    use crate::tape::mam_journal::{entries, raw_of, Selector};
    if *selector != Selector::All && !entries(conn, selector)?.iter().any(|e| e.id == id) {
        return Err(TapectlError::Other(format!(
            "MAM journal row {id} is not among the rows selected; run without --raw to list them"
        )));
    }
    raw_of(conn, id)
}

/// `--raw --json`: the text when it is UTF-8 (every recording so far is),
/// otherwise its bytes as hex, so the document always parses.
fn journal_raw_json(id: i64, bytes: Option<&[u8]>) -> serde_json::Value {
    match bytes {
        None => serde_json::json!({"id": id, "raw": null}),
        Some(b) => match std::str::from_utf8(b) {
            Ok(text) => serde_json::json!({"id": id, "raw": text}),
            Err(_) => serde_json::json!({
                "id": id,
                "raw": null,
                "raw_hex": b.iter().map(|x| format!("{x:02x}")).collect::<String>(),
            }),
        },
    }
}

#[derive(Tabled)]
struct JournalTableRow {
    #[tabled(rename = "Row")]
    id: i64,
    /// Shown in UTC (`render::table_time`), as every table time is.
    #[tabled(rename = "Captured")]
    captured_at: String,
    #[tabled(rename = "Contact", display_with = "display_opt_i64_blank")]
    contact_id: Option<i64>,
    #[tabled(rename = "Command")]
    trigger: String,
    #[tabled(rename = "Hook")]
    hook: String,
    #[tabled(rename = "Serial", display_with = "display_opt_string")]
    serial: Option<String>,
    #[tabled(rename = "Read")]
    outcome: String,
}

impl From<&crate::tape::mam_journal::Entry> for JournalTableRow {
    fn from(e: &crate::tape::mam_journal::Entry) -> Self {
        JournalTableRow {
            id: e.id,
            captured_at: crate::render::table_time(&e.captured_at),
            contact_id: e.contact_id,
            trigger: e.trigger.clone(),
            hook: e.hook.clone(),
            serial: e.serial_as_read.clone(),
            outcome: if e.ok {
                format!(
                    "ok ({})",
                    crate::util::format_bytes_binary(e.raw_bytes.unwrap_or(0))
                )
            } else {
                format!(
                    "FAILED: {}",
                    e.error
                        .as_deref()
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                )
            },
        }
    }
}

fn display_opt_i64_blank(v: &Option<i64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string())
}

/// The result of `cartridge edit --generation` (issue #167, ADR-0012 Tier 1),
/// split out from the printing so it is assertable in tests without
/// capturing stdout — the same pattern as `location::MoveOutcome`.
struct EditOutcome {
    /// `false` for the same-value no-op (step 4): nothing was written, no
    /// event was logged, and `old_media_type == new_media_type`.
    changed: bool,
    old_media_type: String,
    new_media_type: String,
    old_capacity: i64,
    new_capacity: i64,
    /// Did the capacity re-default (step 5's first branch)? `false` for the
    /// no-op case too.
    redefaulted: bool,
    /// Step 5's text, stating which capacity branch ran and why. Empty for
    /// the no-op case (nothing to say about capacity when nothing changed).
    capacity_note: String,
    /// Step 6: `(volume label, volume media_type)` for every volume with an
    /// open `cartridge_volumes` mount on this cartridge whose planned
    /// `media_type` now differs from the corrected generation. Display-only
    /// (ADR-0008 Tier 1) — this command never rewrites `volumes.media_type`
    /// or `volumes.capacity_bytes` (ADR-0010 decision 3: capacity is decided
    /// once at init).
    mismatched_volumes: Vec<(String, String)>,
}

/// `cartridge edit --generation`: corrects a registered cartridge's
/// generation (ADR-0012, *Rulings recorded as consequences*; issue #167).
///
/// Tier 1 under ADR-0008 — no prompt, no `--force`, no `--yes` — and applies
/// to every status, `retired_permanent` included: a fact correction is not
/// gated by fitness. Edits only the `cartridges` row; `volumes.media_type`
/// and `volumes.capacity_bytes` are never rewritten (ADR-0010 decision 3 —
/// capacity is decided once at init and stored on the volume).
///
/// `dry_run` still honours the convention every other mutating command in
/// this file follows (`Retire`/`MarkErased`/`Relabel`/`Unretire`): the
/// computed outcome is returned for display, but the transaction in step 7
/// is skipped, so the row and the events table are untouched.
/// A capacity as `register` and `edit --capacity` echo it: decimal, then
/// the exact bytes parsed, and whose default it is when it is one (ADR-0012
/// item 365, Q8, review 15 G3-3).
pub(crate) fn capacity_echo(bytes: i64, default_of: Option<&str>) -> String {
    let shown = format!(
        "{} ({bytes} bytes)",
        crate::util::format_bytes_decimal(bytes)
    );
    match default_of {
        Some(generation) => format!("{shown}, the {generation} default"),
        None => shown,
    }
}

/// What `cartridge edit --capacity` did, or would.
struct CapacityOutcome {
    old: i64,
    new: i64,
    changed: bool,
}

impl CapacityOutcome {
    fn line(&self, barcode: &str, dry_run: bool) -> String {
        if !self.changed {
            return format!(
                "cartridge \"{barcode}\"'s nominal capacity is already {}; nothing changed",
                capacity_echo(self.new, None)
            );
        }
        format!(
            "cartridge \"{barcode}\" nominal_capacity: {} -> {}{}; no volume's capacity \
             changes (ADR-0010)",
            capacity_echo(self.old, None),
            capacity_echo(self.new, None),
            if dry_run {
                " (DRY RUN — no changes made)"
            } else {
                ""
            }
        )
    }
}

/// `cartridge edit --capacity` (ADR-0012 item 365, Q8): the cartridge row's
/// `nominal_capacity` and its audit row, nothing else; the same value is a
/// no-op, and a dry run writes nothing.
fn cartridge_edit_capacity(
    conn: &Connection,
    barcode: &str,
    new: i64,
    dry_run: bool,
) -> Result<CapacityOutcome> {
    let (id, old): (i64, i64) = conn
        .query_row(
            "SELECT id, nominal_capacity FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
            })
        })?;
    let changed = old != new;
    if changed && !dry_run {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE cartridges SET nominal_capacity = ?1 WHERE id = ?2 AND nominal_capacity = ?3",
            params![new, id, old],
        )?;
        events::log_field_change(
            &tx,
            "cartridge",
            id,
            barcode,
            "updated",
            "nominal_capacity",
            Some(&old.to_string()),
            &new.to_string(),
            None,
        )?;
        tx.commit()?;
    }
    Ok(CapacityOutcome { old, new, changed })
}

fn cartridge_edit(
    conn: &Connection,
    barcode: &str,
    generation: &str,
    dry_run: bool,
) -> Result<EditOutcome> {
    // ADR-0012, *Unknown config keys are errors everywhere; closed-set
    // values are validated at load*: the same validator `Register` uses, so
    // the error text cannot drift between the two commands.
    let parsed = crate::media::parse_generation_or_error(generation)?;
    let new_media_type = parsed.as_str();

    let (id, old_media_type, old_capacity): (i64, String, i64) = conn
        .query_row(
            "SELECT id, media_type, nominal_capacity FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
            })
        })?;

    // Step 4: same value -> no-op. No UPDATE, no event, exit 0.
    if old_media_type == new_media_type {
        return Ok(EditOutcome {
            changed: false,
            old_media_type,
            new_media_type: new_media_type.to_string(),
            old_capacity,
            new_capacity: old_capacity,
            redefaulted: false,
            capacity_note: String::new(),
            mismatched_volumes: Vec::new(),
        });
    }

    // Step 5: capacity re-default, mechanical and exact -- no judgement.
    // Equality is tested against the OLD generation's table figure, so this
    // is independent of the binary/decimal parser question (ADR-0012).
    let (new_capacity, redefaulted, capacity_note) =
        match crate::media::Generation::parse(&old_media_type) {
            Some(old_gen) if old_capacity == old_gen.native_capacity_bytes() as i64 => {
                let redefaulted_capacity = parsed.native_capacity_bytes() as i64;
                (
                    redefaulted_capacity,
                    true,
                    format!(
                        "capacity re-defaulted from the {old_media_type} table figure \
                         ({old_capacity}) to the {new_media_type} table figure \
                         ({redefaulted_capacity})"
                    ),
                )
            }
            Some(_) => (
                old_capacity,
                false,
                format!(
                    "capacity left at {old_capacity} (not the {old_media_type} table \
                     figure, so it was set deliberately)"
                ),
            ),
            None => (
                old_capacity,
                false,
                format!(
                    "capacity left at {old_capacity} (the old media_type {old_media_type:?} \
                     does not parse as a recognised generation, so the old table figure \
                     cannot be computed)"
                ),
            ),
        };

    // Step 6: display-only warning for any volume with an open mount here
    // whose planned media_type now disagrees. Never gates; never writes.
    let mut stmt = conn.prepare(
        "SELECT v.label, v.media_type FROM cartridge_volumes cv
         JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL
           AND v.media_type IS NOT NULL AND v.media_type != ?2",
    )?;
    let mismatched_volumes: Vec<(String, String)> = stmt
        .query_map(params![id, new_media_type], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    if dry_run {
        return Ok(EditOutcome {
            changed: true,
            old_media_type,
            new_media_type: new_media_type.to_string(),
            old_capacity,
            new_capacity,
            redefaulted,
            capacity_note,
            mismatched_volumes,
        });
    }

    // Step 7: one transaction for the UPDATE and its event(s).
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE cartridges SET media_type = ?1, nominal_capacity = ?2 WHERE id = ?3",
        params![new_media_type, new_capacity, id],
    )?;
    events::log_field_change(
        &tx,
        "cartridge",
        id,
        barcode,
        "updated",
        "media_type",
        Some(&old_media_type),
        new_media_type,
        None,
    )?;
    if redefaulted {
        events::log_field_change(
            &tx,
            "cartridge",
            id,
            barcode,
            "updated",
            "nominal_capacity",
            Some(&old_capacity.to_string()),
            &new_capacity.to_string(),
            None,
        )?;
    }
    tx.commit()?;

    Ok(EditOutcome {
        changed: true,
        old_media_type,
        new_media_type: new_media_type.to_string(),
        old_capacity,
        new_capacity,
        redefaulted,
        capacity_note,
        mismatched_volumes,
    })
}

/// An empty (or whitespace-only) barcode names no cartridge: `register` and
/// `relabel` refuse it (ADR-0012 item 355, Q70).
fn refuse_empty_barcode(barcode: &str) -> Result<()> {
    if barcode.is_empty() {
        return Err(TapectlError::Other(
            "the barcode is empty: give the cartridge's label".into(),
        ));
    }
    Ok(())
}

/// An empty serial claims nothing: `register --serial` and `edit --serial`
/// refuse it, as the catalog's other serial columns do (`length(serial) > 0`).
fn refuse_empty_serial(serial: &str) -> Result<()> {
    if serial.is_empty() {
        return Err(TapectlError::Other(
            "the serial is empty: give the medium serial, or leave --serial out".into(),
        ));
    }
    Ok(())
}

/// The claim check `register --serial` and `edit --serial` share (ADR-0012
/// item 355, Q70). `serial` is an unconfirmed operator CLAIM, stored in
/// `operator_serial`, never `serial_number` (that comes only from a MAM read).
/// So it is checked only against OTHER cartridges' `serial_number`: a chip
/// cannot report two cartridges' identity, so a value that is already
/// someone else's CONFIRMED serial is almost certainly a typo. Other rows'
/// `operator_serial` is deliberately not checked (two operators can mistype
/// the same wrong value; `operator_serial` declines to be a UNIQUE column).
/// `barcode` is the cartridge the claim is for; its own chip serial is no
/// conflict.
fn refuse_serial_confirmed_elsewhere(conn: &Connection, serial: &str, barcode: &str) -> Result<()> {
    let confirmed_elsewhere: Option<String> = conn
        .query_row(
            "SELECT barcode FROM cartridges WHERE serial_number = ?1 AND barcode <> ?2",
            params![serial, barcode],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(other_barcode) = confirmed_elsewhere {
        return Err(TapectlError::Other(format!(
            "medium serial \"{serial}\" is already the CHIP-CONFIRMED serial of \
             cartridge \"{other_barcode}\" (a real MAM read put it there). \
             Claiming it for \"{barcode}\" would name a \
             cartridge that already has a different, verified identity -- almost \
             certainly a typo. If \"{barcode}\" and \"{other_barcode}\" are the \
             same physical cartridge, it is already registered; use that barcode."
        )));
    }
    Ok(())
}

/// Refuse `barcode` as a cartridge's barcode when it is ANOTHER cartridge's
/// chip serial (review 16 TC-2): every `<CARTRIDGE>` argument is a barcode or
/// a chip serial (item 208), so the two rows would answer to one name, and
/// `find_cartridge` refuses that name for good, `relabel` included. `own` is
/// the row being relabelled: its own chip serial is a barcode it may wear.
fn refuse_barcode_that_is_a_chip_serial(
    conn: &Connection,
    barcode: &str,
    own: Option<i64>,
) -> Result<()> {
    let other: Option<String> = conn
        .query_row(
            "SELECT barcode FROM cartridges WHERE serial_number = ?1 AND id IS NOT ?2",
            params![barcode, own],
            |row| row.get(0),
        )
        .optional()?;
    match other {
        Some(other) => Err(TapectlError::Other(format!(
            "\"{barcode}\" is the chip serial of cartridge \"{other}\", and a cartridge is \
             named by its barcode or its chip serial: a second cartridge wearing it as a \
             barcode could never be named again. If this is that cartridge, it is already \
             registered as \"{other}\"; otherwise choose a different barcode. Nothing was \
             changed."
        ))),
        None => Ok(()),
    }
}

/// The result of `cartridge edit --serial` (ADR-0012 amendment, 2026-09-16;
/// issue #197), split out from printing for the same reason as
/// [`EditOutcome`].
struct SerialEditOutcome {
    /// `false` for the same-value no-op: nothing was written, no event was
    /// logged, no consent was asked (there is nothing to confirm).
    changed: bool,
    old: Option<String>,
    new: String,
}

/// What `edit --serial` has decided: refusals made, consent asked, nothing
/// written. `edit --generation G --serial S` runs this BEFORE the generation
/// commits (ADR-0012 item 355, Q70), so a refused consent leaves both edits
/// unapplied.
struct SerialEditPlan {
    id: i64,
    old: Option<String>,
    new: String,
    /// `false` for the same-value no-op or a dry run: nothing to write.
    write: bool,
    changed: bool,
}

/// `cartridge edit --serial`: corrects the OPERATOR's claim about a
/// cartridge's medium serial (ADR-0012 amendment, 2026-09-16; issue #197).
///
/// Writes ONLY `cartridges.operator_serial` — never `serial_number`, which is
/// written only from a real MAM read
/// (`crate::volume::binding::record_medium_serial`). That is the entire
/// structural point of the ruling: no operator command may ever touch the
/// chip-read column, so "never overwrite a chip-read serial" is true by
/// construction rather than a rule this function has to remember.
///
/// Tier 2 under ADR-0008, unlike `cartridge_edit`'s `--generation` (Tier 1):
/// this is a claim about IDENTITY, gated on consent via
/// `cli::consent::confirm` — the crate's one mechanic for exactly this,
/// used here the same way `db import` uses it: a plain identity-claim
/// change with no COMPUTED coverage risk to show, so `facts` carries at most
/// one informational line (naming a chip-confirmed serial already on the
/// row, if any) rather than ADR-0004 evidence.
///
/// `dry_run` follows the same convention as every other mutating command in
/// this file: the outcome is computed and returned for display, but neither
/// the consent prompt nor the transaction runs.
///
/// This is the deciding half (refusals, consent); `apply_serial_edit` writes.
fn plan_serial_edit(
    conn: &Connection,
    barcode: &str,
    serial: &str,
    globals: Globals,
) -> Result<SerialEditPlan> {
    let Globals {
        dry_run,
        yes: assume_yes,
        ..
    } = globals;
    let serial = serial.trim();
    refuse_empty_serial(serial)?;
    let (id, old_operator_serial, chip_confirmed): (i64, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT id, operator_serial, serial_number FROM cartridges WHERE barcode = ?1",
            params![barcode],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!("cartridge \"{barcode}\" not found"))
            })
        })?;

    // Same-value no-op: nothing to confirm, nothing to write.
    if old_operator_serial.as_deref() == Some(serial) {
        return Ok(SerialEditPlan {
            id,
            old: old_operator_serial,
            new: serial.to_string(),
            write: false,
            changed: false,
        });
    }

    refuse_serial_confirmed_elsewhere(conn, serial, barcode)?;

    if dry_run {
        return Ok(SerialEditPlan {
            id,
            old: old_operator_serial,
            new: serial.to_string(),
            write: false,
            changed: true,
        });
    }

    let action = format!("correct cartridge \"{barcode}\"'s claimed serial to \"{serial}\"");
    let mut facts = Vec::new();
    if let Some(chip) = &chip_confirmed {
        facts.push(format!(
            "cartridge \"{barcode}\" already has a CHIP-CONFIRMED serial ({chip}); this edit \
             changes only the operator's claim and never touches that value"
        ));
    }
    crate::cli::consent::confirm(&action, &facts, assume_yes)?;
    Ok(SerialEditPlan {
        id,
        old: old_operator_serial,
        new: serial.to_string(),
        write: true,
        changed: true,
    })
}

fn apply_serial_edit(
    conn: &Connection,
    barcode: &str,
    plan: SerialEditPlan,
) -> Result<SerialEditOutcome> {
    if plan.write {
        // A-4 (#613): the change and its audit row in one transaction.
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE cartridges SET operator_serial = ?1 WHERE id = ?2",
            params![plan.new, plan.id],
        )?;
        events::log_field_change(
            &tx,
            "cartridge",
            plan.id,
            barcode,
            "updated",
            "operator_serial",
            plan.old.as_deref(),
            &plan.new,
            None,
        )?;
        tx.commit()?;
    }
    Ok(SerialEditOutcome {
        changed: plan.changed,
        old: plan.old,
        new: plan.new,
    })
}

/// Cartridge listing rows, split out from the printing so they are assertable
/// in tests without capturing stdout — the same pattern as `report`'s
/// `dirty_rows` / `fire_risk_rows` / `copies_rows`.
///
/// Issue #110: the status filter used to be INTERPOLATED into the SQL
/// (`WHERE c.status = '{st}'`). It arrives from a clap arg on a
/// single-operator tool, so it was hygiene rather than a live exploit — but
/// every other query in this file binds, and one interpolated string is how
/// the habit erodes. `location` (issue #157) is bound the same way, by
/// name against the already-present `LEFT JOIN locations`, never by
/// resolving to an id first — one fewer query, and nothing to interpolate.
fn cartridge_rows(
    conn: &Connection,
    status: Option<&str>,
    location: Option<&str>,
) -> Result<Vec<CartridgeRow>> {
    // LEFT JOIN, not JOIN: `location_id` is nullable and a cartridge that
    // has never been placed must still appear in the list. The same
    // reasoning as `catalog.rs`'s volume listing.
    const SELECT: &str = "SELECT c.barcode, c.media_type, c.status, COALESCE((SELECT cc.chip_load_count FROM cartridge_contacts cc
                           WHERE cc.cartridge_id = c.id AND cc.chip_load_count IS NOT NULL
                           ORDER BY cc.opened_at DESC, cc.id DESC LIMIT 1),
                          c.total_load_count),
                c.serial_number, c.operator_serial,
                (SELECT v.label FROM cartridge_volumes cv
                 JOIN volumes v ON v.id = cv.volume_id
                 WHERE cv.cartridge_id = c.id AND cv.unmounted_at IS NULL
                 LIMIT 1) as current_vol,
                l.name as location
         FROM cartridges c
         LEFT JOIN locations l ON l.id = c.location_id";
    let sql = match (status, location) {
        (None, None) => format!("{SELECT} ORDER BY c.barcode"),
        (Some(_), None) => format!("{SELECT} WHERE c.status = ?1 ORDER BY c.barcode"),
        (None, Some(_)) => format!("{SELECT} WHERE l.name = ?1 ORDER BY c.barcode"),
        (Some(_), Some(_)) => {
            format!("{SELECT} WHERE c.status = ?1 AND l.name = ?2 ORDER BY c.barcode")
        }
    };
    let mut stmt = conn.prepare(&sql)?;
    let bound: Vec<&dyn rusqlite::types::ToSql> = match (&status, &location) {
        (None, None) => vec![],
        (Some(st), None) => vec![st],
        (None, Some(loc)) => vec![loc],
        (Some(st), Some(loc)) => vec![st, loc],
    };
    let rows = stmt
        .query_map(bound.as_slice(), |row| {
            let serial_number = row.get::<_, Option<String>>(4)?;
            let operator_serial = row.get::<_, Option<String>>(5)?;
            Ok(CartridgeRow {
                barcode: row.get(0)?,
                serial: serial_cell(&serial_number, &operator_serial),
                serial_number,
                operator_serial,
                generation: row.get(1)?,
                status: row.get(2)?,
                loads: row.get::<_, Option<i64>>(3)?,
                volume: row.get::<_, Option<String>>(6)?,
                location: row.get::<_, Option<String>>(7)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Retire a cartridge permanently: the medium must never be written again
/// (ADR-0011, issue #148).
///
/// This is the cartridge-level peer of
/// [`volume_retire`](crate::cli::volume::volume_retire), and ADR-0011 says
/// so explicitly — "it reuses that analysis rather than growing a second
/// one". So the coverage question is answered by
/// [`retire_impacts`](crate::destructive::impacts::retire_impacts), the
/// one derivation `volume retire`, `unit mark-tape-only`, `compact-finish`
/// and ADR-0010's binding already share.
///
/// **Why the bound volumes are retired too.** ADR-0011's justification for
/// putting this at Tier 2 is that retiring a cartridge "removes a physical
/// copy from every coverage count that policy computes". That is only TRUE
/// if the volumes on it stop counting, and every coverage count in this
/// codebase runs through `policy::coverage`, which is a `volumes.status`
/// predicate. Leaving them `sealed` would mean displaying an impact
/// analysis for a loss that never happens, `audit` going on crediting a
/// medium the operator has declared unfit, and a Tier-2 gate that can never
/// fire. The `cartridge_volumes` mounts stay OPEN — the volume is still
/// physically on the cartridge; it is `cartridge mark-erased` that closes
/// them, because that is when the bytes actually go.
///
/// **Both ADR-0008 tiers, in order** (ADR-0012, issue #147 — this command
/// shipped them inverted too).
///
/// The old reading was that retirement is Tier 2 throughout, because
/// ADR-0011 is explicit that retiring a cartridge is "not an erasure" and
/// the data may still be readable. ADR-0012 overruled it: what the tier
/// turns on is not whether the plastic still holds bits, it is whether the
/// CATALOG will still credit a copy afterwards — and this command's own
/// justification is that it "removes a physical copy from every coverage
/// count that policy computes". A cartridge carrying the last eligible copy
/// of a live version therefore hits the absolute floor
/// ([`refuse_last_eligible_copy`]) before any consent is asked, and no flag
/// reaches past it.
///
/// Everything short of that stays Tier 2, and consent is still asked EVERY
/// time — retiring a medium permanently is a declaration worth confirming
/// even when no unit loses coverage by it. `--force`/`--yes` overrides; a
/// non-interactive session with neither refuses rather than hanging.
/// `cartridge unretire` is the way back out of `retired_permanent` — the
/// operator saying they were wrong about the *medium*; `cartridge
/// mark-erased` is the separate, irreversible statement that the bytes are
/// gone (ADR-0011, corrected 2026-09-14; the command landed with #163 after
/// this branch was written, which is why the tier rewrite below still named
/// mark-erased as the only route back).
pub fn cartridge_retire(
    conn: &Connection,
    config: &Config,
    barcode: &str,
    reason: Option<&str>,
    force: bool,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let retire = match crate::destructive::cartridge::plan_retire(conn, barcode, dry_run)? {
        CartridgeRetirePlan::AlreadyRetired { status } => {
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "barcode": barcode, "status": status, "changed": false,
                }));
            } else {
                println!("cartridge \"{barcode}\" is already retired_permanent; nothing to do");
            }
            return Ok(());
        }
        CartridgeRetirePlan::Retire(retire) => *retire,
    };
    let (status, volume_labels) = (&retire.status, &retire.volume_labels);
    let (merged, at_risk) = (&retire.merged, &retire.at_risk);

    let action = &retire.action;

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147). Before
    // consent, and with no `force` in scope to defeat it. Per volume, so
    // the refusal can name the one whose slices have to be copied off.
    if let Err(e) = retire.refuse_tier_three(conn) {
        let reason_text = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(merged),
                    "version_conflicts": retire.conflicts.1,
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason_text,
                }),
                e,
            ));
        } else {
            // Impact analysis only; `main` prints the floor's own text
            // once, on stderr. See `volume_retire`.
            print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
        }
        return Err(e);
    }

    if dry_run {
        // ADR-0012 item 365 (Q21, review 15 G1-4): the below-policy facts
        // the real run asks with, and whether it would ask (always, unless
        // `--force` or `--yes` answers it). After the floor, which the dry
        // run asks as the real run does (r24-delta cartridge-cli-9).
        let below_policy = match retire.tier(conn, config)? {
            Tier::Two { below_policy } => below_policy,
            Tier::One => Vec::new(),
        };
        let would_ask = !(force || assume_yes);
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "barcode": barcode,
                "status": status,
                "volumes_to_retire": volume_labels,
                "affected_units": retire_impacts_json(merged),
                "version_conflicts": retire.conflicts.1,
                "at_risk_units": at_risk,
                "would_ask": would_ask,
                "dry_run": true,
            }));
        } else {
            print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
            for fact in &below_policy {
                println!("  {fact}");
            }
            if would_ask {
                println!("  (the real run asks first: --force or --yes answers it)");
            }
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    // ADR-0008 TIER 2: consent is asked EVERY time, because retiring a
    // cartridge is an irreversible-by-design declaration about a physical
    // medium even when no unit loses coverage by it. What varies is the
    // facts shown — and, per ADR-0004, the facts are shown at exactly this
    // moment.
    let mut facts: Vec<String> = at_risk
        .iter()
        .map(|name| format!("unit \"{name}\" would have ZERO copies remaining after this"))
        .collect();
    match retire.tier(conn, config)? {
        Tier::Two { below_policy } => facts.extend(below_policy),
        Tier::One => {}
    }
    let now = chrono::Utc::now().naive_utc();
    for impact in merged {
        if impact.other_copies != 0 {
            if let Some(line) =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
            {
                facts.push(line);
            }
        }
    }
    for label in volume_labels {
        facts.push(format!(
            "volume \"{label}\" is on this cartridge and will be retired with it"
        ));
    }
    facts.push(format!(
        "cartridge \"{barcode}\" will never be written again; \
         `tapectl cartridge unretire {barcode}` is the way back if this is a mistake"
    ));

    if let Err(e) = crate::cli::consent::confirm(action, &facts, force || assume_yes) {
        let reason_text = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(merged),
                    "version_conflicts": retire.conflicts.1,
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason_text,
                }),
                e,
            ));
        } else {
            // Impact analysis only; see `volume_retire`.
            print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
        }
        return Err(e);
    }

    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that writes the change, as `volume_retire` does
    // (`destructive::cartridge::apply_retire`).
    if let Commit::FloorMoved(e) =
        crate::destructive::cartridge::apply_retire(conn, &retire, reason)?
    {
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "consent": "refused",
                    "reason": e.to_string(),
                }),
                e,
            ));
        }
        return Err(e);
    }

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode,
            "status": "retired_permanent",
            "volumes_retired": volume_labels,
            "affected_units": retire_impacts_json(merged),
            "version_conflicts": retire.conflicts.1,
            "at_risk_units": at_risk,
            "changed": true,
        }));
    } else {
        print_cartridge_retire_impact(barcode, status, volume_labels, merged, at_risk);
        println!("  Cartridge \"{barcode}\" retired permanently.");
        for label in volume_labels {
            println!("  Volume \"{label}\" retired with it.");
        }
        println!("  `tapectl cartridge unretire {barcode}` is the way back if this was a mistake.");
    }
    Ok(())
}

fn print_cartridge_retire_impact(
    barcode: &str,
    status: &str,
    volumes: &[String],
    impacts: &[RetireImpact],
    at_risk: &[String],
) {
    println!("Retiring cartridge \"{barcode}\" permanently");
    println!("  Current status: {status}");
    if volumes.is_empty() {
        println!("  Volumes on it:  none");
    } else {
        println!("  Volumes on it:  {}", volumes.join(", "));
    }
    print_affected_units(
        impacts,
        true,
        "this cartridge holds its LAST eligible copy; retirement is REFUSED",
    );
    if !at_risk.is_empty() {
        println!(
            "\n  WARNING: {} will have ZERO copies after this retirement!",
            crate::render::plural(at_risk.len() as i64, "unit", "units")
        );
    }
}

/// The ADR-0008 Tier-2 consent facts for `cartridge_mark_erased` when the
/// cartridge is not already `pending_erase`.
///
/// Issue #163's merged audit finding: an operator consenting to "mark
/// cartridge X erased" is consenting to "these volumes are recorded as
/// having no bytes" just as much as to the cartridge's own status change,
/// and the facts must say so BY NAME, not just by count -- each line reads
/// true alone (the #91 lesson: `cli::consent::confirm` prints facts as
/// standalone lines).
fn mark_erased_consent_facts(
    barcode: &str,
    status: &str,
    volume_labels: &[String],
    at_risk: &[String],
    below_policy: &[String],
) -> Vec<String> {
    let mut facts = vec![format!(
        "cartridge \"{barcode}\" is in status \"{status}\", not \"pending_erase\" -- \
         marking it erased skips the normal retire-then-erase lifecycle checkpoint"
    )];
    // ADR-0012 item 365 (Q21, review 15 G1-3): what `cartridge retire` and
    // `volume retire` show before they ask, shown here too.
    facts.extend(
        at_risk
            .iter()
            .map(|name| format!("unit \"{name}\" would have ZERO copies remaining after this")),
    );
    facts.extend(below_policy.iter().cloned());
    for label in volume_labels {
        facts.push(format!(
            "volume \"{label}\" is mounted on cartridge \"{barcode}\" and will be recorded \
             as erased -- its bytes declared gone"
        ));
    }
    facts
}

/// The impact analysis `cartridge_mark_erased` prints for a dry run or a
/// Tier-3 refusal -- the `print_cartridge_retire_impact` pattern, adapted to
/// "marking erased" rather than "retiring" (issue #289).
fn print_mark_erased_impact(
    barcode: &str,
    status: &str,
    volumes: &[String],
    impacts: &[RetireImpact],
    at_risk: &[String],
) {
    println!("Marking cartridge \"{barcode}\" erased");
    println!("  Current status: {status}");
    if volumes.is_empty() {
        println!("  Volumes on it:  none");
    } else {
        println!("  Volumes on it:  {}", volumes.join(", "));
    }
    print_affected_units(
        impacts,
        true,
        "this cartridge holds its LAST eligible copy; marking it erased is REFUSED",
    );
    if !at_risk.is_empty() {
        println!(
            "\n  WARNING: {} will have ZERO copies after this!",
            crate::render::plural(at_risk.len() as i64, "unit", "units")
        );
    }
}

/// Mark a cartridge as erased (available for reuse), moving any
/// currently-mounted volume to `erased`.
///
/// **ADR-0008 Tier 3 runs FIRST, unconditionally, before any Tier-2
/// consent** (issue #289 — this command shipped without it, the fourth
/// case of the inversion ADR-0012 named three of). Marking a cartridge
/// erased writes every mounted volume `status='erased'`, which is exactly
/// as capable of taking a unit's last live copy to zero as `volume retire`
/// or `cartridge retire` retiring it — so it goes through the same
/// absolute floor
/// ([`retire_impacts`](crate::destructive::impacts::retire_impacts) →
/// [`refuse_last_eligible_copy`]),
/// per mounted volume, with no `force`/`--yes` parameter able to reach
/// past it, exactly as those two commands enforce it.
///
/// **This floor is a structural no-op on the ORDINARY `pending_erase`
/// lifecycle**, not merely scoped away from it: by the time `mark-erased`
/// runs at the end of retire → erase in the drive → mark-erased, the volume was
/// already moved to `'retired'` by `volume retire` (which ran this same
/// floor itself before that transition). `holds_sealed_bytes` — the
/// predicate [`crate::policy::coverage::versions_at_stake`] joins the
/// subject volume through — excludes `retired`/`missing`/`erased`, so
/// `retire_impacts` returns no `at_stake` rows for it and the floor loop
/// falls straight through without refusing anything. It only ever fires
/// for the shape issue #289 exists to close: a cartridge whose mounted
/// volume is still `sealed` and never went through `volume retire` at all.
///
/// Enforces the physical-reuse lifecycle (ADR-0008 Tier 2): the cartridge
/// should be in `pending_erase` — the state `volume compact-finish` (and
/// the write path generally) leaves it in once its data has actually been
/// superseded and the physical tape is meant to be erased (in the drive) next.
/// Marking a cartridge erased from any OTHER status skips that checkpoint
/// and needs consent (`--force`, the global `--yes`, or an interactive
/// confirmation; a non-interactive session with neither refuses rather
/// than assuming consent — see `cli::consent`). `--dry-run` reports what
/// would happen and changes nothing.
///
/// Note: `cartridges.status` has no `'erased'` value in its CHECK
/// constraint (`available|in_use|pending_erase|retired_permanent` since
/// migration 012 — ADR-0011 took `offsite` out, because a cartridge's
/// place is a location) — only `volumes.status` does. So this command's
/// own namesake mutation is the cartridge moving to `'available'` (freed
/// for reuse); it is the volume(s) that were mounted on it that move to
/// `'erased'`.
///
/// `cartridge unretire` — not this command — is the way out of
/// `retired_permanent` (ADR-0011, corrected 2026-09-14): the operator
/// saying they were wrong about the medium being unfit. The lifecycle
/// diagram in that correction draws NO edge from `retired_permanent`
/// through `mark-erased` at all, so this command REFUSES a
/// `retired_permanent` cartridge outright, before the consent branch
/// below and with no `force`/`--yes` parameter reaching it — structurally
/// like `binding::refuse_retired` on the write path (issue #207). Writing
/// `status = 'available'` here, even under consent, would silently reverse
/// the operator's "never write this medium again" declaration; no amount
/// of consent makes a medium declared permanently unfit fit again.
///
/// Issue #163 audit finding: the ADR-0008 Tier-2 consent facts named only
/// the cartridge's status, never the volumes about to be recorded erased —
/// an operator consenting to "the bytes are gone" could not read which
/// tapes that was about. [`mark_erased_consent_facts`] fixes that, split
/// out so the exact wording is assertable without stdout capture (the
/// `destructive::retire_refusal_json` pattern).
pub fn cartridge_mark_erased(
    conn: &Connection,
    config: &Config,
    barcode: &str,
    force: bool,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let erase = crate::destructive::cartridge::plan_mark_erased(conn, barcode, dry_run)?;
    let (status, volume_labels) = (&erase.status, &erase.volume_labels);
    let (merged, at_risk) = (&erase.merged, &erase.at_risk);

    // ADR-0012 item 365 (Q21, review 15 G1-3, G1-4): the tier, with the
    // below-policy facts, read once for the dry run and the consent alike.
    let tier = erase.tier(conn, config)?;
    let action = &erase.action;

    // ADR-0008 TIER 3, the absolute floor (ADR-0012, issue #147; a FOURTH
    // caller found later, issue #289 -- #147's own sweep named only `volume
    // retire`, `cartridge retire` and `volume compact-finish`). Before ANY
    // Tier-2 consent, unconditionally -- for every mounted volume, on every
    // path, not only the non-`pending_erase` branch below -- and with no
    // `force`/`assume_yes` in scope to defeat it (see
    // `refuse_last_eligible_copy`'s doc comment).
    //
    // On the ORDINARY lifecycle this is a structural no-op: `volume retire`
    // already ran this same floor and, on success, left the volume
    // `'retired'`; `holds_sealed_bytes` (which `versions_at_stake` joins the
    // subject volume through) excludes `retired`/`missing`/`erased`, so
    // `retire_impacts` returns no `at_stake` rows for an already-retired
    // volume and this loop falls straight through. It only ever fires for
    // the shape this issue exists to close: a cartridge whose mounted
    // volume is still `sealed` (never went through `volume retire`) and
    // `mark-erased` is asked to erase it directly, `--force`/`--yes` and
    // all.
    if let Err(e) = erase.refuse_tier_three(conn) {
        let reason = e.to_string();
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode,
                    "status": status,
                    "affected_units": retire_impacts_json(merged),
                    "version_conflicts": erase.conflicts.1,
                    "at_risk_units": at_risk,
                    "consent": "refused",
                    "reason": reason,
                }),
                e,
            ));
        } else {
            // Impact analysis only; `main` prints the floor's own text
            // once, on stderr. See `cartridge_retire`.
            print_mark_erased_impact(barcode, status, volume_labels, merged, at_risk);
        }
        return Err(e);
    }

    // --dry-run: after the floor, which the dry run asks as the real run
    // does (review 15 r25, as `volume retire` and `cartridge retire` since
    // r24-delta cartridge-cli-9): a mark-erased the floor refuses is refused
    // here too, never one that "would ask".
    if dry_run {
        let below_policy: &[String] = match &tier {
            Tier::Two { below_policy } => below_policy,
            Tier::One => &[],
        };
        let would_ask = matches!(tier, Tier::Two { .. }) && !(force || assume_yes);
        if json_output {
            let mut obj = serde_json::json!({
                "barcode": barcode,
                "status": status,
                "volumes_to_erase": volume_labels,
                "affected_units": retire_impacts_json(merged),
                "version_conflicts": erase.conflicts.1,
                "at_risk_units": at_risk,
                "would_ask": would_ask,
            });
            obj["dry_run"] = serde_json::json!(true);
            crate::render::print_json(&obj);
        } else {
            println!("would mark cartridge \"{barcode}\" erased (currently: {status})");
            for label in volume_labels {
                println!("  would move volume \"{label}\" to \"erased\"");
            }
            print_mark_erased_impact(barcode, status, volume_labels, merged, at_risk);
            for fact in below_policy {
                println!("  {fact}");
            }
            if would_ask {
                println!("  (the real run asks first: --force or --yes answers it)");
            }
            println!("DRY RUN — no changes made.");
        }
        return Ok(());
    }

    // ADR-0008 Tier 2: the normal path (cartridge already pending_erase)
    // needs no consent at all -- it's the expected end of the retire ->
    // erase -> mark-erased lifecycle. Any OTHER status is a
    // precondition violation and needs an explicit override.
    if let Tier::Two { below_policy } = &tier {
        let facts =
            mark_erased_consent_facts(barcode, status, volume_labels, at_risk, below_policy);
        if let Err(e) = crate::cli::consent::confirm(action, &facts, force || assume_yes) {
            let reason = e.to_string();
            if json_output {
                return Err(TapectlError::with_json(
                    serde_json::json!({
                        "barcode": barcode, "status": status,
                        "version_conflicts": erase.conflicts.1,
                        "consent": "refused", "reason": reason,
                    }),
                    e,
                ));
            }
            return Err(e);
        }
    }

    // A-2 (#613): the floor read again, per volume, inside the IMMEDIATE
    // transaction that records the erase, as `volume_retire` does
    // (`destructive::cartridge::apply_mark_erased`).
    if let Commit::FloorMoved(e) = crate::destructive::cartridge::apply_mark_erased(conn, &erase)? {
        if json_output {
            return Err(TapectlError::with_json(
                serde_json::json!({
                    "barcode": barcode, "status": status,
                    "consent": "refused", "reason": e.to_string(),
                }),
                e,
            ));
        }
        return Err(e);
    }

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode, "status": "available", "volumes_erased": volume_labels,
            "version_conflicts": erase.conflicts.1,
        }));
    } else {
        println!("cartridge \"{barcode}\" marked as erased (available for reuse)");
        for label in volume_labels {
            println!("  volume \"{label}\" marked erased");
        }
    }
    Ok(())
}

/// Reverse a `cartridge retire` (issue #163 / ADR-0012's consequences
/// bullet).
///
/// Tier 1 under ADR-0008: a correction of a claim about the *medium*, not
/// a destructive act — no prompt, no `--force`, no `--yes`. Refuses when
/// the cartridge is not `retired_permanent`, naming its actual status.
///
/// The prior status of the cartridge, and of each volume retired with it,
/// is recovered from the `events` audit trail rather than a new column:
/// `cartridge_retire` already logs each change (`action = "retired"`,
/// `field = "status"`, `old_value` = the status just before), so the most
/// recent such event per entity IS the fact this command needs.
/// `ORDER BY id DESC` — not `timestamp`, which is only second-resolution —
/// makes "most recent" exact even when two events land in the same
/// second. Read per entity, independently: a volume that was already
/// `retired` (via `volume retire`) before the cartridge retirement has its
/// own `retired -> retired` event and is correctly restored to `retired`,
/// not resurrected into something it never was.
///
/// If an entity's own retirement event is missing (a catalog rebuilt from
/// tape mints no `events` history), that entity's status is NOT guessed:
/// the cartridge falls back to `available` — its ordinary pre-retirement
/// state — and a volume with no recoverable event is left exactly as it
/// is, `retired`. Both cases are named in the output; an honest partial
/// restore beats a guessed one.
///
/// `cartridge mark-erased` is untouched by this command and remains the
/// separate, irreversible statement that the bytes are gone (ADR-0011,
/// corrected 2026-09-14).
///
/// Issue #250: migration 017 retired `'quarantined'` from `volumes.status`'s
/// CHECK, not merely deprecated it, but this command's recovery of
/// `events.old_value` predates that migration and can legally hold exactly
/// that value (`cartridge_retire`'s own logging loop records `old_value =
/// prior` for every mounted volume with no filter, and a quarantined volume
/// on a cartridge being retired is a deliberately permitted path). Writing
/// it straight back trips the new CHECK -- the identical defect 017's own
/// header describes fixing in its migrating subquery.
/// `destructive::cartridge::plan_volume_unretire` checks the SAME legal set 017's CHECK enforces before ever writing to
/// `status` -- in Rust rather than a SQL filter on the primary query, so a
/// legacy `'quarantined'` value can be told apart from a missing event and
/// from an unrecognized one, rather than all three collapsing into "no
/// legal value found" -- so that failure is unreachable by construction,
/// and maps a recovered `'quarantined'` onto 017's own translation instead
/// of dropping it: `observed_condition = 'quarantined'` (the column that
/// now owns the fact) plus `status` recovered from the events row that
/// recorded the transition INTO quarantine (that lookup IS a SQL-filtered
/// subquery, 017-style, since it only ever needs the legal/illegal
/// distinction), or -- when no such row exists -- 017's own documented
/// fallback, `'initialized'`.
pub fn cartridge_unretire(conn: &Connection, barcode: &str, globals: Globals) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let unretire = crate::destructive::cartridge::plan_unretire(conn, barcode, dry_run)?;
    let (status, restored_cartridge_status, cartridge_event_found) = (
        &unretire.status,
        &unretire.restored_cartridge_status,
        unretire.cartridge_event_found,
    );
    let (volumes_restored, volumes_not_restored, volumes_quarantine_recovered) = (
        &unretire.volumes_restored,
        &unretire.volumes_not_restored,
        &unretire.volumes_quarantine_recovered,
    );

    if dry_run {
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "barcode": barcode,
                "status": status,
                "restored_status": restored_cartridge_status,
                "cartridge_event_found": cartridge_event_found,
                "volumes_restored": volumes_restored,
                "volumes_not_restored": volumes_not_restored,
                "volumes_quarantine_recovered": volumes_quarantine_recovered,
                "dry_run": true,
            }));
        } else {
            println!("cartridge \"{barcode}\" would be unretired");
            println!("  status: retired_permanent -> {restored_cartridge_status}");
            if !cartridge_event_found {
                println!(
                    "  (no retirement event found -- falling back to \"available\" rather \
                     than a guessed status)"
                );
            }
            for (label, prior) in volumes_restored {
                if volumes_quarantine_recovered.contains(label) {
                    println!(
                        "  volume \"{label}\" would be restored to \"{prior}\"; its \
                         quarantine survived only in the retirement event (migration 017 \
                         predates it) and would be recovered as observed_condition = quarantined"
                    );
                } else {
                    println!("  volume \"{label}\" would be restored to \"{prior}\"");
                }
            }
            for label in volumes_not_restored {
                println!(
                    "  volume \"{label}\" would be LEFT AS \"retired\" -- no retirement \
                     event found to recover its prior status"
                );
            }
            println!("\n  DRY RUN — no changes made.");
        }
        return Ok(());
    }

    crate::destructive::cartridge::apply_unretire(conn, &unretire)?;

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "barcode": barcode,
            "status": restored_cartridge_status,
            "cartridge_event_found": cartridge_event_found,
            "volumes_restored": volumes_restored,
            "volumes_not_restored": volumes_not_restored,
            "volumes_quarantine_recovered": volumes_quarantine_recovered,
            "changed": true,
        }));
    } else {
        println!(
            "cartridge \"{barcode}\" unretired: retired_permanent -> {restored_cartridge_status}"
        );
        if !cartridge_event_found {
            println!(
                "  no retirement event found for this cartridge -- restored to \"available\" \
                 rather than a guessed status"
            );
        }
        for (label, prior) in volumes_restored {
            if volumes_quarantine_recovered.contains(label) {
                println!(
                    "  volume \"{label}\" restored to \"{prior}\"; its quarantine survived \
                     only in the retirement event (migration 017 predates it) and is now \
                     recorded as observed_condition = quarantined"
                );
            } else {
                println!("  volume \"{label}\" restored to \"{prior}\"");
            }
        }
        for label in volumes_not_restored {
            println!(
                "  volume \"{label}\" left as \"retired\" -- no retirement event found to \
                 recover its prior status"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #307: an unmounted volume shows WHEN, not just the word; the
    /// positive control is a still-mounted one, which reads `current`.
    #[test]
    fn volume_history_shows_both_mount_dates() {
        let lines = volume_history_lines(&[
            (
                "L6-0002".to_string(),
                "2026-09-20 10:00:00".to_string(),
                None,
            ),
            (
                "L6-0001".to_string(),
                "2026-09-01 10:00:00".to_string(),
                Some("2026-09-20 09:59:00".to_string()),
            ),
        ]);
        assert_eq!(
            lines,
            vec![
                "    L6-0002 (current, mounted 2026-09-20 10:00 UTC)".to_string(),
                "    L6-0001 (mounted 2026-09-01 10:00 UTC, unmounted 2026-09-20 09:59 UTC)"
                    .to_string(),
            ]
        );
    }

    /// Issue #307: `last_use` is printed as what it is — the last bind —
    /// beside the last contact of any kind, and absence is named.
    #[test]
    fn info_names_the_last_bind_and_the_last_contact() {
        let contact = crate::tape::cartridge_health::LastContact {
            at: "2026-10-01 08:00:00".into(),
            operation: "volume verify".into(),
            outcome: Some("ok".into()),
        };
        assert_eq!(
            contact_lines(Some("2026-04-01 00:00:00"), Some(&contact)),
            vec![
                "  Last bind:    2026-04-01 00:00 UTC".to_string(),
                "  Last contact: 2026-10-01 08:00 UTC (volume verify, ok)".to_string(),
            ]
        );
        assert_eq!(
            contact_lines(None, None),
            vec![
                "  Last bind:    never".to_string(),
                "  Last contact: none recorded".to_string(),
            ]
        );
    }

    /// Issue #184: the table (and `cartridge info`'s plain-text render,
    /// which calls this same helper) must not tell a genuinely never-observed
    /// load count apart from zero by rendering it blank -- that reads as "0
    /// but the column was empty", indistinguishable at a glance from an
    /// actual 0. Spelling it out as "unknown" is the one spelling used on
    /// both surfaces.
    #[test]
    fn display_opt_i64_renders_none_as_unknown_not_zero_or_blank() {
        assert_eq!(display_opt_i64(&Some(5)), "5");
        assert_eq!(display_opt_i64(&None), "unknown");
    }

    /// `cartridge list --json` shape (issue: C2 row-listing drift).
    /// `media_type`/`loads`/`volume` are additive since CTO decision
    /// 2026-09-11 (architecture review C2 follow-up, C2b); `location` is
    /// additive since ADR-0011, which made a cartridge's place a location
    /// rather than a status and gave `cartridges.location_id` its first
    /// reader.
    #[test]
    fn pin_cartridge_rows_json_shape() {
        let rows = vec![
            CartridgeRow {
                barcode: "A001L6".to_string(),
                serial: serial_cell(&Some("EW7VWMVKF6".to_string()), &None),
                serial_number: Some("EW7VWMVKF6".to_string()),
                operator_serial: None,
                generation: "LTO-6".to_string(),
                status: "available".to_string(),
                loads: Some(12),
                volume: Some("L6-0001".to_string()),
                location: Some("home-rack".to_string()),
            },
            CartridgeRow {
                barcode: "A002L6".to_string(),
                serial: serial_cell(&None, &Some("EWCLAIM01".to_string())),
                serial_number: None,
                operator_serial: Some("EWCLAIM01".to_string()),
                generation: "LTO-6".to_string(),
                status: "retired_permanent".to_string(),
                loads: None,
                volume: None,
                location: None,
            },
        ];
        let value = cartridge_rows_to_json(&rows);
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"barcode":"A001L6","generation":"LTO-6","loads":12,"location":"home-rack","operator_serial":null,"serial_number":"EW7VWMVKF6","status":"available","volume":"L6-0001"},{"barcode":"A002L6","generation":"LTO-6","loads":null,"location":null,"operator_serial":"EWCLAIM01","serial_number":null,"status":"retired_permanent","volume":null}]"#
        );
    }

    /// ADR-0012 item 208: the column is the cartridge's generation, headed
    /// so, never "Type".
    #[test]
    fn cartridge_list_heads_the_generation_column_generation() {
        let rows = vec![CartridgeRow {
            barcode: "A001L6".to_string(),
            serial: serial_cell(&None, &None),
            serial_number: None,
            operator_serial: None,
            generation: "LTO-6".to_string(),
            status: "available".to_string(),
            loads: None,
            volume: None,
            location: None,
        }];
        let table = crate::render::tabled_table(&rows, None);
        let header = table.lines().next().unwrap();
        assert!(header.starts_with("Barcode"), "{table}");
        assert!(!table.contains('|'), "{table}");
        assert!(header.contains("Generation"), "{table}");
        assert!(!header.contains("Type"), "{table}");
    }

    /// #516: the list shows each cartridge's identity, its chip serial, and
    /// says when the only serial is the operator's claim. Through the real
    /// query, so the column is wired, not only rendered.
    #[test]
    fn cartridge_list_shows_the_chip_serial_or_the_claim() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number)
                 VALUES ('L6-0001', 'LTO-6', 2500000000000, 'EW6XY4HGNV');
             INSERT INTO cartridges (barcode, media_type, nominal_capacity, operator_serial)
                 VALUES ('L6-0002', 'LTO-6', 2500000000000, 'EW81WMR8VC');
             INSERT INTO cartridges (barcode, media_type, nominal_capacity)
                 VALUES ('L6-0003', 'LTO-6', 2500000000000);",
        )
        .unwrap();
        let rows = cartridge_rows(&conn, None, None).unwrap();
        let cells: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.barcode.as_str(), r.serial.as_str()))
            .collect();
        assert_eq!(
            cells,
            [
                ("L6-0001", "EW6XY4HGNV"),
                ("L6-0002", "EW81WMR8VC (claimed)"),
                ("L6-0003", "(none)"),
            ]
        );
        let table = crate::render::tabled_table(&rows, None);
        let header = table.lines().next().unwrap();
        assert!(header.starts_with("Barcode   Serial"), "{table}");
        assert!(table.contains("EW6XY4HGNV"), "{table}");
        let json = cartridge_rows_to_json(&rows);
        assert_eq!(json[0]["serial_number"], "EW6XY4HGNV");
        assert!(json[0]["operator_serial"].is_null());
        assert_eq!(json[1]["operator_serial"], "EW81WMR8VC");
        assert!(json[0].get("serial").is_none(), "the cell is table-only");
    }

    /// ADR-0012 item 208: every `<CARTRIDGE>` argument takes the chip serial
    /// as well as the barcode.
    #[test]
    fn a_cartridge_argument_is_its_barcode_or_its_chip_serial() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number)
             VALUES ('L6-0001', 'LTO-6', 2500000000000, 'EW7VWMVKF6')",
            [],
        )
        .unwrap();
        assert_eq!(named(&conn, "EW7VWMVKF6").unwrap(), "L6-0001");
        assert_eq!(named(&conn, "L6-0001").unwrap(), "L6-0001");
        // Nothing has it: as typed, trimmed, for the command's own "not found".
        assert_eq!(named(&conn, " NOPE ").unwrap(), "NOPE");
        // Through a command: `cartridge relabel <serial> NEW` relabels it.
        let config = crate::config::Config::default();
        run(
            &conn,
            &config,
            &CartridgeCommands::Relabel {
                barcode: "EW7VWMVKF6".to_string(),
                new_barcode: "STICKER1".to_string(),
            },
            Globals::default(),
        )
        .unwrap();
        let barcode: String = conn
            .query_row(
                "SELECT barcode FROM cartridges WHERE serial_number = 'EW7VWMVKF6'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(barcode, "STICKER1");
    }

    fn seed() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        // Real statuses from the 001 CHECK constraint — an invented one is
        // rejected outright, which is the schema doing its job.
        for (bc, st) in [
            ("A001L6", "available"),
            ("A002L6", "retired_permanent"),
            ("A003L6", "available"),
        ] {
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, status, nominal_capacity)
                 VALUES (?1, 'LTO-6', ?2, 2500000000000)",
                rusqlite::params![bc, st],
            )
            .unwrap();
        }
        conn
    }

    /// Issue #110 item 2: the status filter is a bound parameter now. This
    /// proves it still FILTERS — a binding mistake that silently returned
    /// everything would look fine to a smoke test that only checked the
    /// command exits 0.
    #[test]
    fn status_filter_is_applied_and_bound() {
        let conn = seed();
        let rows = cartridge_rows(&conn, Some("available"), None).unwrap();
        assert_eq!(rows.len(), 2, "only the two available cartridges");
        assert!(rows.iter().all(|r| r.status == "available"));
    }

    /// Item 358 Q90: a filtered list that matches nothing does not claim
    /// that no cartridge is registered.
    #[test]
    fn an_empty_filtered_list_says_none_matched() {
        assert_eq!(no_cartridges_text(None, None), "no cartridges registered");
        assert_eq!(
            no_cartridges_text(Some("pending_erase"), None),
            "no cartridges match (status pending_erase)"
        );
        assert_eq!(
            no_cartridges_text(Some("available"), Some("vault")),
            "no cartridges match (status available, location vault)"
        );
    }

    /// A typo, or `offsite` (ADR-0011: a place, not a status), is a plain usage
    /// error naming the accepted set, not a silent empty list.
    #[test]
    fn list_status_typo_is_a_usage_error_naming_accepted_values() {
        let conn = seed();
        for bad in ["avilable", "offsite"] {
            let err = run(
                &conn,
                &crate::config::Config::default(),
                &CartridgeCommands::List {
                    status: Some(bad.to_string()),
                    location: None,
                },
                Globals::default(),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(bad), "{msg}");
            assert!(msg.contains("available"), "{msg}");
            assert!(msg.contains("retired_permanent"), "{msg}");
        }
    }

    /// ADR-0011: `cartridges.location_id` finally has a reader. The LEFT
    /// JOIN matters — a cartridge that has never been placed must still be
    /// listed, not silently dropped, which is exactly what an inner join
    /// would do to every cartridge in a fresh catalog.
    #[test]
    fn list_shows_the_location_and_keeps_unplaced_cartridges() {
        let conn = seed();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home-rack', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE cartridges SET location_id = (SELECT id FROM locations WHERE name = 'home-rack')
             WHERE barcode = 'A001L6'",
            [],
        )
        .unwrap();

        let rows = cartridge_rows(&conn, None, None).unwrap();
        assert_eq!(rows.len(), 3, "an unplaced cartridge must not vanish");
        let placed = rows.iter().find(|r| r.barcode == "A001L6").unwrap();
        assert_eq!(placed.location.as_deref(), Some("home-rack"));
        let unplaced = rows.iter().find(|r| r.barcode == "A002L6").unwrap();
        assert_eq!(unplaced.location, None);
    }

    #[test]
    fn no_filter_lists_everything() {
        let conn = seed();
        assert_eq!(cartridge_rows(&conn, None, None).unwrap().len(), 3);
    }

    /// A value containing a quote must be treated as data, not SQL. Under the
    /// old interpolation this string would have produced a syntax error or
    /// worse; bound, it simply matches nothing.
    #[test]
    fn a_quote_in_the_status_is_data_not_sql() {
        let conn = seed();
        let rows = cartridge_rows(&conn, Some("available' OR '1'='1"), None).unwrap();
        assert!(
            rows.is_empty(),
            "a quoted payload must match no rows, not inject (got {} rows)",
            rows.len()
        );
    }

    // ---- issue #157: `cartridge list --location` ----------------------

    /// The sibling of `--status` (issue #157's cheap half). Filters to
    /// exactly the cartridges parked at the named location.
    #[test]
    fn location_filter_is_applied_and_bound() {
        let conn = seed();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home-rack', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE cartridges SET location_id = (SELECT id FROM locations WHERE name = 'home-rack')
             WHERE barcode IN ('A001L6', 'A002L6')",
            [],
        )
        .unwrap();

        let rows = cartridge_rows(&conn, None, Some("home-rack")).unwrap();
        assert_eq!(rows.len(), 2, "only the two cartridges parked there");
        assert!(rows
            .iter()
            .all(|r| r.location.as_deref() == Some("home-rack")));
    }

    /// `--location` and `--status` combine (AND), matching how the two
    /// filters are meant to be used together.
    #[test]
    fn location_and_status_filters_combine() {
        let conn = seed();
        conn.execute(
            "INSERT INTO locations (name, kind) VALUES ('home-rack', 'shelf')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE cartridges SET location_id = (SELECT id FROM locations WHERE name = 'home-rack')
             WHERE barcode IN ('A001L6', 'A002L6')",
            [],
        )
        .unwrap();

        let rows = cartridge_rows(&conn, Some("retired_permanent"), Some("home-rack")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].barcode, "A002L6");
    }

    /// Issue #110's precedent, restated for the new filter: a quoted
    /// injection payload must be treated as data and match no rows, never
    /// interpolated into the query.
    #[test]
    fn a_quote_in_the_location_is_data_not_sql() {
        let conn = seed();
        let rows = cartridge_rows(&conn, None, Some("home-rack' OR '1'='1")).unwrap();
        assert!(
            rows.is_empty(),
            "a quoted payload must match no rows, not inject (got {} rows)",
            rows.len()
        );
    }

    /// An unknown location name is simply a filter that matches nothing —
    /// `cartridge_rows` itself (below the `run()`-level usage-error guard
    /// issue #171 added for `--status`) still has no equivalent "location
    /// not found" error path, and none is wanted: locations are not a
    /// closed set the way `cartridges.status` is.
    #[test]
    fn an_unknown_location_filter_matches_nothing() {
        let conn = seed();
        let rows = cartridge_rows(&conn, None, Some("nowhere")).unwrap();
        assert!(rows.is_empty());
    }

    // ---- ADR-0010: `cartridge register` ----

    fn register(
        conn: &Connection,
        barcode: &str,
        generation: &str,
        capacity: Option<&str>,
        serial: Option<&str>,
    ) -> Result<()> {
        run(
            conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Register {
                barcode: barcode.to_string(),
                generation: generation.to_string(),
                capacity: capacity.map(str::to_string),
                serial: serial.map(str::to_string),
                notes: None,
            },
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
    }

    /// `(media_type, nominal_capacity, serial_number, operator_serial)`.
    /// The last two are DIFFERENT columns since migration 016 (ADR-0012
    /// amendment, 2026-09-16; issue #197): `serial_number` is chip-confirmed
    /// only, `operator_serial` is `cartridge register --serial`'s claim.
    fn stored_row(
        conn: &Connection,
        barcode: &str,
    ) -> (String, i64, Option<String>, Option<String>) {
        conn.query_row(
            "SELECT media_type, nominal_capacity, serial_number, operator_serial
             FROM cartridges WHERE barcode = ?1",
            rusqlite::params![barcode],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    #[test]
    fn register_stores_the_canonical_generation_spelling() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "lto6", None, None).unwrap();
        let (media_type, ..) = stored_row(&conn, "B001");
        assert_eq!(media_type, "LTO-6");
    }

    #[test]
    fn register_rejects_an_unrecognised_generation() {
        let conn = crate::db::open_memory().unwrap();
        let err = register(&conn, "B001", "not-a-generation", None, None).unwrap_err();
        assert!(err.to_string().contains("not-a-generation"));
    }

    #[test]
    fn register_without_capacity_defaults_from_the_generation_table() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let (_, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(
            cap,
            crate::media::Generation::Lto6.native_capacity_bytes() as i64
        );
    }

    #[test]
    fn register_with_explicit_capacity_overrides_the_table() {
        let conn = crate::db::open_memory().unwrap();
        // A declared 40 TB LTO-10 cartridge (ADR-0010 explicitly calls this
        // out: a single generation figure cannot express both LTO-10
        // capacities, so the operator states it here). Decimal (ADR-0012,
        // issue #168): "40000G" means 40000 * 10^9 = the marketed 40 TB,
        // not the binary parser's ~43.95 TB.
        register(&conn, "B001", "LTO-10", Some("40000G"), None).unwrap();
        let (_, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(cap, 40_000_000_000_000);
    }

    /// Issue #168: `--capacity` is decimal, the same unit the omitted-
    /// capacity default reads from the generation table — so a declared
    /// figure and the table's own figure must agree exactly for the
    /// generation they both describe.
    #[test]
    fn register_with_explicit_capacity_matches_the_generation_tables_decimal_unit() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", Some("2.5T"), None).unwrap();
        let (_, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(cap, 2_500_000_000_000);
        assert_eq!(
            cap,
            crate::media::Generation::Lto6.native_capacity_bytes() as i64
        );
    }

    /// ADR-0012 amendment, 2026-09-16 (issue #197): `--serial` is an
    /// unconfirmed operator CLAIM, so it lands in `operator_serial` — and
    /// `serial_number`, the chip-confirmed identity, must stay `NULL`. That
    /// second assertion is the whole point of the fix: before #197,
    /// `register --serial` wrote the SAME column a real MAM read writes.
    #[test]
    fn register_persists_an_explicit_serial_as_the_operators_claim() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, Some("EW7VWMVKF6")).unwrap();
        let (_, _, serial_number, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(operator_serial.as_deref(), Some("EW7VWMVKF6"));
        assert_eq!(
            serial_number, None,
            "register --serial must never write the chip-confirmed column"
        );
    }

    #[test]
    fn register_without_serial_leaves_both_columns_null() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let (_, _, serial_number, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(serial_number, None);
        assert_eq!(operator_serial, None);
    }

    /// Issue #184: a hand-registered cartridge has never had its MAM load
    /// count read, so the column must land NULL (unknown) rather than the
    /// schema's unused `DEFAULT 0` -- otherwise `bind_cartridge`'s
    /// `COALESCE(mam.load_count, total_load_count)` would make that false
    /// zero permanent the first time this cartridge is bound on a drive
    /// that reports no load count.
    #[test]
    fn register_leaves_the_load_count_null() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let loads: Option<i64> = conn
            .query_row(
                "SELECT total_load_count FROM cartridges WHERE barcode = 'B001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(loads, None);
    }

    // ---- #160: named refusals on the UNIQUE columns, and trimming --------

    #[test]
    fn register_onto_a_taken_barcode_is_refused_by_name() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let err = register(&conn, "B001", "LTO-6", None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("B001"), "got: {msg}");
        assert!(msg.contains("already exists"), "got: {msg}");
        assert!(
            !msg.to_lowercase().contains("constraint"),
            "must be a named refusal, not a raw SQLite error: {msg}"
        );
    }

    /// ADR-0012 amendment, 2026-09-16 (issue #197), migration 016's own
    /// header: `operator_serial` carries NO uniqueness check, deliberately
    /// -- two operators typing the same wrong serial for two different
    /// cartridges is a duplicate, UNCONFIRMED claim, not a schema violation.
    /// A pre-check refusal here would be a UNIQUE constraint by another
    /// name, which is exactly what the ruling declines to add.
    #[test]
    fn register_allows_a_duplicate_operator_serial_claim() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, Some("SER-1")).unwrap();
        register(&conn, "B002", "LTO-6", None, Some("SER-1"))
            .expect("two unconfirmed claims of the same serial must not be refused");
        let (_, _, _, op1) = stored_row(&conn, "B001");
        let (_, _, _, op2) = stored_row(&conn, "B002");
        assert_eq!(op1.as_deref(), Some("SER-1"));
        assert_eq!(op2.as_deref(), Some("SER-1"));
    }

    /// ...but typing a serial that is already another row's CHIP-CONFIRMED
    /// `serial_number` is still refused by name: a real MAM read cannot
    /// report two different cartridges' identity, so this is almost
    /// certainly a typo, and the register-time check catches it.
    #[test]
    fn register_onto_a_chip_confirmed_serial_is_refused_by_name() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        conn.execute(
            "UPDATE cartridges SET serial_number = 'SER-1' WHERE barcode = 'B001'",
            [],
        )
        .unwrap();

        let err = register(&conn, "B002", "LTO-6", None, Some("SER-1")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("SER-1"), "got: {msg}");
        assert!(msg.contains("CHIP-CONFIRMED"), "got: {msg}");
        assert!(msg.contains("B001"), "got: {msg}");
        assert!(
            !msg.to_lowercase().contains("constraint"),
            "must be a named refusal, not a raw SQLite error: {msg}"
        );
    }

    /// MAM serials are trimmed at parse (src/tape/mam.rs); this flag is
    /// typed by a human and used to be stored raw, so a trailing space
    /// produced a second row the unique index could not catch and that
    /// would never match the medium.
    #[test]
    fn register_trims_barcode_and_serial() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "  B001  ", "LTO-6", None, Some("  SER-1  ")).unwrap();
        let (_, _, _, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(
            operator_serial.as_deref(),
            Some("SER-1"),
            "both the barcode lookup and the stored serial must be trimmed"
        );
    }

    /// A-4 (#613): a trigger in the test catalog that refuses every audit
    /// row, so a change written apart from its row shows.
    fn refuse_audit_rows(conn: &Connection) {
        conn.execute_batch(
            "CREATE TEMP TRIGGER refuse_the_audit_row BEFORE INSERT ON main.events
             BEGIN SELECT RAISE(ABORT, 'the audit row cannot be written'); END;",
        )
        .unwrap();
    }

    fn allow_audit_rows(conn: &Connection) {
        conn.execute_batch("DROP TRIGGER temp.refuse_the_audit_row")
            .unwrap();
    }

    fn rows_with_barcode(conn: &Connection, barcode: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM cartridges WHERE barcode = ?1",
            [barcode],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A-4 (#613): `cartridge add` writes the row and its audit row in one
    /// transaction: with the audit row refused, no cartridge is recorded.
    #[test]
    fn add_is_rolled_back_when_its_audit_row_fails() {
        let conn = crate::db::open_memory().unwrap();
        refuse_audit_rows(&conn);
        let err = register(&conn, "A4-001", "LTO-6", None, None).expect_err("refused");
        assert!(err.to_string().contains("cannot be written"), "{err}");
        assert_eq!(rows_with_barcode(&conn, "A4-001"), 0);
        allow_audit_rows(&conn);
        register(&conn, "A4-001", "LTO-6", None, None).expect("the control");
        assert_eq!(rows_with_barcode(&conn, "A4-001"), 1);
    }

    /// A-4 (#613): `cartridge relabel`, the same.
    #[test]
    fn relabel_is_rolled_back_when_its_audit_row_fails() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "A4-001", "LTO-6", None, None).unwrap();
        refuse_audit_rows(&conn);
        let err = relabel(&conn, "A4-001", "A4-002", false).expect_err("refused");
        assert!(err.to_string().contains("cannot be written"), "{err}");
        assert_eq!(
            (
                rows_with_barcode(&conn, "A4-001"),
                rows_with_barcode(&conn, "A4-002")
            ),
            (1, 0),
            "the barcode is unchanged"
        );
        allow_audit_rows(&conn);
        relabel(&conn, "A4-001", "A4-002", false).expect("the control");
        assert_eq!(rows_with_barcode(&conn, "A4-002"), 1);
    }

    /// A-4 (#613): `cartridge edit --serial`, the same.
    #[test]
    fn serial_edit_is_rolled_back_when_its_audit_row_fails() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "A4-001", "LTO-6", None, Some("SER-OLD")).unwrap();
        refuse_audit_rows(&conn);
        let err = edit_serial(&conn, "A4-001", "SER-NEW", true).expect_err("refused");
        assert!(err.to_string().contains("cannot be written"), "{err}");
        let (_, _, _, operator_serial) = stored_row(&conn, "A4-001");
        assert_eq!(operator_serial.as_deref(), Some("SER-OLD"), "unchanged");
        allow_audit_rows(&conn);
        edit_serial(&conn, "A4-001", "SER-NEW", true).expect("the control");
        let (_, _, _, operator_serial) = stored_row(&conn, "A4-001");
        assert_eq!(operator_serial.as_deref(), Some("SER-NEW"));
    }

    // ---- #160: `cartridge relabel` ----------------------------------------

    fn relabel(conn: &Connection, barcode: &str, new_barcode: &str, dry_run: bool) -> Result<()> {
        run(
            conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Relabel {
                barcode: barcode.to_string(),
                new_barcode: new_barcode.to_string(),
            },
            Globals {
                dry_run,
                yes: true,
                ..Globals::default()
            },
        )
    }

    /// Review 16 TC-2: a barcode that is ANOTHER cartridge's chip serial
    /// would make both rows answer to one name, and `find_cartridge` then
    /// refuses that name for good. `relabel` and `register` refuse the write
    /// that makes it, naming the row whose serial it is. A cartridge may
    /// still be relabelled to its own chip serial (the control).
    #[test]
    fn a_barcode_that_is_another_cartridges_chip_serial_is_refused() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "C2", "LTO-6", None, None).unwrap();
        register(&conn, "SER2", "LTO-6", None, None).unwrap();
        conn.execute(
            "UPDATE cartridges SET serial_number = 'CHIPX' WHERE barcode = 'C2'",
            [],
        )
        .unwrap();

        let err = relabel(&conn, "SER2", "CHIPX", false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("CHIPX"), "{msg}");
        assert!(msg.contains("\"C2\""), "{msg}");
        assert!(msg.contains("chip serial"), "{msg}");
        // A dry run refuses what the real run refuses.
        assert!(relabel(&conn, "SER2", "CHIPX", true).is_err());

        let err = register(&conn, "CHIPX", "LTO-6", None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("\"C2\""), "{msg}");
        assert!(msg.contains("chip serial"), "{msg}");

        // Nothing was written, and CHIPX still names one cartridge.
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM cartridges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(named(&conn, "CHIPX").unwrap(), "C2");
        assert_eq!(named(&conn, "SER2").unwrap(), "SER2");

        // The control: its own chip serial is a barcode it may wear.
        relabel(&conn, "C2", "CHIPX", false).expect("its own serial");
        assert_eq!(named(&conn, "CHIPX").unwrap(), "CHIPX");
    }

    #[test]
    fn relabel_renames_and_logs_an_event() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "OLD001", "LTO-6", None, None).unwrap();
        relabel(&conn, "OLD001", "NEW001", false).unwrap();

        let barcode: String = conn
            .query_row(
                "SELECT barcode FROM cartridges WHERE barcode = 'NEW001'",
                [],
                |r| r.get(0),
            )
            .expect("the row must now be findable under its new barcode");
        assert_eq!(barcode, "NEW001");

        let found_old: Option<i64> = conn
            .query_row(
                "SELECT id FROM cartridges WHERE barcode = 'OLD001'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert!(found_old.is_none(), "the old barcode must no longer exist");

        let (action, field, old_value, new_value, entity_label): (
            String,
            String,
            Option<String>,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT action, field, old_value, new_value, entity_label
                 FROM events WHERE entity_type = 'cartridge' ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(action, "renamed");
        assert_eq!(field, "barcode");
        assert_eq!(old_value.as_deref(), Some("OLD001"));
        assert_eq!(new_value.as_deref(), Some("NEW001"));
        assert_eq!(
            entity_label, "NEW001",
            "matches the `location rename` convention: entity_label is the NEW label"
        );
    }

    #[test]
    fn relabel_onto_a_taken_barcode_is_refused_by_name() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "A001", "LTO-6", None, None).unwrap();
        register(&conn, "A002", "LTO-6", None, None).unwrap();
        let err = relabel(&conn, "A001", "A002", false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("A002"), "got: {msg}");
        assert!(msg.contains("already exists"), "got: {msg}");
        assert!(
            !msg.to_lowercase().contains("constraint"),
            "must be a named refusal, not a raw SQLite error: {msg}"
        );

        // Refused, so nothing changed.
        let still_a001: String = conn
            .query_row(
                "SELECT barcode FROM cartridges WHERE barcode = 'A001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_a001, "A001");
    }

    #[test]
    fn relabel_trims_both_barcodes() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "OLD001", "LTO-6", None, None).unwrap();
        relabel(&conn, "  OLD001  ", "  NEW001  ", false).unwrap();
        let barcode: String = conn
            .query_row(
                "SELECT barcode FROM cartridges WHERE id = (SELECT id FROM cartridges LIMIT 1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            barcode, "NEW001",
            "the stored barcode must be trimmed, matching `register`"
        );
    }

    #[test]
    fn relabel_of_an_unregistered_barcode_is_an_error() {
        let conn = crate::db::open_memory().unwrap();
        let err = relabel(&conn, "NOPE", "NEW001", false).unwrap_err();
        assert!(err.to_string().contains("\"NOPE\" not found"));
    }

    /// Tier 1 (ADR-0008): no consent gate, but --dry-run must still be
    /// honoured, like its `Retire`/`MarkErased` peers.
    #[test]
    fn relabel_dry_run_changes_nothing() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "OLD001", "LTO-6", None, None).unwrap();
        relabel(&conn, "OLD001", "NEW001", true).unwrap();

        let still_old: String = conn
            .query_row(
                "SELECT barcode FROM cartridges WHERE barcode = 'OLD001'",
                [],
                |r| r.get(0),
            )
            .expect("dry-run must not have renamed the row");
        assert_eq!(still_old, "OLD001");
        let event_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            event_count, 1,
            "only the original registration event -- dry-run logs nothing"
        );
    }

    // ---- issue #167: `cartridge edit --generation` ------------------------

    fn edit(conn: &Connection, barcode: &str, generation: &str) -> Result<()> {
        run(
            conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: barcode.to_string(),
                generation: Some(generation.to_string()),
                serial: None,
                capacity: None,
            },
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
    }

    /// `run()` with the global `--yes` NOT assumed, so `--serial`'s Tier 2
    /// gate (`cli::consent::confirm`) is actually exercised rather than
    /// bypassed.
    fn edit_serial(conn: &Connection, barcode: &str, serial: &str, yes: bool) -> Result<()> {
        run(
            conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: barcode.to_string(),
                generation: None,
                serial: Some(serial.to_string()),
                capacity: None,
            },
            Globals {
                yes,
                ..Globals::default()
            },
        )
    }

    /// ADR-0012 item 365 (Q8, review 15 G3-3): `register` echoes the
    /// capacity as parsed, in bytes, given or defaulted.
    #[test]
    fn register_echoes_the_parsed_capacity_in_bytes() {
        assert!(
            capacity_echo(2_500_000_000_000, None).ends_with("(2500000000000 bytes)"),
            "{}",
            capacity_echo(2_500_000_000_000, None)
        );
        let defaulted = capacity_echo(2_500_000_000_000, Some("LTO-6"));
        assert!(
            defaulted.ends_with("(2500000000000 bytes), the LTO-6 default"),
            "{defaulted}"
        );
    }

    /// ADR-0012 item 365 (Q8, review 15 G3-3): `cartridge edit --capacity`
    /// corrects the row's nominal capacity alone, with its audit row; a dry
    /// run and the same value write nothing; a volume's capacity is never
    /// touched; and it cannot be given with `--generation`.
    #[test]
    fn edit_capacity_corrects_the_row_only() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let edit_capacity = |size: &str, dry_run: bool| {
            run(
                &conn,
                &crate::config::Config::default(),
                &CartridgeCommands::Edit {
                    barcode: "B001".to_string(),
                    generation: None,
                    serial: None,
                    capacity: Some(size.to_string()),
                },
                Globals {
                    dry_run,
                    ..Globals::default()
                },
            )
        };
        let capacity = || -> i64 {
            conn.query_row(
                "SELECT nominal_capacity FROM cartridges WHERE barcode = 'B001'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let events = || -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM events WHERE field = 'nominal_capacity'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        edit_capacity("2000G", true).unwrap();
        assert_eq!(capacity(), 2_500_000_000_000, "a dry run writes nothing");
        edit_capacity("2000G", false).unwrap();
        assert_eq!(capacity(), 2_000_000_000_000);
        assert_eq!(events(), 1);
        edit_capacity("2000G", false).unwrap();
        assert_eq!(events(), 1, "the same value is a no-op");
        assert!(edit_capacity("not a size", false).is_err());

        use clap::Parser;
        let both = crate::cli::Cli::try_parse_from([
            "tapectl",
            "cartridge",
            "edit",
            "B001",
            "--generation",
            "LTO-6",
            "--capacity",
            "2000G",
        ]);
        assert_eq!(
            both.unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }

    /// `--dry-run` was not in issue #167's twelve steps; it was added because
    /// every other mutating cartridge command honours it, and an `Edit` that
    /// silently ignored it would mean `tapectl --dry-run cartridge edit ...`
    /// writes to the catalog. That makes this the one behaviour here with no
    /// acceptance test of its own, so it gets one: a write-prevention path
    /// nothing exercises is a path that regresses quietly.
    #[test]
    fn edit_generation_dry_run_changes_nothing() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();

        run(
            &conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: "B001".to_string(),
                generation: Some("LTO-5".to_string()),
                serial: None,
                capacity: None,
            },
            Globals {
                dry_run: true,
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();

        let (media_type, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(media_type, "LTO-6", "dry-run must not rewrite media_type");
        assert_eq!(
            cap,
            crate::media::Generation::Lto6.native_capacity_bytes() as i64,
            "dry-run must not re-default the capacity"
        );
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after, "dry-run logs no event");
    }

    /// Round 9 U6: a bad `--generation` is refused before the serial's consent
    /// is asked (without `--yes` the serial's prompt would be the error here).
    #[test]
    fn edit_refuses_a_bad_generation_before_the_serial_consent() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let err = run(
            &conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: "B001".to_string(),
                generation: Some("LTO-99".to_string()),
                serial: Some("S-NEW".to_string()),
                capacity: None,
            },
            Globals::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("LTO-99"),
            "the generation is named first: {err}"
        );
    }

    #[test]
    fn edit_generation_stores_the_canonical_spelling() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        edit(&conn, "B001", "lto5").unwrap();
        let (media_type, ..) = stored_row(&conn, "B001");
        assert_eq!(media_type, "LTO-5");
    }

    #[test]
    fn edit_generation_redefaults_a_table_valued_capacity() {
        let conn = crate::db::open_memory().unwrap();
        // Registered with no --capacity: the table figure
        // (2,500,000,000,000), never operator-set.
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let outcome = cartridge_edit(&conn, "B001", "LTO-5", false).unwrap();
        assert!(outcome.redefaulted, "JSON redefaulted must be true");
        let (_, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(
            cap,
            crate::media::Generation::Lto5.native_capacity_bytes() as i64
        );
    }

    #[test]
    fn edit_generation_leaves_an_operator_set_capacity_alone() {
        let conn = crate::db::open_memory().unwrap();
        // 40000G is never the LTO-10 table figure (30 TB), so it was set
        // deliberately and must survive the edit untouched.
        register(&conn, "B001", "LTO-10", Some("40000G"), None).unwrap();
        let outcome = cartridge_edit(&conn, "B001", "LTO-9", false).unwrap();
        assert!(!outcome.redefaulted, "JSON redefaulted must be false");
        let (_, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(cap, 40_000_000_000_000);
    }

    #[test]
    fn edit_generation_leaves_capacity_alone_when_the_old_row_does_not_parse() {
        let conn = crate::db::open_memory().unwrap();
        // A pre-ADR-0010 or hand-edited row whose media_type does not parse
        // (issue #167's third reachability path) -- the old table figure
        // cannot be computed, so the capacity branch must leave it alone
        // rather than guess.
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
             VALUES ('B001', 'ULTRIUM6', 2500000000000)",
            [],
        )
        .unwrap();
        edit(&conn, "B001", "LTO-6").unwrap();
        let (media_type, cap, _, _) = stored_row(&conn, "B001");
        assert_eq!(media_type, "LTO-6");
        assert_eq!(cap, 2_500_000_000_000, "capacity must be left untouched");
    }

    #[test]
    fn edit_generation_rejects_an_unrecognised_generation() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let err = edit(&conn, "B001", "banana").unwrap_err();
        assert!(err.to_string().contains("banana"));
        let (media_type, ..) = stored_row(&conn, "B001");
        assert_eq!(
            media_type, "LTO-6",
            "a rejected edit must not touch the row"
        );
    }

    #[test]
    fn edit_generation_on_an_unknown_barcode_is_not_found() {
        let conn = crate::db::open_memory().unwrap();
        let err = edit(&conn, "NOPE", "LTO-6").unwrap_err();
        assert!(err.to_string().contains("\"NOPE\" not found"));
    }

    #[test]
    fn edit_generation_same_value_writes_no_event() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        // Same value, different spelling -- must still be recognised as a
        // no-op once canonicalised.
        edit(&conn, "B001", "lto6").unwrap();
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after, "a same-value edit must log no event");
    }

    #[test]
    fn edit_generation_logs_a_field_change_event() {
        let conn = crate::db::open_memory().unwrap();

        // An explicit --capacity is never the table figure by construction,
        // so only the media_type event fires.
        register(&conn, "B001", "LTO-10", Some("40000G"), None).unwrap();
        edit(&conn, "B001", "LTO-9").unwrap();
        let updated_b001: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events
                 WHERE entity_type = 'cartridge' AND action = 'updated' AND entity_label = 'B001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(updated_b001, 1, "only media_type changed, no re-default");

        // A table-valued capacity re-defaults: two event rows.
        register(&conn, "B002", "LTO-6", None, None).unwrap();
        edit(&conn, "B002", "LTO-5").unwrap();
        let updated_b002: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events
                 WHERE entity_type = 'cartridge' AND action = 'updated' AND entity_label = 'B002'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(updated_b002, 2, "media_type + nominal_capacity");

        let (field, old_value, new_value): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT field, old_value, new_value FROM events
                 WHERE entity_type = 'cartridge' AND action = 'updated' AND entity_label = 'B001'
                 ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(field, "media_type");
        assert_eq!(old_value.as_deref(), Some("LTO-10"));
        assert_eq!(new_value.as_deref(), Some("LTO-9"));
    }

    /// Proves "the wrong-medium check at the next init still applies"
    /// without a drive: `resolve_media` refuses a row that disagrees with
    /// the detected medium, names the exact repair command, and once that
    /// repair is applied via `cartridge edit`, the same call succeeds.
    #[test]
    fn edit_generation_clears_the_init_refusal() {
        use crate::media::Generation;
        use crate::tape::mam::MamInfo;
        use crate::tape::media_detect::{resolve_media, DetectSource, Detected};

        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();

        let detected_lto5 = Detected {
            generation: Some(Generation::Lto5),
            code: Some(0x58),
            source: DetectSource::MamMedium,
            mam: MamInfo::default(),
            capture: Default::default(),
        };

        // The stale row (LTO-6) disagrees with the loaded medium (LTO-5):
        // refused, and the refusal names the exact repair.
        let err = resolve_media(
            &detected_lto5,
            None,
            Some((Generation::Lto6, "B001")),
            Generation::Lto6,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cartridge edit B001 --generation LTO-5"),
            "{err}"
        );

        edit(&conn, "B001", "LTO-5").unwrap();
        let (media_type, ..) = stored_row(&conn, "B001");
        let corrected = Generation::parse(&media_type).unwrap();
        assert_eq!(corrected, Generation::Lto5);

        // The same call, with the corrected row, now agrees.
        let (gen, source) = resolve_media(
            &detected_lto5,
            None,
            Some((corrected, "B001")),
            Generation::Lto6,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto5);
        assert!(source.is_detected());
    }

    // ---- ADR-0012 amendment, 2026-09-16: `cartridge edit --serial` (Tier 2,
    // gated per-flag — issue #197) ------------------------------------------

    #[test]
    fn edit_requires_at_least_one_of_generation_or_serial() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let err = run(
            &conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: "B001".to_string(),
                generation: None,
                serial: None,
                capacity: None,
            },
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("nothing to do"));
    }

    /// The Tier 2 gate is REAL, not decorative: under `cargo test` stdin is
    /// never a terminal, so `run()` with the global `--yes` NOT set must hit
    /// `cli::consent::confirm`'s non-interactive refusal exactly like every
    /// other Tier-2 command in this crate — and the row must be untouched.
    #[test]
    fn edit_serial_without_yes_is_refused_and_writes_nothing() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        let err = edit_serial(&conn, "B001", "SER-1", false).unwrap_err();
        assert!(
            err.to_string().contains("non-interactive session"),
            "got: {err}"
        );
        let (_, _, serial_number, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(serial_number, None);
        assert_eq!(operator_serial, None, "a refused edit must write nothing");
    }

    #[test]
    fn edit_serial_with_yes_writes_the_claim_and_logs_an_event() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        edit_serial(&conn, "B001", "SER-1", true).unwrap();

        let (_, _, serial_number, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(
            serial_number, None,
            "cartridge edit --serial must never write the chip-confirmed column"
        );
        assert_eq!(operator_serial.as_deref(), Some("SER-1"));

        let (field, old_value, new_value): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT field, old_value, new_value FROM events
                 WHERE entity_type = 'cartridge' AND action = 'updated' AND field = 'operator_serial'
                 ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(field, "operator_serial");
        assert_eq!(old_value, None);
        assert_eq!(new_value.as_deref(), Some("SER-1"));
    }

    /// `cartridge edit --serial` NEVER touches `serial_number`, even when
    /// one is already chip-confirmed — it corrects only the assertion.
    #[test]
    fn edit_serial_on_a_chip_confirmed_row_changes_only_the_claim() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        conn.execute(
            "UPDATE cartridges SET serial_number = 'SER-CHIP' WHERE barcode = 'B001'",
            [],
        )
        .unwrap();

        edit_serial(&conn, "B001", "SER-CLAIMED", true).unwrap();

        let (_, _, serial_number, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(
            serial_number.as_deref(),
            Some("SER-CHIP"),
            "the chip-confirmed serial must never be touched by this command"
        );
        assert_eq!(operator_serial.as_deref(), Some("SER-CLAIMED"));
    }

    #[test]
    fn edit_serial_same_value_writes_no_event_and_asks_no_consent() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, Some("SER-1")).unwrap();
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        // yes=false: if this reached the consent gate at all it would be
        // refused (non-interactive), so success here proves the no-op path
        // short-circuits before ever asking.
        edit_serial(&conn, "B001", "SER-1", false).unwrap();
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn edit_serial_dry_run_changes_nothing() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        run(
            &conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: "B001".to_string(),
                generation: None,
                serial: Some("SER-1".to_string()),
                capacity: None,
            },
            Globals {
                dry_run: true,
                ..Globals::default()
            },
        )
        .unwrap();
        let (_, _, _, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(
            operator_serial, None,
            "dry-run must write nothing, and must not even ask for consent"
        );
    }

    /// Both flags in one call, each gated independently: `--generation` (Tier
    /// 1) applies unconditionally, `--serial` (Tier 2) still needs consent.
    #[test]
    fn edit_generation_and_serial_together_gate_only_the_serial_half() {
        let conn = crate::db::open_memory().unwrap();
        register(&conn, "B001", "LTO-6", None, None).unwrap();
        run(
            &conn,
            &crate::config::Config::default(),
            &CartridgeCommands::Edit {
                barcode: "B001".to_string(),
                generation: Some("LTO-5".to_string()),
                serial: Some("SER-1".to_string()),
                capacity: None,
            },
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        let (media_type, _, _, operator_serial) = stored_row(&conn, "B001");
        assert_eq!(media_type, "LTO-5");
        assert_eq!(operator_serial.as_deref(), Some("SER-1"));
    }

    // ---- `cartridge info`: both serial fields, clearly labelled -----------

    #[test]
    fn info_renders_both_serial_fields_distinguishably() {
        // Pins the exact text (ADR-0012 amendment's "clearly labelled so an
        // operator can tell a confirmed serial from an unconfirmed claim").
        let (chip_line, operator_line) = serial_info_lines(
            &Some("SER-CHIP".to_string()),
            &Some("SER-CLAIMED".to_string()),
        );
        assert_eq!(chip_line, "  Serial (chip-confirmed):   SER-CHIP");
        assert_eq!(operator_line, "  Serial (operator-claimed): SER-CLAIMED");
    }

    #[test]
    fn info_renders_absent_serials_as_none_not_blank() {
        let (chip_line, operator_line) = serial_info_lines(&None, &None);
        assert_eq!(chip_line, "  Serial (chip-confirmed):   (none)");
        assert_eq!(operator_line, "  Serial (operator-claimed): (none)");
    }

    // ── `cartridge journal` (issue #297) ──

    /// The real HP LTO-6 capture, journalled with no contact — the shape of a
    /// read taken before the cartridge was ever registered.
    fn journal_unattributed_lto6_read(conn: &Connection) -> i64 {
        use std::os::unix::process::ExitStatusExt;
        let capture = crate::tape::mam::capture_from_output(
            "/dev/sg-test",
            "2026-09-22 12:00:00".into(),
            None,
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: crate::tape::mam::tests_support::LTO6_SAMPLE
                    .as_bytes()
                    .to_vec(),
                stderr: Vec::new(),
            }),
        )
        .capture;
        crate::tape::mam_journal::record(
            conn,
            None,
            "volume identify",
            crate::tape::mam_journal::Hook::CheckReadContact,
            &capture,
        )
        .expect("row written")
    }

    fn journal_snapshot(conn: &Connection) -> Vec<Vec<String>> {
        let mut stmt = conn
            .prepare("SELECT * FROM mam_journal ORDER BY id")
            .unwrap();
        let n = stmt.column_count();
        let v = stmt
            .query_map([], |r| {
                Ok((0..n)
                    .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                    .collect::<Vec<_>>())
            })
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        v
    }

    /// No back-fill: registering the cartridge, and then its chip-confirmed
    /// serial arriving, leave every journal row byte-identical — the rows
    /// become FINDABLE by barcode through the query, never by rewriting.
    /// And the operator's unconfirmed claim alone does not attribute them
    /// (ADR-0012 amendment): only the chip's serial does.
    #[test]
    fn registering_a_cartridge_later_backfills_nothing() {
        let conn = crate::db::open_memory().unwrap();
        let row = journal_unattributed_lto6_read(&conn);
        let before = journal_snapshot(&conn);
        assert_eq!(before.len(), 1, "precondition: the row exists");

        register(&conn, "JB001", "LTO-6", None, Some("EW7VWMVKF6")).unwrap();
        assert_eq!(
            journal_snapshot(&conn),
            before,
            "register rewrote the journal"
        );
        let sel = journal_selector(&conn, Some("JB001"), None).unwrap();
        assert!(
            crate::tape::mam_journal::entries(&conn, &sel)
                .unwrap()
                .is_empty(),
            "an operator CLAIM must not attribute a chip read"
        );

        let id: i64 = conn
            .query_row(
                "SELECT id FROM cartridges WHERE barcode = 'JB001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        crate::volume::binding::record_medium_serial(&conn, id, "JB001", "EW7VWMVKF6").unwrap();
        assert_eq!(
            journal_snapshot(&conn),
            before,
            "binding rewrote the journal"
        );

        // Positive control: the row is now found by barcode, by query.
        let sel = journal_selector(&conn, Some("JB001"), None).unwrap();
        let found: Vec<i64> = crate::tape::mam_journal::entries(&conn, &sel)
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(found, vec![row]);
    }

    /// `--json` is one document that parses as a whole, and carries the
    /// labelled raw integers, not converted bytes.
    #[test]
    fn journal_json_parses_as_a_whole() {
        let conn = crate::db::open_memory().unwrap();
        journal_unattributed_lto6_read(&conn);
        let rows =
            crate::tape::mam_journal::entries(&conn, &crate::tape::mam_journal::Selector::All)
                .unwrap();
        let text = serde_json::to_string_pretty(&rows).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let arr = v.as_array().expect("an array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["hook"], "check_read_contact");
        assert_eq!(arr[0]["ok"], true);
        assert_eq!(arr[0]["serial_as_read"], "EW7VWMVKF6");
        assert_eq!(arr[0]["parsed"]["max_capacity"]["value"], 2499053);
        assert_eq!(arr[0]["parsed"]["max_capacity"]["unit"], "MiB");
        assert_eq!(arr[0]["tool_argv"][0], "sg_read_attr");
        // Review 15 UX2-2 (item 212): a time in JSON is RFC 3339 with `Z`.
        let at = arr[0]["captured_at"].as_str().unwrap();
        assert!(at.ends_with('Z') && at.contains('T'), "{at}");
        assert_eq!(
            arr[0]["raw_bytes"],
            crate::tape::mam::tests_support::LTO6_SAMPLE.len()
        );

        let raw = journal_raw_json(7, Some(b"abc\n"));
        let back: serde_json::Value = serde_json::from_str(&raw.to_string()).unwrap();
        assert_eq!(back["raw"], "abc\n");
        let hex = journal_raw_json(7, Some(&[0xff, 0x00]));
        assert_eq!(hex["raw_hex"], "ff00");
    }

    /// `--raw` returns the capture byte for byte, and refuses a row the
    /// barcode or serial does not select.
    #[test]
    fn journal_raw_is_verbatim_and_scoped_to_the_selection() {
        let conn = crate::db::open_memory().unwrap();
        let row = journal_unattributed_lto6_read(&conn);
        let all = crate::tape::mam_journal::Selector::All;
        assert_eq!(
            journal_raw(&conn, &all, row).unwrap().as_deref(),
            Some(crate::tape::mam::tests_support::LTO6_SAMPLE.as_bytes())
        );
        let by_serial = journal_selector(&conn, None, Some("EW7VWMVKF6")).unwrap();
        assert!(journal_raw(&conn, &by_serial, row).unwrap().is_some());
        let other = journal_selector(&conn, None, Some("SOMEONE-ELSE")).unwrap();
        let err = journal_raw(&conn, &other, row).unwrap_err().to_string();
        assert!(err.contains("not among the rows selected"), "{err}");
        assert!(journal_raw(&conn, &all, row + 1000).is_err(), "no such row");
        assert!(journal_selector(&conn, Some("NOPE"), None)
            .unwrap_err()
            .to_string()
            .contains("not found"));
    }
}

#[cfg(test)]
pub(crate) mod command_tests {
    use super::*;
    use crate::cli::test_support::{volume_retire_consent, volume_unretire_inverse};

    pub(crate) mod every_write_restates_the_status_it_read {
        use super::*;
        use crate::cli::test_support::every_write_restates_the_status_it_read::{
            assert_the_row_changed, before_the_commit_on_another_connection, before_the_commit_run,
            events, events_by_action, exit_code_of, take_the_hook,
        };
        use crate::cli::volume::retire::tests::floor_read_again::{status_of, world};

        #[test]
        fn cartridge_retire_refuses_when_its_cartridge_or_a_volume_changed() {
            // The cartridge's own row.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE cartridges SET status = 'pending_erase' WHERE barcode = 'BC-RET'",
            );
            let run = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            take_the_hook();
            let err = run.expect_err("BC-RET changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "retire cartridge \"BC-RET\" permanently",
                "cartridge \"BC-RET\"",
                "in_use",
                "pending_erase",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(events(&conn), 0);
            assert_eq!(
                exit_code_of(&["tapectl", "--json", "cartridge", "retire", "BC-RET"], err),
                2
            );

            // A volume's, written after the cartridge, its note and its
            // event: all three rolled back with it.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            );
            take_the_hook();
            let msg = run.expect_err("L6-A changed").to_string();
            assert_the_row_changed(
                &msg,
                "retire cartridge \"BC-RET\" permanently",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            let notes: Option<String> = conn
                .query_row("SELECT notes FROM cartridges WHERE id = ?1", [cart], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(notes, None, "the note is rolled back");
            assert_eq!(events(&conn), 0, "the cartridge's event is rolled back");
        }

        #[test]
        fn cartridge_mark_erased_refuses_when_its_cartridge_or_a_volume_changed() {
            let open_mounts = |conn: &Connection, cart: i64| -> i64 {
                conn.query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                    [cart],
                    |r| r.get(0),
                )
                .unwrap()
            };
            // The cartridge's own row.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE cartridges SET status = 'pending_erase' WHERE barcode = 'BC-RET'",
            );
            let run = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC-RET",
                true,
                Globals::default(),
            );
            take_the_hook();
            let err = run.expect_err("BC-RET changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "mark cartridge \"BC-RET\" erased",
                "cartridge \"BC-RET\"",
                "in_use",
                "pending_erase",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(open_mounts(&conn, cart), 1);
            assert_eq!(events(&conn), 0);
            assert_eq!(
                exit_code_of(
                    &[
                        "tapectl",
                        "--json",
                        "cartridge",
                        "mark-erased",
                        "BC-RET",
                        "--force"
                    ],
                    err
                ),
                2
            );

            // A volume's, written after the cartridge and the mount.
            let (conn, db_file, a, _, cart, _tmp) = world();
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
            );
            let run = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC-RET",
                true,
                Globals::default(),
            );
            take_the_hook();
            let msg = run.expect_err("L6-A changed").to_string();
            assert_the_row_changed(
                &msg,
                "mark cartridge \"BC-RET\" erased",
                "volume \"L6-A\"",
                "sealed",
                "active",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
            assert_eq!(open_mounts(&conn, cart), 1, "the mount stays open");
            assert_eq!(events(&conn), 0);
        }

        #[test]
        fn cartridge_unretire_refuses_when_its_cartridge_or_a_volume_changed() {
            let retired = || {
                let (conn, db_file, a, _, cart, tmp) = world();
                cartridge_retire(
                    &conn,
                    &Config::default(),
                    "BC-RET",
                    None,
                    false,
                    Globals {
                        yes: true,
                        ..Globals::default()
                    },
                )
                .unwrap();
                (conn, db_file, a, cart, tmp)
            };
            // Another `cartridge unretire` at the same time: since ADR-0012
            // item 339 (DELTA-2) each takes the session lock of every volume
            // mounted on the cartridge and holds it through its commit, so
            // the other is refused, exit 75, and this one commits.
            let (conn, db_file, a, cart, _tmp) = retired();
            before_the_commit_on_another_connection(&db_file, |other| {
                let busy = cartridge_unretire(other, "BC-RET", Globals::default())
                    .expect_err("the other unretire waits for the lock");
                assert!(
                    matches!(busy, TapectlError::VolumeBusy { .. }),
                    "the volume's lock refuses it: {busy}"
                );
            });
            let run = cartridge_unretire(&conn, "BC-RET", Globals::default());
            take_the_hook();
            run.expect("this one holds the locks and commits");
            assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
            assert_eq!(status_of(&conn, "volumes", a), "sealed");
            assert_eq!(
                events_by_action(&conn, "unretired"),
                2,
                "this one's two rows (cartridge, volume) only"
            );

            // The cartridge's own row, changed by a writer that takes no
            // volume lock.
            let (conn, db_file, a, cart, _tmp) = retired();
            let events_before = events(&conn);
            before_the_commit_run(
                &db_file,
                "UPDATE cartridges SET status = 'in_use' WHERE barcode = 'BC-RET'",
            );
            let run = cartridge_unretire(&conn, "BC-RET", Globals::default());
            take_the_hook();
            let err = run.expect_err("BC-RET changed: the write matches nothing");
            assert_the_row_changed(
                &err.to_string(),
                "unretire cartridge \"BC-RET\"",
                "cartridge \"BC-RET\"",
                "retired_permanent",
                "in_use",
            );
            assert_eq!(
                status_of(&conn, "cartridges", cart),
                "in_use",
                "the other's"
            );
            assert_eq!(status_of(&conn, "volumes", a), "retired", "untouched");
            assert_eq!(events(&conn), events_before, "no audit row");
            assert_eq!(
                exit_code_of(
                    &["tapectl", "--json", "cartridge", "unretire", "BC-RET"],
                    err
                ),
                2
            );

            // A volume's, written after the cartridge's.
            let (conn, db_file, a, cart, _tmp) = retired();
            let events_before = events(&conn);
            before_the_commit_run(
                &db_file,
                "UPDATE volumes SET status = 'erased' WHERE label = 'L6-A'",
            );
            let run = cartridge_unretire(&conn, "BC-RET", Globals::default());
            take_the_hook();
            let msg = run.expect_err("L6-A changed").to_string();
            assert_the_row_changed(
                &msg,
                "unretire cartridge \"BC-RET\"",
                "volume \"L6-A\"",
                "retired",
                "erased",
            );
            assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", a), "erased", "the race ran");
            assert_eq!(events(&conn), events_before);
        }
    }

    pub(crate) mod cartridge_retire {
        use super::*;

        /// A `retirable` cartridge holding volume `L6-CART` (via an open
        /// `cartridge_volumes` mount) that carries `unitA`'s only completed
        /// write, plus — when `with_other_copy` — a second sealed volume on
        /// no cartridge carrying the same stage set. Returns
        /// (conn, cartridge_id, volume_id).
        /// `pub(super)` since issue #163: `cartridge_unretire`'s tests
        /// reuse this exact shape (retire it for real, then unretire it),
        /// rather than a second hand-seeded double that could drift.
        pub(crate) fn setup(with_other_copy: bool) -> (Connection, i64, i64) {
            let (conn, vol_id) = super::volume_retire_consent::setup_volume_with_one_unit(
                "L6-CART",
                with_other_copy,
            );
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC-RET', 'LTO-6', 2500000000000, 'in_use')",
                [],
            )
            .unwrap();
            let cart_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cart_id, vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The headline: `retired_permanent` finally has a writer, and the
        /// volume on the cartridge is retired with it — without which
        /// ADR-0011's own justification for the Tier-2 gate ("removes a
        /// physical copy from every coverage count that policy computes")
        /// would be false, since every coverage count is a
        /// `volumes.status` predicate.
        #[test]
        fn retire_writes_the_status_and_retires_the_volume_on_it() {
            let (conn, cart_id, vol_id) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes must satisfy the gate");

            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "a volume on a permanently retired medium must stop counting as coverage"
            );
        }

        /// The `cartridge_volumes` mount stays OPEN: the volume is still
        /// physically on the cartridge. `cartridge mark-erased` closes it,
        /// because that is when the bytes actually go.
        #[test]
        fn retire_leaves_the_mount_open_because_the_bytes_are_still_there() {
            let (conn, cart_id, _) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let open: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                    params![cart_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(open, 1);
        }

        /// ADR-0008's non-hanging requirement, the half that matters most:
        /// a non-interactive session with no `--yes`/`--force` REFUSES
        /// rather than blocking on a prompt nobody can answer.
        #[test]
        fn non_interactive_without_consent_refuses_and_changes_nothing() {
            let (conn, cart_id, vol_id) = setup(false);
            // assume_yes=false, force=false. `confirm()` asks
            // `consent::stdin_is_terminal()`, which is false in a test build
            // whatever stdin is (cargo test does not capture stdin) -- and
            // `cli::consent`'s own tests prove that branch never reads.
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals::default(),
            )
            .expect_err("no consent in a non-interactive session must refuse");
            assert!(err.to_string().contains("refused"), "got: {err}");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "active",
                "a refused retirement must not retire the volume either"
            );
        }

        /// Tier 2, and the fixture is one for a reason worth stating
        /// (issue #147): the volume on this cartridge is `active`, never
        /// sealed, so under ADR-0012 it counts for nothing and retiring the
        /// cartridge REMOVES nothing. `--force` waives a Tier-2 prompt;
        /// `tier3_is_not_defeated_by_force` below proves it waives nothing
        /// when the cartridge actually carries the last copy.
        #[test]
        fn force_overrides_when_the_retirement_removes_nothing() {
            let (conn, cart_id, _) = setup(false);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals::default(),
            )
            .expect("--force must override a zero-copy impact");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
        }

        // ── ADR-0008 Tier 3, restored (ADR-0012, issue #147) ──

        /// `setup` with the cartridge's volume SEALED, so retiring the
        /// cartridge really does remove the catalog's last eligible copy of
        /// `unitA`'s current v1. ADR-0011's own justification for gating
        /// this command is that it "removes a physical copy from every
        /// coverage count that policy computes" — which is exactly the
        /// thing ADR-0008 puts an absolute floor under.
        fn setup_sealed_cartridge() -> (Connection, i64, i64) {
            let (conn, cart_id, vol_id) = setup(false);
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        #[test]
        fn tier3_refuses_when_the_cartridge_holds_the_last_eligible_copy() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals::default(),
            )
            .expect_err("the last eligible copy of a live version must be refused");
            assert!(err.to_string().contains("LAST eligible copy"), "got: {err}");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "sealed");
        }

        /// Review 15 Q21 (ADR-0012 item 365; r24-delta cartridge-cli-9): the
        /// dry run asks the Tier-3 floor as the real run does: refused with
        /// the same text and `--json` refusal, never reported as one that
        /// would ask. The positive control: a dry run that removes nothing
        /// still succeeds.
        #[test]
        fn the_dry_run_refuses_what_the_tier3_floor_refuses() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            let json = Globals {
                json: true,
                ..Globals::default()
            };
            let real = cartridge_retire(&conn, &Config::default(), "BC-RET", None, false, json)
                .expect_err("premise: the real run refuses");
            let dry = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    dry_run: true,
                    ..json
                },
            )
            .expect_err("the dry run refuses what the real run refuses");
            assert_eq!(dry.to_string(), real.to_string());
            let payload = |e: &crate::error::TapectlError| match e {
                crate::error::TapectlError::WithJson { payload, .. } => (**payload).clone(),
                other => panic!("no --json document: {other:?}"),
            };
            assert_eq!(payload(&dry), payload(&real));
            assert!(payload(&dry).get("would_ask").is_none(), "{dry:?}");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "sealed");

            let (safe, _, _) = setup(false);
            cartridge_retire(
                &safe,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("positive control: nothing at the floor");
        }

        /// Neither `--force` nor `--yes` reaches the floor. Both are passed
        /// here because `cartridge_retire` ORs them into one waiver, and a
        /// waiver is precisely what Tier 3 does not accept.
        #[test]
        fn tier3_is_not_defeated_by_force() {
            let (conn, cart_id, _) = setup_sealed_cartridge();
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("no flag may defeat ADR-0008 Tier 3");
            assert!(
                err.to_string().contains("no --force for this"),
                "got: {err}"
            );
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
        }

        /// The refusal must name the VOLUME to copy off, not the cartridge:
        /// `volume read-slices` takes a volume label.
        #[test]
        fn tier3_refusal_names_the_volume_not_the_cartridge() {
            let (conn, _, _) = setup_sealed_cartridge();
            let msg = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("must refuse")
            .to_string();
            assert!(
                msg.contains("tapectl volume read-slices unitA --from L6-CART"),
                "recovery must name the volume: {msg}"
            );
        }

        /// The other direction: a quarantined volume on the cartridge
        /// counts for nothing, so retiring the cartridge removes nothing
        /// and the floor must stay out of the way.
        #[test]
        fn tier3_does_not_fire_for_a_quarantined_volume_on_the_cartridge() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            // Issue #242: quarantine is a condition now, not a status move.
            conn.execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                true,
                Globals::default(),
            )
            .expect("a quarantined volume removes nothing; this must stay Tier 2");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
        }

        /// `--dry-run` reports the impact and changes nothing; since review
        /// 15 Q21 (r24-delta cartridge-cli-9) it refuses at the floor as the
        /// real run does.
        #[test]
        fn tier3_dry_run_refuses_and_changes_nothing() {
            let (conn, cart_id, vol_id) = setup_sealed_cartridge();
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect_err("the dry run refuses at the floor, as the real run does");
            assert!(err.to_string().contains("LAST eligible copy"), "{err}");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "sealed");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup(false);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed before any consent gate");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "active");
            let events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'retired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(events, 0);
        }

        /// The reason APPENDS. A retirement reason silently replacing an
        /// earlier maintenance note is how the one fact that explains a
        /// dead cartridge gets lost.
        #[test]
        fn reason_appends_to_notes_and_never_overwrites() {
            let (conn, _, _) = setup(true);
            conn.execute(
                "UPDATE cartridges SET notes = 'bought 2019' WHERE barcode = 'BC-RET'",
                [],
            )
            .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("read errors on 3 consecutive verifies"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let notes: String = conn
                .query_row(
                    "SELECT notes FROM cartridges WHERE barcode = 'BC-RET'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(notes.starts_with("bought 2019"), "got: {notes}");
            assert!(notes.contains("read errors on 3 consecutive verifies"));
        }

        /// A cartridge with no notes at all gets the reason as the whole
        /// note, not a stray leading newline.
        #[test]
        fn reason_on_an_empty_note_does_not_lead_with_a_newline() {
            let (conn, _, _) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let notes: String = conn
                .query_row(
                    "SELECT notes FROM cartridges WHERE barcode = 'BC-RET'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!notes.starts_with('\n'), "got: {notes:?}");
            assert!(notes.contains("worn"));
        }

        /// Re-retiring is a no-op, not a second event and not a second
        /// notes line.
        #[test]
        fn retiring_an_already_retired_cartridge_changes_nothing() {
            let (conn, _, _) = setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            let before: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                Some("worn again"),
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("a second retire is a no-op, not an error");
            let after: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(before, after);
            let notes: String = conn
                .query_row(
                    "SELECT notes FROM cartridges WHERE barcode = 'BC-RET'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!notes.contains("worn again"));
        }

        #[test]
        fn an_unknown_barcode_says_so() {
            let (conn, _, _) = setup(true);
            let err = cartridge_retire(
                &conn,
                &Config::default(),
                "NOPE",
                None,
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("NOPE"));
        }
    }

    /// Issue #163 / ADR-0012's consequences bullet: `cartridge unretire`
    /// reverses `cartridge retire`, recovering the prior statuses from the
    /// `events` audit trail that `cartridge_retire` already writes, rather
    /// than a new column.
    mod cartridge_unretire {
        use super::*;

        /// A retired cartridge `BC-RET` holding volume `L6-CART`, produced
        /// by actually calling `cartridge_retire` first -- so the `events`
        /// rows this command reads are the real ones that function writes,
        /// not hand-seeded doubles. Before retirement: cartridge `in_use`,
        /// volume `active` (see `cartridge_retire::setup`).
        fn setup_retired() -> (Connection, i64, i64) {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(true);
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("--yes must satisfy the gate");
            (conn, cart_id, vol_id)
        }

        fn status_of(conn: &Connection, table: &str, id: i64) -> String {
            conn.query_row(
                &format!("SELECT status FROM {table} WHERE id = ?1"),
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The headline: both the cartridge and the volume retired with it
        /// come back to exactly what they were before `cartridge retire`
        /// touched them.
        #[test]
        fn unretire_restores_the_cartridge_and_volume_prior_statuses() {
            let (conn, cart_id, vol_id) = setup_retired();
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "in_use",
                "the cartridge was in_use before cartridge_retire touched it"
            );
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "active",
                "the volume was active before cartridge_retire touched it"
            );
        }

        /// The reversal is itself auditable: `events` gains rows that read
        /// forwards (`unretired`, old = retired-family value, new =
        /// recovered value), not just a status that changed by itself.
        #[test]
        fn unretire_logs_reversal_events_for_the_cartridge_and_the_volume() {
            let (conn, cart_id, vol_id) = setup_retired();
            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            let (action, old_value, new_value): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'cartridge' AND entity_id = ?1
                     ORDER BY id DESC LIMIT 1",
                    params![cart_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(action, "unretired");
            assert_eq!(old_value.as_deref(), Some("retired_permanent"));
            assert_eq!(new_value.as_deref(), Some("in_use"));

            let (v_action, v_old, v_new): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1
                     ORDER BY id DESC LIMIT 1",
                    params![vol_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(v_action, "unretired");
            assert_eq!(v_old.as_deref(), Some("retired"));
            assert_eq!(v_new.as_deref(), Some("active"));
        }

        /// Tier 1 under ADR-0008: refuses outright, naming the cartridge's
        /// ACTUAL status, rather than silently doing nothing or guessing.
        #[test]
        fn unretire_on_a_non_retired_cartridge_refuses_naming_the_status() {
            let (conn, _cart_id, _vol_id) = super::cartridge_retire::setup(true);
            let err = cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("in_use"), "must name the actual status: {msg}");
            assert!(msg.contains("BC-RET"));
        }

        /// The honest-partial-restore case (issue #163 item 3): a catalog
        /// rebuilt from tape since the retirement has no `events` history
        /// at all. The cartridge falls back to its ordinary pre-retirement
        /// state (`available`) rather than a guessed one, and the volume
        /// -- with no recoverable event either -- is left exactly as it
        /// is, not resurrected on a guess.
        #[test]
        fn unretire_with_events_removed_restores_available_and_leaves_the_volume() {
            let (conn, cart_id, vol_id) = setup_retired();
            conn.execute("DELETE FROM events", []).unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).expect(
                "a missing history must not be an error -- it is an honest partial restore",
            );

            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "available",
                "no recoverable event -- falls back to the ordinary pre-retirement state"
            );
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "left alone: no recoverable event means no guessed status"
            );
        }

        /// ADR-0012 item 339 (RV-3): `cartridge unretire` refuses a volume
        /// whose cartridge a `cartridge erase` began on after the volume's
        /// retirement and never recorded, as `volume unretire` does, and
        /// changes nothing. An erase that refused before it wrote does not
        /// block it (the positive control).
        #[test]
        fn an_erase_that_began_after_the_retirement_and_was_not_recorded_refuses_it() {
            use super::volume_unretire_inverse::{erase_contact, ERASE_BEGAN};
            let (conn, cart_id, vol_id) = setup_retired();
            erase_contact(&conn, cart_id, "+0 seconds", true, true);
            let events_before: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            for dry_run in [true, false] {
                let err = cartridge_unretire(
                    &conn,
                    "BC-RET",
                    Globals {
                        dry_run,
                        ..Globals::default()
                    },
                )
                .expect_err("the tape may be partly erased");
                let text = err.to_string();
                assert!(
                    text.contains(ERASE_BEGAN)
                        && text.contains("volume \"L6-CART\"")
                        && text.contains("Nothing was changed"),
                    "{text}"
                );
            }
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");
            let events_after: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(events_after, events_before, "no audit row");

            // Positive control: the same, the erase having refused before it
            // wrote.
            let (conn, cart_id, vol_id) = setup_retired();
            erase_contact(&conn, cart_id, "+0 seconds", true, false);
            cartridge_unretire(&conn, "BC-RET", Globals::default()).expect("nothing was written");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(status_of(&conn, "volumes", vol_id), "active");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup_retired();
            cartridge_unretire(
                &conn,
                "BC-RET",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");
            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");
            let unretired_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'unretired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(unretired_events, 0, "dry-run must not write an audit event");
        }

        /// The recovered-quarantine branch (issue #250) adds a SECOND write
        /// on the real-run path -- `observed_condition` plus its own
        /// `unretired` event -- alongside the existing `status` write.
        /// `dry_run_mutates_nothing` above never seeds a legacy
        /// `'quarantined'` old_value, so nothing pinned that this second
        /// write is ALSO gated by `dry_run`'s early return. A refactor that
        /// hoisted it above that check would pass every other test here.
        #[test]
        fn dry_run_mutates_nothing_for_a_recovered_quarantine_case() {
            let (conn, cart_id, vol_id) = setup_retired();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("sealed"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(
                &conn,
                "BC-RET",
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");

            assert_eq!(status_of(&conn, "cartridges", cart_id), "retired_permanent");
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                condition, "ok",
                "dry-run must not recover the condition either"
            );
            let unretired_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'unretired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(unretired_events, 0, "dry-run must not write an audit event");
        }

        #[test]
        fn an_unknown_barcode_says_so() {
            let conn = crate::db::open_memory().unwrap();
            let err = cartridge_unretire(&conn, "NOPE", Globals::default()).unwrap_err();
            assert!(err.to_string().contains("NOPE"));
        }

        /// A volume that was independently `retired` (e.g. via `volume
        /// retire`) BEFORE the cartridge was retired has its own
        /// `retired -> retired` event from `cartridge_retire` (which does
        /// not skip already-retired volumes). Unretiring the cartridge
        /// must restore it to `retired`, not resurrect it into whatever
        /// came before that independent retirement.
        #[test]
        fn a_volume_already_retired_before_the_cartridge_stays_retired() {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(true);
            conn.execute(
                "UPDATE volumes SET status = 'retired' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            cartridge_retire(
                &conn,
                &Config::default(),
                "BC-RET",
                None,
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "volumes", vol_id), "retired");

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "in_use",
                "the cartridge's own history is unaffected by the volume's"
            );
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "the volume's most recent 'retired' event says retired -> retired"
            );
        }

        /// Issue #250. Migration 017 removed `'quarantined'` from
        /// `volumes.status`'s CHECK, but pre-017 code (this exact command's
        /// own `cartridge_retire`, whose own logging loop records
        /// `old_value = prior` for EVERY mounted volume with no filter) can
        /// legally have left an `events` row recording `action = 'retired',
        /// field = 'status', old_value = 'quarantined'` for a volume that
        /// was `retired` -- NOT `'quarantined'` -- by the time 017 ran, so
        /// 017's own data migration never touched it (017 only rewrites
        /// rows whose status IS `'quarantined'` at migration time). The
        /// quarantine fact then survives ONLY in this trail entry. This
        /// seeds exactly that legacy shape directly against `events`
        /// (`events.old_value` is unconstrained TEXT, so nothing on
        /// today's schema stops it holding a value the CURRENT
        /// `volumes.status` CHECK no longer admits) via a real
        /// `cartridge_retire` call plus one extra `events` row for the
        /// transition INTO quarantine, never a hand-set `status =
        /// 'quarantined'` -- the CHECK makes that route unreachable now,
        /// which is the whole point.
        ///
        /// This is the CONTROL, run against the unfixed reader (no legal-
        /// set filter): `cartridge_unretire` must panic on the CHECK
        /// violation, not on some unrelated fixture mistake. It is written
        /// as the FIXED behavior on purpose (`.expect(...)`, then asserts
        /// on the recovered status/condition/events) so the exact same
        /// test source proves red before the fix and green after it --
        /// against unfixed code, `.expect` panics and the panic message
        /// carries the CHECK error itself.
        #[test]
        fn a_legacy_quarantined_old_value_restores_the_pre_quarantine_status_and_recovers_the_condition(
        ) {
            let (conn, cart_id, vol_id) = setup_retired();
            // The verify path's shape (`quarantine_on_medium_evidence`,
            // pre-017): an OLDER event recording the transition INTO
            // quarantine, `sealed -> quarantined`.
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("sealed"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            // The legacy shape itself: `cartridge_retire`'s pre-017
            // unconditional logging of `old_value = prior` overwrites the
            // real `setup_retired()` event (higher `id`, so `ORDER BY id
            // DESC` sees this one) with `old_value = 'quarantined'`.
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).expect(
                "a recovered 'quarantined' old_value must never be written back to \
                 volumes.status -- if this panics, read the panic message for \
                 'CHECK constraint failed'",
            );

            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "sealed",
                "the pre-quarantine status recovered from the INTO-quarantine event"
            );
            assert_eq!(
                status_of(&conn, "cartridges", cart_id),
                "in_use",
                "the cartridge side of this reversal is unaffected by the volume's legacy shape"
            );
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                condition, "quarantined",
                "the quarantine fact must be recovered into observed_condition, not dropped"
            );

            let (s_action, s_old, s_new): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1 AND field = 'status'
                     ORDER BY id DESC LIMIT 1",
                    params![vol_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(s_action, "unretired");
            assert_eq!(s_old.as_deref(), Some("retired"));
            assert_eq!(s_new.as_deref(), Some("sealed"));

            let (c_action, c_old, c_new): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT action, old_value, new_value FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1
                       AND field = 'observed_condition'
                     ORDER BY id DESC LIMIT 1",
                    params![vol_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(c_action, "unretired");
            assert_eq!(
                c_old.as_deref(),
                Some("ok"),
                "the logged old_value must be the volume's true prior condition"
            );
            assert_eq!(c_new.as_deref(), Some("quarantined"));
        }

        /// The write-path-writer shape (issue #250 / migration 017's
        /// header): a `'quarantined'` old_value with NO recorded
        /// transition INTO quarantine at all. `session.rs`'s three
        /// write-path quarantine writers fire mid-session, before `seal`,
        /// and log no event -- pre-017 exactly as post-017. 017's own
        /// header gives this shape its documented fallback,
        /// `'initialized'`, and the same reasoning holds here:
        /// `observed_condition`, not `status`, is what blocks the write
        /// path, so `'initialized'` does not silently become writable
        /// again.
        #[test]
        fn a_legacy_quarantined_old_value_with_no_into_quarantine_event_falls_back_to_initialized()
        {
            let (conn, _cart_id, vol_id) = setup_retired();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default())
                .expect("must recover via the documented fallback, not hit the CHECK");

            assert_eq!(status_of(&conn, "volumes", vol_id), "initialized");
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(condition, "quarantined");
        }

        /// A second, MORE RECENT quarantine round-trip
        /// (`'quarantined' -> 'quarantined'`, migration 017's own header
        /// names this exact self-loop as legal pre-017 -- a verify against
        /// an already-quarantined tape) must not be mistaken for the real
        /// pre-quarantine status: the legal-set filter on the
        /// INTO-quarantine lookup must skip over it to the older, genuinely
        /// legal transition.
        #[test]
        fn a_quarantined_to_quarantined_self_loop_is_skipped_for_the_older_legal_transition() {
            let (conn, _cart_id, vol_id) = setup_retired();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("sealed"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "quarantined",
                Some("status"),
                Some("quarantined"),
                Some("quarantined"),
                None,
                None,
            )
            .unwrap();
            events::log_event(
                &conn,
                "volume",
                vol_id,
                Some("L6-CART"),
                "retired",
                Some("status"),
                Some("quarantined"),
                Some("retired"),
                None,
                None,
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "sealed",
                "must skip the illegal 'quarantined' self-loop and land on the real prior status"
            );
        }

        /// A hand-edited or otherwise unrecognized `old_value` -- neither a
        /// legal status nor `'quarantined'` -- earns no guess and no
        /// invented quarantine fact: same honest treatment as a missing
        /// event.
        #[test]
        fn a_hand_edited_unrecognized_old_value_is_left_alone_not_treated_as_quarantine() {
            let (conn, cart_id, vol_id) = setup_retired();
            conn.execute(
                "UPDATE events SET old_value = 'bogus'
                 WHERE entity_type = 'volume' AND entity_id = ?1
                   AND action = 'retired' AND field = 'status'",
                params![vol_id],
            )
            .unwrap();

            cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();

            assert_eq!(status_of(&conn, "cartridges", cart_id), "in_use");
            assert_eq!(
                status_of(&conn, "volumes", vol_id),
                "retired",
                "left alone -- a garbage value is not assumed to mean quarantine"
            );
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![vol_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                condition, "ok",
                "no invented quarantine fact from a garbage value"
            );
            let observed_condition_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE field = 'observed_condition'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(observed_condition_events, 0);
        }
    }

    /// Issue #38/H12: `cartridge_mark_erased`'s ADR-0008 Tier-2 lifecycle
    /// gate, plus the volume -> 'erased' transition (Change 5). Same
    /// no-real-stdin discipline as `volume_retire_consent` above: every
    /// test either avoids the gate (already `pending_erase`) or bypasses
    /// it via `force`/`assume_yes` (both short-circuit before stdin).
    pub(crate) mod cartridge_mark_erased_consent {
        use super::*;

        /// A cartridge in `status`, optionally with a volume currently
        /// mounted on it (`cartridge_volumes.unmounted_at IS NULL`).
        /// Returns (conn, cartridge_id, mounted_volume_id).
        fn setup_cartridge(status: &str, mount_volume: bool) -> (Connection, i64, Option<i64>) {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC001', 'LTO-6', 2500000000000, ?1)",
                params![status],
            )
            .unwrap();
            let cart_id = conn.last_insert_rowid();

            let vol_id = if mount_volume {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                     VALUES ('L6-MOUNTED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [],
                )
                .unwrap();
                let vid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                    params![cart_id, vid],
                )
                .unwrap();
                Some(vid)
            } else {
                None
            };

            (conn, cart_id, vol_id)
        }

        pub(crate) fn cartridge_status(conn: &Connection, id: i64) -> String {
            conn.query_row(
                "SELECT status FROM cartridges WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        pub(crate) fn volume_status(conn: &Connection, id: i64) -> String {
            conn.query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        }

        #[test]
        fn pending_erase_proceeds_without_consent_and_moves_the_volume_to_erased() {
            // Safe with force=false, assume_yes=false: the cartridge is
            // already pending_erase (the expected end of the retire ->
            // erase -> mark-erased lifecycle), so the gate is never
            // reached.
            let (conn, cart_id, vol_id) = setup_cartridge("pending_erase", true);
            cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                false,
                Globals::default(),
            )
            .expect("pending_erase must mark-erased without any consent gate");

            assert_eq!(cartridge_status(&conn, cart_id), "available");
            assert_eq!(
                volume_status(&conn, vol_id.unwrap()),
                "erased",
                "the volume that was mounted on this cartridge must move to erased"
            );
        }

        /// #606 R-2: marking a cartridge erased moves each mounted volume to
        /// `erased`, and an audit row names the volume and the status it
        /// had, as `cartridge retire` and `cartridge erase`'s unknown
        /// cartridge already record theirs. Before, only the cartridge's own
        /// row was written (details NULL), and the volume's old status was
        /// recorded nowhere.
        #[test]
        fn mark_erased_logs_each_volume_with_its_old_status() {
            let (conn, cart_id, vol_id) = setup_cartridge("in_use", true);
            let vol_id = vol_id.unwrap();
            cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                true,
                Globals::default(),
            )
            .expect("--force passes the lifecycle gate; the volume holds nothing live");
            assert_eq!(volume_status(&conn, vol_id), "erased");
            let rows: Vec<(String, Option<String>, String, String, String, String)> = conn
                .prepare(
                    "SELECT action, entity_label, field, old_value, new_value, details
                     FROM events WHERE entity_type = 'volume' AND entity_id = ?1",
                )
                .unwrap()
                .query_map(params![vol_id], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
            assert_eq!(rows.len(), 1, "{rows:?}");
            let (action, label, field, old, new, details) = &rows[0];
            assert_eq!(action, "erased");
            assert_eq!(label.as_deref(), Some("L6-MOUNTED"));
            assert_eq!(field, "status");
            assert_eq!(old, "sealed");
            assert_eq!(new, "erased");
            assert!(details.contains("BC001"), "{details}");
            // The cartridge's own row is unchanged.
            let cartridge_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE entity_type = 'cartridge'
                       AND entity_id = ?1 AND action = 'erased'",
                    params![cart_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cartridge_rows, 1);
        }

        #[test]
        fn force_overrides_a_cartridge_not_in_pending_erase() {
            let (conn, cart_id, _vol_id) = setup_cartridge("in_use", false);
            cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                true,
                Globals::default(),
            )
            .expect("--force must override the pending_erase precondition");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
        }

        #[test]
        fn global_yes_also_overrides_a_cartridge_not_in_pending_erase() {
            // Proves the OR: the global --yes suffices on its own, not
            // only the command-local --force.
            let (conn, cart_id, _vol_id) = setup_cartridge("in_use", false);
            cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect("the global --yes must also override, not just --force");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
        }

        #[test]
        fn dry_run_mutates_nothing() {
            let (conn, cart_id, vol_id) = setup_cartridge("in_use", true);
            cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("dry-run must succeed");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "in_use",
                "dry-run must not change the cartridge's status"
            );
            assert_eq!(
                volume_status(&conn, vol_id.unwrap()),
                "sealed",
                "dry-run must not change the mounted volume's status"
            );
        }

        /// Issue #163's merged audit finding: the Tier-2 consent facts must
        /// NAME the volume(s) about to be recorded erased, not just the
        /// cartridge's own status. Tests the exact function the gate
        /// calls, so production and test share one code path -- no stdout
        /// capture needed to prove the wording (the
        /// `destructive::retire_refusal_json` pattern).
        #[test]
        fn mark_erased_consent_facts_name_each_volume_by_label() {
            let facts = mark_erased_consent_facts(
                "BC001",
                "retired_permanent",
                &["L6-0001".to_string(), "L6-0002".to_string()],
                &[],
                &[],
            );
            assert_eq!(facts.len(), 3, "the status line plus one per volume");
            assert!(facts[0].contains("retired_permanent"));
            assert!(
                facts
                    .iter()
                    .any(|f| f.contains("L6-0001") && f.contains("erased")),
                "got: {facts:?}"
            );
            assert!(
                facts
                    .iter()
                    .any(|f| f.contains("L6-0002") && f.contains("erased")),
                "got: {facts:?}"
            );
            // #91: each fact must read true ALONE -- no bare label with no
            // context about what is about to happen to it.
            for f in &facts[1..] {
                assert!(
                    f.contains("cartridge \"BC001\""),
                    "must not be a bare label: {f}"
                );
            }
        }

        /// No mounted volume -- e.g. a cartridge whose volume was already
        /// moved on -- is just the status line, not a phantom entry.
        #[test]
        fn mark_erased_consent_facts_with_no_volumes_is_just_the_status_line() {
            let facts = mark_erased_consent_facts("BC001", "in_use", &[], &[], &[]);
            assert_eq!(facts.len(), 1);
        }

        /// End-to-end through the real gate, not just the pure builder
        /// above: a non-interactive refusal (no `--force`/`--yes`) still
        /// names the cartridge in its message. `cli::consent::confirm`
        /// echoes `action` (which names the cartridge), not `facts` (which
        /// names the volumes), into the refusal text it returns -- the
        /// volume-naming fix lives in what an interactive operator is
        /// shown before answering, proven by
        /// `mark_erased_consent_facts_name_each_volume_by_label` above.
        #[test]
        fn refusal_message_names_the_cartridge_being_marked_erased() {
            let (conn, _cart_id, _vol_id) = setup_cartridge("in_use", true);
            let err = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                false,
                Globals::default(),
            )
            .expect_err("non-interactive with no consent must refuse");
            assert!(err.to_string().contains("BC001"));
        }

        /// Issue #207: `cartridge_mark_erased` read the cartridge's status
        /// only to decide whether consent was needed, then wrote
        /// `status = 'available'` UNCONDITIONALLY -- including over
        /// `retired_permanent`. ADR-0011's dated correction (2026-09-14) is
        /// explicit that `cartridge unretire` REPLACED mark-erased as the
        /// way back from that state, and the lifecycle diagram draws no
        /// edge from `retired_permanent` through this command at all: one
        /// `cartridge mark-erased BC --yes` silently un-condemned a medium
        /// the operator had declared permanently unfit. This must FAIL
        /// against the unmodified code and pass once the guard mirrors
        /// `binding::refuse_retired`, which takes no `force` parameter for
        /// exactly this reason.
        #[test]
        fn retired_permanent_is_refused_and_never_becomes_available() {
            let (conn, cart_id, vol_id) = setup_cartridge("retired_permanent", true);
            let err = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                false,
                Globals::default(),
            )
            .expect_err("a retired_permanent cartridge must refuse mark-erased outright");
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "retired_permanent",
                "must not silently un-condemn a medium declared permanently unfit"
            );
            assert_eq!(
                volume_status(&conn, vol_id.unwrap()),
                "sealed",
                "a refused mark-erased must not touch the mounted volume either"
            );
            assert!(
                err.to_string().contains("cartridge unretire"),
                "the refusal must name `cartridge unretire` (ADR-0011's correction), \
                 not mark-erased, as the way back: {err}"
            );
        }

        /// Not defeatable by `--force`/`--yes` -- like
        /// `binding::refuse_retired`, this guard takes no force parameter
        /// at all: no amount of consent makes a permanently unfit medium
        /// fit again.
        #[test]
        fn retired_permanent_is_refused_even_with_force_and_global_yes() {
            let (conn, cart_id, _vol_id) = setup_cartridge("retired_permanent", false);
            let err = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC001",
                true,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("--force/--yes must not defeat the retired_permanent refusal");
            assert_eq!(cartridge_status(&conn, cart_id), "retired_permanent");
            assert!(err.to_string().contains("unretire"));
        }

        // ── ADR-0008 Tier 3, extended to `mark-erased` (issue #289) ──
        //
        // Before this, `cartridge_mark_erased` recorded every mounted volume
        // `status='erased'` behind a Tier-2 consent that `--force`/`--yes`
        // waived, and never called `retire_impacts`/`refuse_last_eligible_copy`
        // at all -- so `mark-erased --force` on an `in_use` cartridge could
        // take a unit's last live copy to zero with no refusal, the exact
        // outcome ADR-0008 Tier 3 makes structurally unreachable for `volume
        // retire` and `cartridge retire`.

        /// `cartridge_retire::setup(with_other_copy)` -- the exact "cartridge
        /// `in_use` mounting volume `L6-CART` carrying `unitA`'s only
        /// completed write" shape `cartridge_retire`'s own Tier-3 tests use
        /// -- with `L6-CART` additionally SEALED, so marking it erased
        /// really does discard a live copy (ADR-0012). Shared rather than
        /// re-typed, so this command's Tier-3 tests cannot silently drift
        /// from `cartridge_retire`'s on what "last copy" means.
        fn setup_sealed_for_mark_erased(with_other_copy: bool) -> (Connection, i64, i64) {
            let (conn, cart_id, vol_id) = super::cartridge_retire::setup(with_other_copy);
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![vol_id],
            )
            .unwrap();
            (conn, cart_id, vol_id)
        }

        /// THE headline of issue #289: `--force` must not discard the last
        /// eligible copy of a live version. Must FAIL against the
        /// unmodified code -- the coordinator's report quotes the observed
        /// RED transcript.
        #[test]
        fn mark_erased_refuses_at_tier3_when_force_would_discard_a_last_copy() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(false);
            let err = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC-RET",
                true,
                Globals::default(),
            )
            .expect_err("--force must not defeat ADR-0008 Tier 3 (issue #289)");
            let msg = err.to_string();
            assert!(msg.contains("LAST eligible copy"), "got: {msg}");
            assert!(
                msg.contains("tapectl volume read-slices unitA --from L6-CART"),
                "recovery must name the VOLUME, proof this routed through the shared \
                 `retire_impacts` -> `refuse_last_eligible_copy` derivation rather than a \
                 new inline one (issue #96): {msg}"
            );
            assert_eq!(
                cartridge_status(&conn, cart_id),
                "in_use",
                "a refused mark-erased must not touch the cartridge"
            );
            assert_eq!(
                volume_status(&conn, vol_id),
                "sealed",
                "a refused mark-erased must not touch the volume either"
            );
        }

        /// The other flag half of the same proof: the global `--yes` must
        /// not reach Tier 3 either -- `--yes`'s own help text promises it
        /// "never reaches a Tier-3 refusal". Must FAIL against the
        /// unmodified code, same as (a).
        #[test]
        fn mark_erased_refuses_at_tier3_when_yes_would_discard_a_last_copy() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(false);
            let err = cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC-RET",
                false,
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("--yes must not defeat ADR-0008 Tier 3 (issue #289)");
            let msg = err.to_string();
            assert!(msg.contains("LAST eligible copy"), "got: {msg}");
            assert!(
                msg.contains("tapectl volume read-slices unitA --from L6-CART"),
                "got: {msg}"
            );
            assert_eq!(cartridge_status(&conn, cart_id), "in_use");
            assert_eq!(volume_status(&conn, vol_id), "sealed");
        }

        /// Review 15 (r25 mark-erased; the residual 36c3c74e named): the
        /// dry run asks the Tier-3 floor as the real run does, as `volume
        /// retire` and `cartridge retire` do: refused with the same text and
        /// `--json` refusal, never reported as one that would ask. The
        /// positive control: a dry run with another copy still succeeds.
        #[test]
        fn the_dry_run_refuses_what_the_tier3_floor_refuses() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(false);
            let json = Globals {
                json: true,
                ..Globals::default()
            };
            let real = cartridge_mark_erased(&conn, &Config::default(), "BC-RET", false, json)
                .expect_err("premise: the real run refuses");
            let dry = cartridge_mark_erased(
                &conn,
                &Config::default(),
                "BC-RET",
                false,
                Globals {
                    dry_run: true,
                    ..json
                },
            )
            .expect_err("the dry run refuses what the real run refuses");
            assert_eq!(dry.to_string(), real.to_string());
            let payload = |e: &crate::error::TapectlError| match e {
                crate::error::TapectlError::WithJson { payload, .. } => (**payload).clone(),
                other => panic!("no --json document: {other:?}"),
            };
            assert_eq!(payload(&dry), payload(&real));
            assert!(payload(&dry).get("would_ask").is_none(), "{dry:?}");
            assert_eq!(cartridge_status(&conn, cart_id), "in_use");
            assert_eq!(volume_status(&conn, vol_id), "sealed");

            let (safe, safe_cart, safe_vol) = setup_sealed_for_mark_erased(true);
            cartridge_mark_erased(
                &safe,
                &Config::default(),
                "BC-RET",
                false,
                Globals {
                    dry_run: true,
                    ..Globals::default()
                },
            )
            .expect("positive control: nothing at the floor");
            assert_eq!(cartridge_status(&safe, safe_cart), "in_use");
            assert_eq!(volume_status(&safe, safe_vol), "sealed");
        }

        /// ADR-0012 item 365 (Q21, review 15 G1-3): `mark-erased` of a
        /// cartridge that is not `pending_erase` asks with the below-policy
        /// facts `cartridge retire` and `volume retire` show: the unit left
        /// with one copy against a floor of two is named in the tier, and in
        /// the consent's facts.
        #[test]
        fn mark_erased_tier_two_carries_the_below_policy_facts() {
            let (conn, _cart_id, _vol_id) = setup_sealed_for_mark_erased(true);
            let mut config = Config::default();
            config.defaults.min_copies = 2;
            let erase =
                crate::destructive::cartridge::plan_mark_erased(&conn, "BC-RET", false).unwrap();
            let Tier::Two { below_policy } = erase.tier(&conn, &config).unwrap() else {
                panic!("an in_use cartridge asks");
            };
            assert!(
                below_policy
                    .iter()
                    .any(|f| f.contains("unit \"unitA\"") && f.contains("below its policy of 2")),
                "{below_policy:?}"
            );
            let facts = mark_erased_consent_facts(
                "BC-RET",
                &erase.status,
                &erase.volume_labels,
                &erase.at_risk,
                &below_policy,
            );
            assert!(
                facts.iter().any(|f| f.contains("below its policy of 2")),
                "{facts:?}"
            );
            // The control: a floor of one is met, and nothing is below it.
            config.defaults.min_copies = 1;
            let Tier::Two { below_policy } = erase.tier(&conn, &config).unwrap() else {
                panic!("an in_use cartridge asks");
            };
            assert!(below_policy.is_empty(), "{below_policy:?}");
        }

        /// The positive control for the refusal itself (issue #289):
        /// without a second eligible copy, (a)/(b) above cannot distinguish
        /// "the floor fired correctly" from "this command now refuses
        /// everything". Same fixture as (a)/(b) plus a second `sealed`
        /// volume (`cartridge_retire::setup`'s own `with_other_copy` shape)
        /// carrying a `completed` write of the same stage set -- `--force`
        /// on the `in_use` cartridge must succeed.
        #[test]
        fn mark_erased_succeeds_when_another_eligible_copy_exists() {
            let (conn, cart_id, vol_id) = setup_sealed_for_mark_erased(true);
            cartridge_mark_erased(
                &conn,
                &crate::config::Config::default(),
                "BC-RET",
                true,
                Globals::default(),
            )
            .expect("a real other copy must let the floor pass through (issue #289)");
            assert_eq!(cartridge_status(&conn, cart_id), "available");
            assert_eq!(volume_status(&conn, vol_id), "erased");
        }
    }
}
